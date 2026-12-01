//! AVCHIS01 stores an exact graph, with no adapter evidence. Keep only its
//! index and traversal metadata in memory. Imported payloads live in an
//! anonymous scratch file until the complete stream is verified.
use super::*;
use std::io::{BufWriter, Seek, SeekFrom};

fn verify_graph<E: From<crate::Error>>(
    root: Id,
    revision: Option<Id>,
    load: impl FnMut(Id) -> std::result::Result<Object, E>,
) -> std::result::Result<BTreeSet<Id>, E> {
    crate::engine::verify_loaded(
        revision.into_iter().chain([root]),
        Limits {
            bytes: usize::MAX,
            ..limits()
        },
        MAX_OBJECT_BYTES,
        load,
    )
}

// A typed origin chooses the existing AVCHIS03 path. Stop the native walk
// as soon as one is found; nothing has been written or admitted.
enum ExportScan {
    WithOrigins,
    Failed(Error),
}

impl From<Error> for ExportScan {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl From<crate::Error> for ExportScan {
    fn from(error: crate::Error) -> Self {
        Self::Failed(error.into())
    }
}

pub(super) struct Export {
    root: Id,
    revision: Option<Id>,
    ids: BTreeSet<Id>,
}

impl Export {
    // Rows are immutable and never deleted by AVC. Re-read the exact IDs in
    // sorted order for output, without holding a SQLite snapshot across I/O.
    pub(super) fn prepare(repo: &Repository, selection: Selection) -> Result<Option<Self>> {
        repo.ensure_idle()?;
        let Selection { root, revision, .. } = selection;
        check_roots(root, revision)?;
        let mut row = repo
            .connection
            .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        let scanned = verify_graph(root, revision, |id| {
            let object = query_payload(&mut row, id, |raw| Ok(Object::decode(id, raw)?))?
                .ok_or(Error::MissingObject(id))?;
            if matches!(&object, Object::Revision(r) if r.git_origin.is_some()) {
                return Err(ExportScan::WithOrigins);
            }
            Ok(object)
        });
        match scanned {
            Ok(ids) => Ok(Some(Self {
                root,
                revision,
                ids,
            })),
            Err(ExportScan::WithOrigins) => Ok(None),
            Err(ExportScan::Failed(error)) => Err(error),
        }
    }

    pub(super) fn write(self, repo: &Repository, mut writer: impl Write) -> Result<()> {
        let mut hash = blake3::Hasher::new();
        Header {
            root: self.root,
            revision: self.revision,
            count: self.ids.len(),
            has_origins: false,
        }
        .write(&mut writer, &mut hash, Format::History)?;
        let mut statement = repo
            .connection
            .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        for id in self.ids {
            let payload = query_payload(&mut statement, id, |payload| {
                if Id::hash(id.kind, payload)? != id {
                    return Err(invalid("object hash mismatch"));
                }
                Ok(payload.to_vec())
            })?
            .ok_or(Error::MissingObject(id))?;
            write_record(&mut writer, &mut hash, id, &payload)?;
        }
        write_completion(writer, hash, Format::History.markers(false).1)
    }
}

pub(super) struct Import {
    file: File,
    index: BTreeMap<Id, (u64, usize)>,
    native_roots: BTreeSet<Id>,
    authored_root: Option<Id>,
}

pub(super) struct Prepared {
    file: File,
    missing: Vec<(Id, u64, usize)>,
}

impl Import {
    pub(super) fn read(
        mut reader: impl Read,
        header: &Header,
        mut hash: blake3::Hasher,
    ) -> Result<Self> {
        debug_assert!(!header.has_origins);
        let mut file = BufWriter::new(tempfile::tempfile()?);
        let mut index = BTreeMap::new();
        let mut previous = None;
        let mut offset = 0u64;
        for _ in 0..header.count {
            // Header count and the per-record cap bound scratch size. No
            // total-size buffer or memory map backs this file.
            let (id, payload) = read_record(&mut reader, &mut hash, &mut previous, None)?;
            // Don't spool bytes that fail local validation. The graph walk
            // later checks reachable records again, in their owning context.
            if id.kind == crate::BLOB_KIND {
                if Id::hash(id.kind, &payload)? != id {
                    return Err(invalid("object hash mismatch"));
                }
            } else {
                Object::decode(id, &payload)?;
            }
            file.write_all(&payload)?;
            index.insert(id, (offset, payload.len()));
            offset += payload.len() as u64;
        }
        read_completion(reader, hash, Format::History.markers(false).1)?;
        let mut scratch = Self {
            file: file.into_inner().map_err(|e| e.into_error())?,
            index,
            native_roots: BTreeSet::new(),
            authored_root: None,
        };
        let visited = verify_graph(header.root, header.revision, |id| -> Result<_> {
            let object = Object::decode(id, &scratch.payload(id)?)?;
            if let Object::Revision(value) = &object {
                if value.git_origin.is_some() {
                    return Err(invalid("missing required Git origin"));
                }
                if Some(id) == header.revision {
                    scratch.authored_root = Some(value.root);
                }
                if value.parents.is_empty() {
                    scratch.native_roots.insert(id);
                }
            }
            Ok(object)
        })?;
        if visited.len() != scratch.index.len() {
            return Err(invalid("export contains non-owning objects"));
        }
        Ok(scratch)
    }

