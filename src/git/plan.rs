//! Immutable candidate payloads and target preflight. Long native histories
//! retain a bounded inline prefix and spill the rest to private scratch.
use super::{Budget, GitOid, GitStore, Kind, SourceBudget, SyntaxBatch, hash_object, invalid};
use crate::repository::Result;
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    sync::Mutex,
};

const INLINE_BYTES: usize = 4 * 1024 * 1024;

struct Spool {
    file: Mutex<File>,
    end: u64,
}

enum Payload {
    Inline(Vec<u8>),
    Staged {
        offset: u64,
        length: usize,
        digest: blake3::Hash,
    },
}
impl Payload {
    fn len(&self) -> usize {
        match self {
            Self::Inline(bytes) => bytes.len(),
            Self::Staged { length, .. } => *length,
        }
    }
}

#[derive(Default)]
pub(super) struct PlannedObjects {
    objects: BTreeMap<GitOid, (Kind, Payload)>,
    budget: Budget,
    unchecked: Vec<GitOid>,
    scope: SourceBudget,
    spool: Option<Spool>,
    // Present only when qualifying a projection, never for installation.
    proof_blobs: Option<BTreeMap<GitOid, crate::Id>>,
}
impl PlannedObjects {
    pub(super) fn history() -> Self {
        Self {
            scope: SourceBudget::History,
            ..Self::default()
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", test))]
    pub(super) fn history_projection() -> Self {
        Self {
            scope: SourceBudget::History,
            ..Self::source_projection()
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", test))]
    pub(super) fn source_projection() -> Self {
        Self {
            scope: SourceBudget::Streamed,
            proof_blobs: Some(BTreeMap::new()),
            ..Self::default()
        }
    }

    fn byte_limit(&self) -> usize {
        self.scope.bytes()
    }

    pub(super) fn add_source(&mut self, id: crate::Id, kind: Kind, raw: &[u8]) -> Result<GitOid> {
        if kind != Kind::Blob || self.proof_blobs.is_none() {
            return self.add(kind, raw);
        }
        let oid = hash_object(kind, raw)?;
        let limit = self.byte_limit();
        let blobs = self.proof_blobs.as_mut().expect("projection-only source");
        if self.objects.contains_key(&oid) {
            return Err(invalid("Git hash collision"));
        }
        if let Some(previous) = blobs.get(&oid) {
            // One verified native blob identity encodes its exact bytes.
            // Distinct identities with the same Git OID cannot be deduplicated.
            if *previous != id {
                return Err(invalid("Git hash collision"));
            }
        } else {
            self.budget
                .add_with_limit(raw.len(), kind.byte_limit(), limit)?;
            blobs.insert(oid, id);
        }
        Ok(oid)
    }

    pub(super) fn add(&mut self, kind: Kind, raw: &[u8]) -> Result<GitOid> {
        let oid = hash_object(kind, raw)?;
        if let Some(blobs) = &self.proof_blobs {
            if kind == Kind::Blob {
                return Err(invalid("Git projection requires verified blob identity"));
            }
            if blobs.contains_key(&oid) {
                return Err(invalid("Git hash collision"));
            }
        }
        if let Some((previous_kind, previous)) = self.objects.get(&oid) {
            if *previous_kind != kind || self.read(previous)?.as_ref() != raw {
                return Err(invalid("Git hash collision"));
            }
            return Ok(oid);
        }
        let limit = self.byte_limit();
        self.budget
            .add_with_limit(raw.len(), kind.byte_limit(), limit)?;
        let spill = matches!(self.scope, SourceBudget::History) && self.budget.bytes > INLINE_BYTES;
        let payload = if !spill {
            Payload::Inline(raw.to_vec())
        } else {
            if self.spool.is_none() {
                self.spool = Some(Spool {
                    file: Mutex::new(tempfile::tempfile()?),
                    end: 0,
                });
            }
            let spool = self.spool.as_mut().expect("initialized Git plan spool");
            let offset = spool.end;
            let file = spool
                .file
                .get_mut()
                .map_err(|_| invalid("Git plan spool lock"))?;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(raw)?;
            spool.end += raw.len() as u64;
            Payload::Staged {
                offset,
                length: raw.len(),
                digest: blake3::hash(raw),
            }
        };
        self.objects.insert(oid, (kind, payload));
        // Blobs have no stock Git grammar beyond the exact hash.
        if kind != Kind::Blob {
            self.unchecked.push(oid);
        }
        Ok(oid)
    }

    pub(super) fn kind(&self, oid: GitOid) -> Option<Kind> {
        self.objects.get(&oid).map(|(kind, _)| *kind).or_else(|| {
            self.proof_blobs
                .as_ref()
                .filter(|blobs| blobs.contains_key(&oid))
                .map(|_| Kind::Blob)
        })
    }

    pub(super) fn payload(&self, oid: GitOid) -> Result<(Kind, Cow<'_, [u8]>)> {
        let (kind, payload) = self
            .objects
            .get(&oid)
            .ok_or_else(|| invalid("Git plan does not retain the requested payload"))?;
        Ok((*kind, self.read(payload)?))
    }

    fn read<'a>(&self, payload: &'a Payload) -> Result<Cow<'a, [u8]>> {
        let (offset, length, digest) = match payload {
            Payload::Inline(bytes) => return Ok(Cow::Borrowed(bytes)),
            Payload::Staged {
                offset,
                length,
                digest,
            } => (*offset, *length, *digest),
        };
        let mut bytes = vec![0; length];
        {
            let mut file = self
                .spool
                .as_ref()
                .expect("staged Git plan payload")
                .file
                .lock()
                .map_err(|_| invalid("Git plan spool lock"))?;
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut bytes)?;
        }
        if blake3::hash(&bytes) != digest {
            return Err(invalid("staged Git candidate changed after planning"));
        }
        Ok(Cow::Owned(bytes))
    }

    pub(super) fn validate_pending(&mut self, store: &GitStore) -> Result<()> {
        self.check_syntax(store, self.unchecked.iter().copied())?;
        self.unchecked.clear();
        Ok(())
    }

    fn check_syntax(&self, store: &GitStore, ids: impl Iterator<Item = GitOid>) -> Result<()> {
        let mut batch = SyntaxBatch::default();
        for oid in ids {
            if self.kind(oid) != Some(Kind::Blob) {
                let (kind, raw) = self.payload(oid)?;
                batch.add(store, kind, oid, &raw)?;
            }
        }
        batch.finish(store)
    }

    pub(super) fn write(&self, store: &GitStore) -> Result<()> {
        let missing = self.preflight(store)?;
        self.install_missing(store, &missing)
    }

    fn require_payloads(&self) -> Result<()> {
        if self.proof_blobs.is_some() {
            return Err(invalid("a Git projection proof cannot install objects"));
        }
        Ok(())
    }

    pub(super) fn preflight(&self, store: &GitStore) -> Result<Vec<GitOid>> {
        self.require_payloads()?;
        // Check structured-object admission in this store, and check every
        // present slot against the exact bytes in the plan, including blobs.
        // Opaque references outside the plan are not availability claims.
        self.check_syntax(store, self.objects.keys().copied())?;
        let mut missing = store.missing_planned_slots(self, self.objects.keys().copied())?;
        for (&oid, (kind, raw)) in &self.objects {
            if *kind == Kind::Tree && raw.len() == 0 && !store.stored_empty_tree(oid)? {
                // The batch reader normally sees Git's synthesized empty
                // tree even if its physical slot is missing.
                if let Err(index) = missing.binary_search(&oid) {
                    missing.insert(index, oid);
                }
            }
        }
        Ok(missing)
    }

    // Use only a checked missing set from this plan. A private scratch store
    // can take that subset before borrowing the checked receiver read-only.
    pub(super) fn install_missing(&self, store: &GitStore, missing: &[GitOid]) -> Result<()> {
        self.require_payloads()?;
        if missing.is_empty() {
            return Ok(());
        }
        for &oid in missing {
            let (kind, raw) = self.payload(oid)?;
            if store.hash(kind, &raw, true)? != oid {
                return Err(invalid("Git write hash mismatch"));
            }
        }
        // hash-object -w can succeed without replacing a corrupt loose slot.
        // Read back every installed object before the caller publishes a ref.
        if !store
            .missing_planned_slots(self, missing.iter().copied())?
            .is_empty()
        {
            return Err(invalid("missing written Git object"));
        }
        for &oid in missing {
            let (kind, raw) = &self.objects[&oid];
            if *kind == Kind::Tree && raw.len() == 0 && !store.stored_empty_tree(oid)? {
                return Err(invalid("written Git empty tree is not physically stored"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_counts_verified_blobs_without_retaining_payloads() {
        let mut proof = PlannedObjects::history_projection();
        let blob = vec![b'x'; INLINE_BYTES + 1];
        let id = crate::Object::Blob(blob.clone()).id().unwrap();
        let oid = proof.add_source(id, Kind::Blob, &blob).unwrap();
        assert_eq!(oid, hash_object(Kind::Blob, &blob).unwrap());
        assert_eq!(proof.kind(oid), Some(Kind::Blob));
        assert_eq!(proof.budget.bytes, blob.len());
        assert_eq!(proof.add_source(id, Kind::Blob, &blob).unwrap(), oid);
        assert_eq!(proof.budget.bytes, blob.len());
        assert!(proof.objects.is_empty());
        assert!(proof.spool.is_none());
        assert!(proof.payload(oid).is_err());
        // An observed cross-identity alias must not be accepted as a duplicate.
        let other = crate::Object::Blob(vec![b'y']).id().unwrap();
        assert!(
            proof
                .add_source(other, Kind::Blob, &blob)
                .unwrap_err()
                .to_string()
                .contains("Git hash collision")
        );
        assert!(proof.require_payloads().is_err());
    }

    #[test]
    fn source_projection_charges_blob_facts_and_metadata_against_the_same_cap() {
        let mut proof = PlannedObjects::source_projection();
        proof.budget.bytes = crate::repository::MAX_SOURCE_BYTES - 1;
        let blob = b"x";
        let id = crate::Id::hash(crate::BLOB_KIND, blob).unwrap();
        let oid = proof.add_source(id, Kind::Blob, blob).unwrap();
        assert_eq!(proof.add_source(id, Kind::Blob, blob).unwrap(), oid);
        assert!(matches!(
            proof.add(Kind::Commit, b"y"),
            Err(crate::repository::Error::Limit("Git/native closure"))
        ));
        let other = crate::Id::hash(crate::BLOB_KIND, b"z").unwrap();
        assert!(matches!(
            proof.add_source(other, Kind::Blob, b"z"),
            Err(crate::repository::Error::Limit("Git/native closure"))
        ));
        assert!(proof.require_payloads().is_err());
    }

    #[test]
    fn staged_payloads_survive_dedup_reads_and_reject_changed_or_short_bytes() {
        let mut plan = PlannedObjects::history();
        let inline = vec![b'a'; INLINE_BYTES];
        let first = plan.add(Kind::Blob, &inline).unwrap();
        let next = plan.add(Kind::Blob, b"spooled").unwrap();
        let empty = plan.add(Kind::Tree, b"").unwrap();
        assert_eq!(plan.add(Kind::Blob, b"spooled").unwrap(), next);
        let last = plan.add(Kind::Blob, b"appended").unwrap();
        for (&oid, (_, slot)) in &plan.objects {
            let (expected, staged): (&[u8], bool) = if oid == first {
                (&inline, false)
            } else if oid == next {
                (b"spooled", true)
            } else if oid == empty {
                (b"", true)
            } else {
                assert_eq!(oid, last);
                (b"appended", true)
            };
            let raw = plan.read(slot).unwrap();
            assert_eq!(raw.as_ref(), expected);
            assert_eq!(matches!(raw, Cow::Owned(_)), staged);
        }
        let file = plan.spool.as_mut().unwrap().file.get_mut().unwrap();
        file.rewind().unwrap();
        file.write_all(b"Spooled").unwrap();
        file.set_len(7).unwrap();
        assert!(
            plan.payload(next)
                .unwrap_err()
                .to_string()
                .contains("changed after planning")
        );
        assert!(
            matches!(plan.payload(last), Err(crate::repository::Error::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof)
        );
        assert_eq!(plan.payload(empty).unwrap().1.as_ref(), b"");
    }
}
