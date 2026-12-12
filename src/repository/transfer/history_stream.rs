//! Selected-history streams with on-demand owning graph verification.
use super::super::staged_objects::read_at;
use super::*;
use crate::engine::{DecodedObject, verify_decoded};
use crate::git::GitOid;
use std::io::BufWriter;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::{BufReader, Seek};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) mod delta;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;

fn verify_history(
    root: Id,
    revision: Option<Id>,
    max_object_bytes: usize,
    load: impl FnMut(Id) -> Result<DecodedObject>,
) -> Result<BTreeSet<Id>> {
    verify_decoded(
        revision.into_iter().chain([root]),
        Limits {
            bytes: usize::MAX,
            ..limits()
        },
        max_object_bytes,
        load,
    )
}

/// Complete owning history and origin evidence, independent of how the
/// verified records will be copied. Portable callers still use the wire cap.
pub(super) struct CheckedHistory {
    pub(super) ids: BTreeSet<Id>,
    pub(super) claims: BTreeMap<Id, (GitOid, [u8; 32])>,
}

pub(super) fn check_history(
    repo: &Repository,
    selection: Selection,
    max_object_bytes: usize,
) -> Result<CheckedHistory> {
    check_history_with(
        repo,
        selection,
        max_object_bytes,
        &mut StagedObjects::default(),
    )
}

// Private proposal records are eligible only after the original retained
// graph has been verified without them. Verify the full portable graph again
// here, including origin evidence and the wire profile's per-object cap.
fn check_history_with(
    repo: &Repository,
    selection: Selection,
    max_object_bytes: usize,
    staged: &mut StagedObjects,
) -> Result<CheckedHistory> {
    repo.ensure_idle()?;
    let Selection { root, revision, .. } = selection;
    check_roots(root, revision)?;
    let mut row = repo
        .connection
        .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
    let mut load = |id| {
        if let Some(payload) = staged.read(id)? {
            return Ok(DecodedObject::decode_owned(id, payload)?);
        }
        query_payload(&mut row, id, |raw| Ok(DecodedObject::decode(id, raw)?))?
            .ok_or(Error::MissingObject(id))
    };
    let mut origin_ids = BTreeSet::new();
    let ids = verify_history(root, revision, max_object_bytes, |id| {
        let record = load(id)?;
        if matches!(record.object(), Object::Revision(r) if r.git_origin.is_some()) {
            origin_ids.insert(id);
        }
        Ok(record)
    })?;
    let scope = if revision.is_some() {
        OriginScope::load(&repo.connection)?
    } else {
        None
    };
    let claims = origins::qualify(
        &origin_ids,
        |id| Ok(load(id)?.into_object()),
        |id, value| origins::decoded(&repo.connection, id, value, scope.as_ref()),
    )?;
    Ok(CheckedHistory { ids, claims })
}

pub(super) fn authored_selection(repo: &Repository, revision: Id) -> Result<Selection> {
    Ok(Selection {
        root: repo.revision(revision)?.root,
        revision: Some(revision),
        generation: 0,
    })
}

pub(super) struct Export {
    format: Format,
    root: Id,
    revision: Option<Id>,
    ids: BTreeSet<Id>,
    claims: BTreeMap<Id, (GitOid, [u8; 32])>,
}

impl Export {
    pub(super) fn authored(repo: &Repository, revision: Id) -> Result<Self> {
        Self::authored_as(repo, revision, Format::History)
    }