    fn payload(&mut self, id: Id) -> Result<Vec<u8>> {
        let &(offset, length) = self.index.get(&id).ok_or(Error::MissingObject(id))?;
        Self::read_at(&mut self.file, offset, length)
    }

    fn read_at(file: &mut File, offset: u64, length: usize) -> Result<Vec<u8>> {
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0; length];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    pub(super) fn publish(
        self,
        repo: &mut Repository,
        header: Header,
        key: &str,
        prior: Option<SelectionReceipt>,
    ) -> Result<SelectionReceipt> {
        let scope = OriginScope::new(&[])?;
        let mutation = Mutation::ImportHistory {
            root: header.root,
            revision: header.revision,
            origins: &[],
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
        repo.publish_with(0, key, mutation, |tx| prepared.install(tx))
    }

    pub(super) fn receive(
        self,
        repo: &mut Repository,
        header: Header,
        update: RefUpdate<'_>,
        revision: Id,
    ) -> Result<RefReceipt> {
        if header.revision != Some(revision) {
            return Err(invalid(
                "history bundle does not match the pinned authored revision",
            ));
        }
        if self.authored_root != Some(header.root) {
            return Err(invalid("history receive requires clean authored source"));
        }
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
            require_shared_native_roots(tx, &roots)?;
            prepared.install(tx)?;
            Ok(revision)
        })
    }

    fn prepare(self, connection: &Connection) -> Result<(Vec<Id>, Prepared)> {
        let Self {
            mut file,
            index,
            native_roots,
            ..
        } = self;
        // Preflight every retained slot before inserting anything. Otherwise
        // an imported dependency could mask damage in a later retained row.
        let mut missing = Vec::new();
        for (id, (offset, length)) in index {
            if let Some(stored) = read_object_optional(connection, id)? {
                if stored != Self::read_at(&mut file, offset, length)? {
                    return Err(invalid("object collision"));
                }
            } else {
                missing.push((id, offset, length));
            }
        }
        Ok((
            native_roots.into_iter().collect(),
            Prepared { file, missing },
        ))
    }
}

impl Prepared {
    fn install(self, tx: &Connection) -> Result<()> {
        let Self { mut file, missing } = self;
        // A concurrent publisher may have inserted a slot in the gap.
        // Check new dedup winners before this transaction inserts anything.
        let mut insert = Vec::new();
        for (id, offset, length) in missing {
            if let Some(stored) = read_object_optional(tx, id)? {
                if stored != Import::read_at(&mut file, offset, length)? {
                    return Err(invalid("object collision"));
                }
            } else {
                insert.push((id, offset, length));
            }
        }
        let mut statement = tx.prepare("INSERT INTO objects VALUES (?1, ?2, ?3)")?;
        for (id, offset, length) in insert {
            let payload = Import::read_at(&mut file, offset, length)?;
            if Id::hash(id.kind, &payload)? != id {
                return Err(invalid("object hash mismatch"));
            }
            statement.execute(params![id.to_bytes()?.as_slice(), length as i64, payload])?;
        }
        Ok(())
    }
}
