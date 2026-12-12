//! Network-only difference of two exact owning histories. Not a portable archive.
use super::*;
use std::io::{BufReader, Seek};

mod checkpoint;
#[cfg(test)]
mod tests;

const MAGIC: &[u8; 8] = b"AVCDLT01";
const END: &[u8; 8] = b"AVCDEND1";

fn markers(format: Format) -> Result<(&'static [u8; 8], &'static [u8; 8])> {
    format.require_supported()?;
    match format {
        Format::History => Ok((MAGIC, END)),
        Format::LargeHistory => Ok((b"AVCDLT02", b"AVCDEND2")),
        Format::Source => Err(invalid("history delta requires a history profile")),
    }
}

const HEADER_BYTES: u64 = 8 + 3 * 33 + 1 + 8;

pub(in crate::repository::transfer) struct DeltaBase {
    revision: Id,
    tip: Option<Id>,
    ids: BTreeSet<Id>,
}

impl Export {
    /// The target already verified these bytes, including all owning parents.
    /// Find the subset beneath the offered revision without rereading blobs.
    pub(in crate::repository::transfer) fn delta_base(
        &self,
        repo: &Repository,
        revision: Id,
    ) -> Result<Option<DeltaBase>> {
        if revision.kind != crate::REVISION_KIND || !self.ids.contains(&revision) {
            return Ok(None);
        }
        let mut row = repo
            .connection
            .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        let mut ids = BTreeSet::new();
        self.extend_owned(&mut row, revision, &mut ids, |_| {})?;
        Ok(Some(DeltaBase {
            revision,
            tip: self.revision,
            ids,
        }))
    }

    fn extend_owned(
        &self,
        row: &mut rusqlite::Statement<'_>,
        revision: Id,
        ids: &mut BTreeSet<Id>,
        mut visit: impl FnMut(Id),
    ) -> Result<()> {
        let mut pending = Vec::new();
        let mut enqueue = |id, pending: &mut Vec<Id>| -> Result<()> {
            if !self.ids.contains(&id) {
                return Err(invalid("delta base is outside verified target history"));
            }
            if ids.insert(id) {
                visit(id);
                if id.kind != crate::BLOB_KIND {
                    pending.push(id);
                }
            }
            Ok(())
        };
        enqueue(revision, &mut pending)?;
        while let Some(id) = pending.pop() {
            let refs = query_payload(row, id, |raw| Ok(owning_refs(&Object::decode(id, raw)?)))?
                .ok_or(Error::MissingObject(id))?;
            for next in refs {
                enqueue(next, &mut pending)?;
            }
        }
        Ok(())
    }

    /// Reuse just the verified subset owned by a strict ancestor.
    pub(in crate::repository::transfer) fn into_ancestor(
        mut self,
        repo: &Repository,
        revision: Id,
    ) -> Result<Option<Self>> {
        if self.revision == Some(revision) {
            return Ok(None);
        }
        let Some(base) = self.delta_base(repo, revision)? else {
            return Ok(None);
        };
        self.select_checkpoint(repo, revision, base.ids)?;
        Ok(Some(self))
    }

    fn select_checkpoint(
        &mut self,
        repo: &Repository,
        revision: Id,
        ids: BTreeSet<Id>,
    ) -> Result<()> {
        self.root = repo.revision(revision)?.root;
        self.revision = Some(revision);
        self.ids = ids;
        self.claims.retain(|id, _| self.ids.contains(id));
        Ok(())
    }