    pub(super) fn authored_as(repo: &Repository, revision: Id, format: Format) -> Result<Self> {
        Self::prepare_as(repo, authored_selection(repo, revision)?, format)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn descriptor(&self) -> Result<blake3::Hash> {
        // Custody describes the checked canonical graph, not its archive
        // framing. Each caller has already applied the negotiated profile.
        let revision = self
            .revision
            .ok_or_else(|| invalid("expected authored history"))?;
        let mut hash = blake3::Hasher::new_derive_key("avc verified authored history v1");
        hash.update(&self.root.to_bytes()?);
        hash.update(&revision.to_bytes()?);
        hash.update(&(self.ids.len() as u64).to_le_bytes());
        for id in &self.ids {
            hash.update(&id.to_bytes()?);
        }
        hash.update(&(self.claims.len() as u64).to_le_bytes());
        for (id, (oid, bytes)) in &self.claims {
            hash.update(&id.to_bytes()?);
            hash.update(&oid.to_bytes());
            hash.update(bytes);
        }
        Ok(hash.finalize())
    }

    // Rows are immutable and never deleted by AVC. Re-read the exact IDs in
    // sorted order for output, without holding a SQLite snapshot across I/O.
    pub(super) fn prepare(repo: &Repository, selection: Selection) -> Result<Self> {
        Self::prepare_as(repo, selection, Format::History)
    }

    pub(super) fn prepare_as(
        repo: &Repository,
        selection: Selection,
        format: Format,
    ) -> Result<Self> {
        if format == Format::Source {
            return Err(invalid("history export requires history framing"));
        }
        format.require_supported()?;
        let CheckedHistory { ids, claims } = check_history(repo, selection, format.blob_limit())?;
        Ok(Self {
            format,
            root: selection.root,
            revision: selection.revision,
            ids,
            claims,
        })
    }

    pub(super) fn write(self, repo: &Repository, writer: impl Write) -> Result<()> {
        self.write_with(repo, writer, &mut StagedObjects::default())
    }

    pub(super) fn write_proposal(
        repo: &Repository,
        root: Id,
        revision: Id,
        mut staged: StagedObjects,
        writer: impl Write,
    ) -> Result<()> {
        let selection = Selection {
            root,
            revision: Some(revision),
            generation: 0,
        };
        let CheckedHistory { ids, claims } =
            check_history_with(repo, selection, MAX_OBJECT_BYTES, &mut staged)?;
        Self {
            format: Format::History,
            root,
            revision: Some(revision),
            ids,
            claims,
        }
        .write_with(repo, writer, &mut staged)
    }

    fn write_with(
        self,
        repo: &Repository,
        mut writer: impl Write,
        staged: &mut StagedObjects,
    ) -> Result<()> {
        let mut hash = blake3::Hasher::new();
        let has_origins = !self.claims.is_empty();
        Header {
            format: self.format,
            root: self.root,
            revision: self.revision,
            count: self.ids.len(),
            has_origins,
        }
        .write(&mut writer, &mut hash)?;
        Self::write_records(
            &repo.connection,
            &mut writer,
            &mut hash,
            self.ids,
            self.format,
            staged,
        )?;
        origins::write(&mut writer, &mut hash, self.claims, &repo.connection)?;
        write_completion(writer, hash, self.format.markers(has_origins).1)
    }

    fn write_records(
        connection: &Connection,
        writer: &mut impl Write,
        hash: &mut blake3::Hasher,
        ids: impl IntoIterator<Item = Id>,
        format: Format,
        staged: &mut StagedObjects,
    ) -> Result<()> {
        let mut statement =
            connection.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        for id in ids {
            // StagedObjects::read authenticates scratch again before emission.
            if let Some(payload) = staged.read(id)? {
                format.check_record(id, payload.len() as u64)?;
                write_record(writer, hash, id, &payload)?;
                continue;
            }
            let payload = query_payload(&mut statement, id, |payload| {
                format.check_record(id, payload.len() as u64)?;
                if Id::hash(id.kind, payload)? != id {
                    return Err(invalid("object hash mismatch"));
                }
                Ok(payload.to_vec())
            })?
            .ok_or(Error::MissingObject(id))?;
            write_record(writer, hash, id, &payload)?;
        }
        Ok(())
    }
}

pub(super) struct Import {
    file: File,
    index: BTreeMap<Id, (u64, usize)>,
    native_roots: BTreeSet<Id>,
    authored_root: Option<Id>,
    origins: Option<git_bridge::StagedOrigins>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    digest: blake3::Hash,
}

struct Prepared {
    file: File,
    missing: Vec<(Id, u64, usize)>,
}

struct Scanned {
    index: BTreeMap<Id, (u64, usize)>,
    origins: Option<git_bridge::StagedOrigins>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    digest: blake3::Hash,
}

impl Import {
    pub(super) fn read(reader: impl Read, header: &Header, hash: blake3::Hasher) -> Result<Self> {
        let mut file = BufWriter::new(tempfile::tempfile()?);
        let mut offset = 0;
        let scanned = Self::scan(reader, header, hash, |payload| {
            file.write_all(payload)?;
            let start = offset;
            offset += payload.len() as u64;
            Ok(start)
        })?;
        Self::verify(
            file.into_inner().map_err(|e| e.into_error())?,
            header,
            scanned,
        )
    }

    /// Index the peer's already spooled archive without copying its objects.
    /// The caller transfers ownership of a private staging file, not a live path.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn read_staged(file: File, format: Format) -> Result<(Header, Self)> {
        let mut reader = BufReader::new(file);
        reader.rewind()?;
        let mut hash = blake3::Hasher::new();
        let header = Header::read(&mut reader, &mut hash, format)?;
        let mut offset = reader.stream_position()?;
        let scanned = Self::scan(&mut reader, &header, hash, |payload| {
            let start = offset + RECORD_HEADER_BYTES;
            offset = start + payload.len() as u64;
            Ok(start)
        })?;
        let import = Self::verify(reader.into_inner(), &header, scanned)?;
        Ok((header, import))
    }

