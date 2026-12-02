//! Bounded raw Git origin custody before transactional publication.
use super::*;
use crate::git::GitCommit;
use std::io::BufWriter;

struct Slot {
    commit: GitOid,
    offset: u64,
    length: usize,
    digest: [u8; 32],
}

#[derive(Default)]
pub(in crate::repository) struct OriginSpool {
    file: Option<BufWriter<File>>,
    slots: BTreeMap<Id, Slot>,
    offset: u64,
}

impl OriginSpool {
    pub(in crate::repository) fn add(&mut self, id: Id, commit: GitOid, raw: &[u8]) -> Result<()> {
        if self.slots.len() == MAX_OBJECTS {
            return Err(Error::Limit("history origin count"));
        }
        if id.kind != crate::REVISION_KIND || self.slots.contains_key(&id) {
            return Err(invalid("origin spool requires unique revision IDs"));
        }
        let length = bounded_length(raw.len() as u64)?;
        let digest = *blake3::hash(raw).as_bytes();
        let file = match &mut self.file {
            Some(file) => file,
            slot @ None => slot.insert(BufWriter::new(tempfile::tempfile()?)),
        };
        file.write_all(raw)?;
        self.slots.insert(
            id,
            Slot {
                commit,
                offset: self.offset,
                length,
                digest,
            },
        );
        self.offset += length as u64;
        Ok(())
    }

    pub(in crate::repository) fn finish(self) -> Result<Option<StagedOrigins>> {
        let Some(file) = self.file else {
            return Ok(None);
        };
        Ok(Some(StagedOrigins {
            file: file.into_inner().map_err(|e| e.into_error())?,
            slots: self.slots,
        }))
    }
}

pub(in crate::repository) struct StagedOrigins {
    file: File,
    slots: BTreeMap<Id, Slot>,
}

impl StagedOrigins {
    pub(in crate::repository) fn require_exact(&self, ids: &BTreeSet<Id>) -> Result<()> {
        if self.slots.keys().any(|id| !ids.contains(id)) {
            return Err(invalid("unexpected origin or noncanonical origin order"));
        }
        if self.slots.len() != ids.len() {
            return Err(invalid("missing required Git origin"));
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::repository) fn optional_commit(&mut self, id: Id) -> Result<Option<GitCommit>> {
        self.slots
            .contains_key(&id)
            .then(|| self.commit(id))
            .transpose()
    }

    pub(in crate::repository) fn commit(&mut self, id: Id) -> Result<GitCommit> {
        let slot = self
            .slots
            .get(&id)
            .ok_or_else(|| invalid("missing required Git origin"))?;
        let raw = super::super::staged_objects::read_at(&mut self.file, slot.offset, slot.length)?;
        if *blake3::hash(&raw).as_bytes() != slot.digest {
            return Err(invalid("staged Git origin changed after reading"));
        }
        GitCommit::decode(slot.commit, raw)
    }

    pub(in crate::repository) fn scope(&self) -> Result<OriginScope> {
        OriginScope::from_claims(
            self.slots
                .iter()
                .map(|(&id, slot)| (id, slot.commit, slot.digest)),
        )
    }

    fn origin(&mut self, id: Id) -> Result<GitOrigin> {
        let commit = self.commit(id)?;
        Ok(GitOrigin {
            revision: id,
            commit: commit.oid,
            tree: commit.tree,
            parents: commit.parents,
            raw_commit: commit.raw,
        })
    }

    // Run before inserting any new objects, under the same writer lock.
    pub(in crate::repository) fn missing(&mut self, connection: &Connection) -> Result<Vec<Id>> {
        let ids = self.slots.keys().copied().collect::<Vec<_>>();
        let mut missing = Vec::new();
        for id in ids {
            if git_bridge::origin_missing(connection, &self.origin(id)?)? {
                missing.push(id);
            }
        }
        Ok(missing)
    }

    pub(in crate::repository) fn install(
        &mut self,
        connection: &Connection,
        missing: Vec<Id>,
    ) -> Result<()> {
        for id in missing {
            git_bridge::insert_origin(connection, &self.origin(id)?)?;
        }
        Ok(())
    }
}