    pub(in crate::repository::transfer) fn write_delta(
        self,
        repo: &Repository,
        mut writer: impl Write,
        base: DeltaBase,
    ) -> Result<()> {
        let (magic, end) = markers(self.format)?;
        let revision = self
            .revision
            .ok_or_else(|| invalid("delta requires an authored tip"))?;
        if base.tip != self.revision {
            return Err(invalid("delta base was prepared for a different tip"));
        }
        let count = self.ids.len() - base.ids.len();
        if count == 0 || revision == base.revision {
            return Err(invalid("delta requires a strict ancestor"));
        }
        let mut hash = blake3::Hasher::new();
        write_hashed(&mut writer, &mut hash, magic)?;
        for id in [base.revision, revision, self.root] {
            write_hashed(&mut writer, &mut hash, &id.to_bytes()?)?;
        }
        write_hashed(&mut writer, &mut hash, &[u8::from(!self.claims.is_empty())])?;
        write_hashed(&mut writer, &mut hash, &(count as u64).to_le_bytes())?;
        Self::write_records(
            &repo.connection,
            &mut writer,
            &mut hash,
            self.ids.difference(&base.ids).copied(),
            self.format,
            &mut StagedObjects::default(),
        )?;
        origins::write(&mut writer, &mut hash, self.claims, &repo.connection)?;
        write_completion(writer, hash, end)
    }
}

pub(in crate::repository::transfer) struct Delta {
    format: Format,
    file: File,
    index: BTreeMap<Id, (u64, usize)>,
    root: Id,
    revision: Id,
    base: Id,
    digest: blake3::Hash,
    origins: Option<git_bridge::StagedOrigins>,
}

impl Delta {
    // The HTTP/2 receiver already bounded the complete file length. Keep
    // offsets into that anonymous file; don't spool a second object archive.
    pub(in crate::repository::transfer) fn read(
        mut file: File,
        base: Id,
        revision: Id,
        format: Format,
    ) -> Result<Self> {
        let (magic, end) = markers(format)?;
        file.rewind()?;
        let mut reader = BufReader::new(file);
        let mut hash = blake3::Hasher::new();
        if read_hashed::<8>(&mut reader, &mut hash)? != *magic {
            return Err(invalid("history delta version/magic"));
        }
        let mut id =
            || -> Result<Id> { Ok(Id::from_bytes(&read_hashed::<33>(&mut reader, &mut hash)?)?) };
        if id()? != base
            || id()? != revision
            || base == revision
            || base.kind != crate::REVISION_KIND
        {
            return Err(invalid(
                "history delta does not match the exact base and tip",
            ));
        }
        let root = id()?;
        check_roots(root, Some(revision))?;
        let has_origins = match read_hashed::<1>(&mut reader, &mut hash)?[0] {
            0 => false,
            1 => true,
            _ => return Err(invalid("history delta origin tag")),
        };
        let count = u64::from_le_bytes(read_hashed::<8>(&mut reader, &mut hash)?);
        if count == 0 || count > MAX_OBJECTS as u64 {
            return Err(Error::Limit("history delta object count"));
        }
        let mut index = BTreeMap::new();
        let mut previous = None;
        let mut offset = HEADER_BYTES;
        for _ in 0..count {
            let (id, payload) = read_record(&mut reader, &mut hash, &mut previous, format, None)?;
            offset += RECORD_HEADER_BYTES;
            index.insert(id, (offset, payload.len()));
            offset += payload.len() as u64;
        }
        let origins = has_origins
            .then(|| origins::read(&mut reader, &mut hash))
            .transpose()?;
        let digest = hash.finalize();
        read_completion(&mut reader, hash, end)?;
        Ok(Self {
            format,
            file: reader.into_inner(),
            index,
            root,
            revision,
            base,
            digest,
            origins,
        })
    }

    pub(in crate::repository::transfer) fn receive(
        mut self,
        repo: &mut Repository,
        name: &RefName,
        expected: Option<RefValue>,
        key: &str,
    ) -> Result<RefReceipt> {
        check_request_key(key)?;
        let revision = self.revision;
        if expected.is_some_and(|tip| tip.revision != self.base) {
            return Err(invalid(
                "history delta base does not match the incoming lease",
            ));
        }
        let update = RefUpdate {
            name,
            lease: expected.map_or(RefLease::Generation(0), RefLease::Exact),
            operation: RefOperation::SyncHistory { revision },
            key,
        };
        // Verify local custody by itself, before admitting the incoming bytes
        // to any graph loader. A duplicate never stands in for retained bytes.
        let base = Export::authored_as(repo, self.base, self.format)?;
        self.verify(&repo.connection, &base)?;
        let prepared = Prepared::for_records(self.file, self.index, &repo.connection)?;
        repo.publish_reference(update, |tx| {
            prepared.install_with_origins(tx, self.origins)?;
            Ok(revision)
        })
    }