    fn scan(
        mut reader: impl Read,
        header: &Header,
        mut hash: blake3::Hasher,
        mut stage: impl FnMut(&[u8]) -> Result<u64>,
    ) -> Result<Scanned> {
        let mut index = BTreeMap::new();
        let mut previous = None;
        for _ in 0..header.count {
            // Header count and the per-record cap bound scratch size. No
            // total-size buffer or memory map backs this file.
            let (id, payload) =
                read_record(&mut reader, &mut hash, &mut previous, header.format, None)?;
            // Don't spool bytes that fail local validation. The graph walk
            // later checks reachable records again, in their owning context.
            if id.kind == crate::BLOB_KIND {
                if Id::hash(id.kind, &payload)? != id {
                    return Err(invalid("object hash mismatch"));
                }
            } else {
                Object::decode(id, &payload)?;
            }
            index.insert(id, (stage(&payload)?, payload.len()));
        }
        let origins = if header.has_origins {
            Some(origins::read(&mut reader, &mut hash)?)
        } else {
            None
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let digest = hash.finalize();
        read_completion(reader, hash, header.format.markers(header.has_origins).1)?;
        Ok(Scanned {
            index,
            origins,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            digest,
        })
    }

    fn verify(file: File, header: &Header, scanned: Scanned) -> Result<Self> {
        let mut evidence = scanned.origins;
        let mut scratch = Self {
            file,
            index: scanned.index,
            native_roots: BTreeSet::new(),
            authored_root: None,
            origins: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            digest: scanned.digest,
        };
        let mut origin_ids = BTreeSet::new();
        let visited = verify_history(
            header.root,
            header.revision,
            header.format.blob_limit(),
            |id| -> Result<_> {
                let record = DecodedObject::decode_owned(id, scratch.payload(id)?)?;
                if let Object::Revision(value) = record.object() {
                    if value.git_origin.is_some() {
                        origin_ids.insert(id);
                    }
                    if Some(id) == header.revision {
                        scratch.authored_root = Some(value.root);
                    }
                    if value.parents.is_empty() {
                        scratch.native_roots.insert(id);
                    }
                }
                Ok(record)
            },
        )?;
        if visited.len() != scratch.index.len() {
            return Err(invalid("export contains non-owning objects"));
        }
        if let Some(evidence) = &mut evidence {
            evidence.require_exact(&origin_ids)?;
            origins::qualify(
                &origin_ids,
                |id| Ok(Object::decode(id, &scratch.payload(id)?)?),
                |id, _| evidence.commit(id),
            )?;
        } else if !origin_ids.is_empty() {
            return Err(invalid("missing required Git origin"));
        }
        scratch.origins = evidence;
        Ok(scratch)
    }

    fn payload(&mut self, id: Id) -> Result<Vec<u8>> {
        let &(offset, length) = self.index.get(&id).ok_or(Error::MissingObject(id))?;
        read_at(&mut self.file, offset, length)
    }

    pub(super) fn publish(
        mut self,
        repo: &mut Repository,
        header: Header,
        key: &str,
        prior: Option<SelectionReceipt>,
    ) -> Result<SelectionReceipt> {
        let evidence = self.origins.take();
        let scope = if let Some(evidence) = &evidence {
            evidence.scope()?
        } else {
            OriginScope::from_claims(std::iter::empty())?
        };
        let mutation = Mutation::ImportHistory {
            root: header.root,
            revision: header.revision,
            scope: &scope,
        };
        if let Some(prior) = prior {
            return repo.reconcile(prior, 0, mutation);
        }
        if repo.status()?.generation != 0 {
            if let Some(prior) = repo.selection_receipt(key)? {
                return repo.reconcile(prior, 0, mutation);
            }
            return Err(Error::NotEmpty);
        }
        let (_, prepared) = self.prepare(&repo.connection)?;
        repo.publish_with(0, key, mutation, |tx| {
            prepared.install_with_origins(tx, evidence)
        })
    }

    pub(super) fn require_pin(&self, header: &Header, revision: Id) -> Result<()> {
        if header.revision != Some(revision) {
            return Err(invalid(
                "history bundle does not match the pinned authored revision",
            ));
        }
        if self.authored_root != Some(header.root) {
            return Err(invalid("named history requires clean authored source"));
        }
        Ok(())
    }

    pub(super) fn receive(
        self,
        repo: &mut Repository,
        header: Header,
        update: RefUpdate<'_>,
        revision: Id,
    ) -> Result<RefReceipt> {
        self.require_pin(&header, revision)?;
        if let Some(prior) = update.recover_committed(&repo.connection)? {
            return Ok(prior);
        }
        let prepared = update
            .check_before(&repo.connection)
            .and_then(|_| self.prepare(&repo.connection));
        let (roots, prepared) = match prepared {
            Ok(value) => value,
            Err(error) => return update.recover_committed(&repo.connection)?.ok_or(error),
        };
        repo.publish_reference(update, |tx| {
            require_shared_native_roots(tx, roots)?;
            prepared.install(tx)?;
            Ok(revision)
        })
    }

    pub(super) fn receive_peer(
        self,
        repo: &mut Repository,
        header: Header,
        name: &RefName,
        revision: Id,
        expected: Option<RefValue>,
        key: &str,
    ) -> Result<RefReceipt> {
        self.require_pin(&header, revision)?;
        let update = RefUpdate {
            name,
            lease: expected.map_or(RefLease::Generation(0), RefLease::Exact),
            operation: RefOperation::SyncHistory { revision },
            key,
        };
        if let Some(prior) = update.recover_committed(&repo.connection)? {
            return Ok(prior);
        }
        let prepared = update
            .check_before(&repo.connection)
            .and_then(|_| self.prepare_peer(repo, expected, header.format));
        let (prepared, origins) = match prepared {
            Ok(value) => value,
            Err(error) => return update.recover_committed(&repo.connection)?.ok_or(error),
        };
        repo.publish_reference(update, |tx| {
            prepared.install_with_origins(tx, origins)?;
            Ok(revision)
        })
    }

    fn prepare_peer(
        mut self,
        repo: &Repository,
        expected: Option<RefValue>,
        format: Format,
    ) -> Result<(Prepared, Option<git_bridge::StagedOrigins>)> {
        if let Some(pin) = expected {
            if !self.index.contains_key(&pin.revision) {
                return Err(invalid(
                    "not a fast-forward: peer history does not own the leased tip",
                ));
            }
            // Verify retained bytes and origin evidence independently. Incoming
            // copies must not mask a missing dependency of the leased tip.
            Export::authored_as(repo, pin.revision, format)?;
        }
        let origins = self.origins.take();
        let (_, prepared) = self.prepare(&repo.connection)?;
        Ok((prepared, origins))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn receive_publication(
        self,
        repo: &mut Repository,
        header: Header,
        request: &super::publication::Publication<'_>,
    ) -> Result<super::publication::Outcome> {
        self.require_pin(&header, request.revision)?;
        let intent = request.intent(self.digest)?;
        if let Some(prior) = request.recover(repo, intent)? {
            return Ok(prior);
        }
        let prepared = self.prepare_peer(repo, request.expected, header.format);
        request.finish(repo, intent, |tx| {
            let (prepared, origins) = prepared?;
            prepared.install_with_origins(tx, origins)
        })
    }

    fn prepare(self, connection: &Connection) -> Result<(Vec<Id>, Prepared)> {
        Ok((
            self.native_roots.into_iter().collect(),
            Prepared::for_records(self.file, self.index, connection)?,
        ))
    }
}

impl Prepared {
    fn for_records(
        mut file: File,
        index: BTreeMap<Id, (u64, usize)>,
        connection: &Connection,
    ) -> Result<Self> {
        // Preflight every retained slot before inserting anything. Otherwise
        // an imported dependency could mask damage in a later retained row.
        let mut missing = Vec::new();
        for (id, (offset, length)) in index {
            if let Some(stored) = read_object_optional(connection, id)? {
                if stored != read_at(&mut file, offset, length)? {
                    return Err(invalid("object collision"));
                }
            } else {
                missing.push((id, offset, length));
            }
        }
        Ok(Self { file, missing })
    }

    fn install_with_origins(
        self,
        tx: &Connection,
        mut evidence: Option<git_bridge::StagedOrigins>,
    ) -> Result<()> {
        let missing = evidence
            .as_mut()
            .map(|origins| origins.missing(tx))
            .transpose()?;
        self.install(tx)?;
        if let (Some(evidence), Some(missing)) = (&mut evidence, missing) {
            evidence.install(tx, missing)?;
        }
        Ok(())
    }

    fn install(self, tx: &Connection) -> Result<()> {
        let Self { mut file, missing } = self;
        // A concurrent publisher may have inserted a slot in the gap.
        // Check new dedup winners before this transaction inserts anything.
        let mut insert = Vec::new();
        for (id, offset, length) in missing {
            if let Some(stored) = read_object_optional(tx, id)? {
                if stored != read_at(&mut file, offset, length)? {
                    return Err(invalid("object collision"));
                }
            } else {
                insert.push((id, offset, length));
            }
        }
        let mut statement = tx.prepare("INSERT INTO objects VALUES (?1, ?2, ?3)")?;
        for (id, offset, length) in insert {
            let payload = read_at(&mut file, offset, length)?;
            if Id::hash(id.kind, &payload)? != id {
                return Err(invalid("object hash mismatch"));
            }
            statement.execute(params![id.to_bytes()?.as_slice(), length as i64, payload])?;
        }
        Ok(())
    }
}
