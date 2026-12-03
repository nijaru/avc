//! Bounded-record staging for history edits that publish through SQLite.
use super::*;
use std::io::{Seek, SeekFrom};

/// An exact, missing-only batch prepared outside the repository write lock.
/// Scratch is neither repository authority nor a publication receipt.
#[derive(Default)]
pub(super) struct StagedObjects {
    file: Option<File>,
    index: BTreeMap<Id, (u64, usize)>,
}

impl StagedObjects {
    pub(super) fn ids(&self) -> impl Iterator<Item = &Id> {
        self.index.keys()
    }

    #[cfg(unix)]
    pub(super) fn contains(&self, id: Id) -> bool {
        self.index.contains_key(&id)
    }

    pub(super) fn stage_object(
        &mut self,
        connection: &Connection,
        id: Id,
        object: &Object,
    ) -> Result<()> {
        match object {
            Object::Blob(bytes) => self.stage(connection, id, bytes),
            _ => self.stage(connection, id, &encode_bounded(object)?),
        }
    }

    pub(super) fn stage(&mut self, connection: &Connection, id: Id, payload: &[u8]) -> Result<()> {
        self.stage_with(connection, id, payload, || Ok(tempfile::tempfile()?))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn stage_observed(
        &mut self,
        connection: &Connection,
        directory: &Path,
        id: Id,
        payload: &[u8],
    ) -> Result<()> {
        self.stage_with(connection, id, payload, || {
            observed_payloads::scratch_outside(directory)
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn retain_owning(&mut self, owning: &BTreeSet<Id>) {
        self.index.retain(|id, _| owning.contains(id));
    }

    fn stage_with(
        &mut self,
        connection: &Connection,
        id: Id,
        payload: &[u8],
        scratch: impl FnOnce() -> Result<File>,
    ) -> Result<()> {
        bounded_object_length(id.kind, payload.len() as u64)?;
        if let Some(existing) = self.read(id)? {
            if existing != payload {
                return Err(invalid("object collision"));
            }
            return Ok(());
        }
        if with_verified_object_payload(connection, id, |existing| {
            if existing != payload {
                return Err(invalid("object collision"));
            }
            Ok(())
        })?
        .is_some()
        {
            return Ok(());
        }
        if self.index.len() >= MAX_OBJECTS {
            return Err(Error::Limit("staged objects"));
        }
        let file = match &mut self.file {
            Some(file) => file,
            slot @ None => slot.insert(scratch()?),
        };
        let offset = file.seek(SeekFrom::End(0))?;
        file.write_all(payload)?;
        self.index.insert(id, (offset, payload.len()));
        Ok(())
    }

    pub(super) fn read(&mut self, id: Id) -> Result<Option<Vec<u8>>> {
        let Some(&(offset, length)) = self.index.get(&id) else {
            return Ok(None);
        };
        let file = self.file.as_mut().expect("indexed objects have scratch");
        verify_staged_payload(id, read_at(file, offset, length)?).map(Some)
    }

    #[cfg(unix)]
    pub(super) fn read_shared(&self, id: Id) -> Result<Option<Vec<u8>>> {
        use std::os::unix::fs::FileExt;

        let Some(&(offset, length)) = self.index.get(&id) else {
            return Ok(None);
        };
        let mut payload = vec![0; length];
        self.file
            .as_ref()
            .expect("indexed objects have scratch")
            .read_exact_at(&mut payload, offset)?;
        verify_staged_payload(id, payload).map(Some)
    }

    pub(super) fn install(&mut self, tx: &Connection) -> Result<()> {
        let ids = self.index.keys().copied().collect::<Vec<_>>();
        install_records(tx, ids, |id| self.read(id)?.ok_or(Error::MissingObject(id)))
    }
}

/// Compare exact prepared bytes against any retained rows, including direct
/// dependencies, before deciding that a record needs installation.
pub(super) fn missing_records<B: AsRef<[u8]>>(
    connection: &Connection,
    ids: impl IntoIterator<Item = Id>,
    mut read: impl FnMut(Id) -> Result<B>,
) -> Result<Vec<Id>> {
    let mut missing = Vec::new();
    for id in ids {
        if with_verified_object_payload(connection, id, |existing| {
            if read(id)?.as_ref() != existing {
                return Err(invalid("object collision"));
            }
            Ok(())
        })?
        .is_none()
        {
            missing.push(id);
        }
    }
    Ok(missing)
}

/// Recheck every concurrent winner before inserting anything. Installing a
/// child first must not mask an already damaged retained parent.
pub(super) fn install_records<B: AsRef<[u8]>>(
    tx: &Connection,
    ids: impl IntoIterator<Item = Id>,
    mut read: impl FnMut(Id) -> Result<B>,
) -> Result<()> {
    let missing = missing_records(tx, ids, &mut read)?;
    if !missing.is_empty() {
        let mut insert = tx.prepare("INSERT INTO objects VALUES (?1, ?2, ?3)")?;
        for id in missing {
            let payload = read(id)?;
            let payload = payload.as_ref();
            insert.execute(params![
                id.to_bytes()?.as_slice(),
                payload.len() as i64,
                payload
            ])?;
        }
    }
    Ok(())
}

fn verify_staged_payload(id: Id, payload: Vec<u8>) -> Result<Vec<u8>> {
    if Id::hash(id.kind, &payload)? != id {
        return Err(invalid("object hash mismatch"));
    }
    Ok(payload)
}

pub(super) fn read_at(file: &mut File, offset: u64, length: usize) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spool_checks_dedup_winners_before_any_insert() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(dir.path()).unwrap();
        let mut scratch = Engine::new();
        let empty = scratch.empty().unwrap();
        let blob = scratch.blob(b"new child".to_vec()).unwrap();
        let parent = scratch
            .edit(
                empty,
                &[crate::engine::Edit {
                    path: vec![b"file".to_vec()],
                    expected: Entry::Absent,
                    value: Entry::File {
                        blob,
                        executable: false,
                    },
                }],
            )
            .unwrap();
        let payload = encode_bounded(scratch.object(parent).unwrap()).unwrap();
        let mut objects = StagedObjects::default();
        objects.stage(&repo.connection, blob, b"new child").unwrap();
        objects.stage(&repo.connection, parent, &payload).unwrap();
        objects.stage(&repo.connection, blob, b"new child").unwrap();
        assert!(objects.stage(&repo.connection, blob, b"collision").is_err());
        let tx = repo
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute(
            "INSERT INTO objects VALUES (?1, ?2, ?3)",
            params![
                parent.to_bytes().unwrap().as_slice(),
                payload.len() as i64,
                payload
            ],
        )
        .unwrap();
        assert!(matches!(objects.install(&tx), Err(Error::MissingObject(id)) if id == blob));
        assert!(read_object_optional(&tx, blob).unwrap().is_none());
        tx.rollback().unwrap();
        let tx = repo
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        objects.install(&tx).unwrap();
        tx.commit().unwrap();
        repo.verify(parent).unwrap();
    }

    #[test]
    fn retained_blob_must_match_in_both_staging_and_install() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(dir.path()).unwrap();
        let blob = Id::hash(crate::BLOB_KIND, b"good").unwrap();
        let mut objects = StagedObjects::default();
        objects.stage(&repo.connection, blob, b"good").unwrap();
        let tx = repo.connection.transaction().unwrap();
        tx.execute(
            "INSERT INTO objects VALUES (?1, 4, ?2)",
            params![blob.to_bytes().unwrap().as_slice(), b"evil"],
        )
        .unwrap();
        let mut fresh = StagedObjects::default();
        assert!(matches!(
            fresh.stage(&tx, blob, b"good"),
            Err(error) if error.to_string().contains("object hash mismatch")
        ));
        assert!(matches!(
            objects.install(&tx),
            Err(error) if error.to_string().contains("object hash mismatch")
        ));
        tx.rollback().unwrap();
        objects.install(&repo.connection).unwrap();
        assert!(matches!(
            fresh.stage(&repo.connection, blob, b"evil"),
            Err(error) if error.to_string().contains("object collision")
        ));
        fresh.stage(&repo.connection, blob, b"good").unwrap();
        assert_eq!(fresh.ids().count(), 0);
        objects.install(&repo.connection).unwrap();
    }

    #[test]
    fn spool_refuses_same_size_damage_on_install() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(dir.path()).unwrap();
        let mut objects = StagedObjects::default();
        let blob = Id::hash(crate::BLOB_KIND, b"good").unwrap();
        objects.stage(&repo.connection, blob, b"good").unwrap();
        let file = objects.file.as_mut().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(b"evil").unwrap();
        let tx = repo
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert!(
            objects
                .install(&tx)
                .unwrap_err()
                .to_string()
                .contains("object hash mismatch")
        );
        assert!(read_object_optional(&tx, blob).unwrap().is_none());
        tx.rollback().unwrap();
    }
}