    /// Advance a detached checkpoint inside an unpublished fresh project.
    /// No remote-tracking name or live files are needed for the base.
    pub(in crate::repository::transfer) fn select_in_clone(
        mut self,
        repo: &mut Repository,
        checkpoint: Selection,
    ) -> Result<Selection> {
        if checkpoint.revision != Some(self.base) || repo.status()? != checkpoint {
            return Err(invalid("clone delta lost its exact checkpoint"));
        }
        let base = Export::authored_as(repo, self.base, self.format)?;
        self.verify(&repo.connection, &base)?;
        let prepared = Prepared::for_records(self.file, self.index, &repo.connection)?;
        let mutation = Mutation::Select {
            revision: self.revision,
        };
        Ok(repo
            .publish_with(checkpoint.generation, "clone-target", mutation, |tx| {
                prepared.install_with_origins(tx, self.origins)
            })?
            .after)
    }

    pub(in crate::repository::transfer) fn publish(
        mut self,
        repo: &mut Repository,
        request: &super::super::publication::Publication<'_>,
    ) -> Result<super::super::publication::Outcome> {
        if self.revision != request.revision
            || request.expected.map(|tip| tip.revision) != Some(self.base)
        {
            return Err(invalid(
                "publication delta does not match the leased base and tip",
            ));
        }
        // Even stale or repeated requests must be structurally valid deltas.
        // This reads the retained base alone before loading any uploaded bytes.
        let base = Export::authored_as(repo, self.base, self.format)?;
        self.verify(&repo.connection, &base)?;
        let intent = request.intent(self.digest)?;
        if let Some(prior) = request.recover(repo, intent)? {
            return Ok(prior);
        }
        let prepared = Prepared::for_records(self.file, self.index, &repo.connection);
        request.finish(repo, intent, |tx| {
            prepared?.install_with_origins(tx, self.origins)
        })
    }

    fn verify(&mut self, connection: &Connection, base: &Export) -> Result<()> {
        let Self {
            file,
            index,
            root,
            revision,
            origins,
            format,
            ..
        } = self;
        if index.keys().any(|id| base.ids.contains(id)) {
            return Err(invalid("history delta repeats an object from the base"));
        }
        let mut row = connection.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        // No arbitrary local rows may fill holes left by the sender.
        let mut load = |id| {
            if let Some(&(offset, length)) = index.get(&id) {
                Ok(DecodedObject::decode_owned(
                    id,
                    read_at(file, offset, length)?,
                )?)
            } else if base.ids.contains(&id) {
                query_payload(&mut row, id, |raw| Ok(DecodedObject::decode(id, raw)?))?
                    .ok_or(Error::MissingObject(id))
            } else {
                Err(Error::MissingObject(id))
            }
        };
        let mut origin_ids = BTreeSet::new();
        let visited = verify_history(*root, Some(*revision), format.blob_limit(), |id| {
            let record = load(id)?;
            if let Object::Revision(r) = record.object() {
                if id == *revision && r.root != *root {
                    return Err(invalid("history delta requires clean authored source"));
                }
                if r.git_origin.is_some() {
                    origin_ids.insert(id);
                }
            }
            Ok(record)
        })?;
        if !visited.contains(&self.base) {
            return Err(invalid("history delta tip does not own the exact base"));
        }
        if !visited.difference(&base.ids).eq(index.keys()) {
            return Err(invalid("history delta contains non-owning objects"));
        }
        if let Some(evidence) = origins {
            evidence.require_exact(&origin_ids)?;
            let combined = super::origins::qualify(
                &origin_ids,
                |id| Ok(load(id)?.into_object()),
                |id, _| evidence.commit(id),
            )?;
            if base
                .claims
                .iter()
                .any(|(id, claim)| combined.get(id) != Some(claim))
            {
                return Err(invalid("history delta changes a retained Git origin"));
            }
        } else if !origin_ids.is_empty() {
            return Err(invalid("missing required Git origin"));
        }
        Ok(())
    }
}
