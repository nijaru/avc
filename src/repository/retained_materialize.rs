//! Materialize an exact source from a SQLite read snapshot and optional scratch.
use super::*;
use crate::{
    engine::{CheckedSources, GraphRecord},
    materialize::{self, RestoreSource},
};
use rusqlite::Transaction;

impl Repository {
    /// Write a retained source into a fresh directory without registering it.
    /// See [`materialize::restore`] for destination rules and failure behavior.
    pub fn restore_source(&self, root: Id, destination: &Path) -> Result<()> {
        with_snapshot_source(self, root, None, |source| {
            materialize::restore_checked_to(source, root, destination, fresh_checkout_limits())
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn restore_retained_at(
    repo: &Repository,
    root: Id,
    parent: &File,
    name: &std::ffi::OsStr,
) -> Result<()> {
    with_snapshot_source(repo, root, None, |source| {
        materialize::restore_checked_at(source, root, parent, name, fresh_checkout_limits())
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn restore_staged_at(
    repo: &Repository,
    root: Id,
    staged: &StagedObjects,
    parent: &File,
    name: &std::ffi::OsStr,
) -> Result<()> {
    with_snapshot_source(repo, root, Some(staged), |source| {
        materialize::restore_checked_at(source, root, parent, name, fresh_checkout_limits())
    })
}

/// A fresh checkout pays for every expanded occurrence. This does not set
/// the affected-byte budget of a move in an existing worktree.
fn fresh_checkout_limits() -> Limits {
    const MAX_EXPANDED_BYTES: usize = if cfg!(feature = "experimental-large-blobs") {
        512 * 1024 * 1024
    } else {
        MAX_CLOSURE_BYTES
    };
    Limits {
        bytes: MAX_EXPANDED_BYTES,
        ..limits()
    }
}

fn with_snapshot_source(
    repo: &Repository,
    root: Id,
    staged: Option<&StagedObjects>,
    restore: impl FnOnce(&SnapshotSource<'_, '_>) -> materialize::Result<()>,
) -> Result<()> {
    repo.ensure_idle()?;
    let tx = repo.connection.unchecked_transaction()?;
    let checked = {
        let mut row = tx.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        source_inventory::verify_sources([root], source_limits(), |id| match staged {
            Some(staged) => overlay_record(&tx, &mut row, staged, id),
            None => read_graph_record(&mut row, id),
        })?
    };
    // The read snapshot and immutable borrow of scratch bind every payload
    // read to the verified inventory. Both end before registration.
    restore(&SnapshotSource {
        checked,
        tx: &tx,
        staged,
    })
    .map_err(Error::Materialize)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn overlay_record(
    tx: &Transaction<'_>,
    row: &mut rusqlite::Statement<'_>,
    staged: &StagedObjects,
    id: Id,
) -> Result<GraphRecord<Object>> {
    if let Some(record) = query_payload(row, id, |raw| {
        let record = decode_graph_record(id, raw)?;
        if let Some(other) = staged.read_shared(id)?
            && raw != other.as_slice()
        {
            return Err(invalid("object collision"));
        }
        // A retained parent cannot suddenly get custody of a missing child
        // from scratch. Other missing children fail the ordinary graph walk.
        if let Some(object) = record.object() {
            for child in owning_refs(object)
                .into_iter()
                .filter(|id| staged.contains(*id))
            {
                let retained: bool = tx
                    .prepare_cached("SELECT EXISTS(SELECT 1 FROM objects WHERE id = ?1)")?
                    .query_row([child.to_bytes()?.as_slice()], |row| row.get(0))?;
                if !retained {
                    return Err(Error::MissingObject(child));
                }
            }
        }
        Ok(record)
    })? {
        return Ok(record);
    }
    let raw = staged.read_shared(id)?.ok_or(Error::MissingObject(id))?;
    decode_graph_record(id, &raw)
}

struct SnapshotSource<'a, 'conn> {
    checked: CheckedSources<Object, 1>,
    tx: &'a Transaction<'conn>,
    staged: Option<&'a StagedObjects>,
}

impl RestoreSource for SnapshotSource<'_, '_> {
    fn metadata(&self, id: Id) -> materialize::Result<&Object> {
        self.checked
            .records()
            .get(&id)
            .and_then(|record| record.object())
            .ok_or_else(|| crate::Error::NeedObjects(id).into())
    }

    fn blob_len(&self, id: Id) -> materialize::Result<usize> {
        if id.kind != crate::BLOB_KIND {
            return Err(crate::Error::Invalid("expected source blob".to_owned()).into());
        }
        self.checked
            .records()
            .get(&id)
            .map(|record| record.encoded_len())
            .ok_or_else(|| crate::Error::NeedObjects(id).into())
    }

    fn with_blob<T>(
        &self,
        id: Id,
        use_blob: impl FnOnce(&[u8]) -> materialize::Result<T>,
    ) -> materialize::Result<T> {
        let len = self.blob_len(id)?;
        // The snapshot already authenticated this exact object. Borrow its
        // bytes from the checked row rather than copying or rehashing them.
        let load = || -> Result<_> {
            let mut row = self
                .tx
                .prepare_cached("SELECT length, payload FROM objects WHERE id = ?1")?;
            // Preserve the FnOnce callback on a missing retained row so the
            // staged blob, if any, can supply the same verified identity.
            let mut use_blob = Some(use_blob);
            let mut supply = |payload: &[u8]| {
                if payload.len() != len {
                    return Err(invalid("unexpected length in verified source snapshot"));
                }
                Ok(use_blob.take().expect("one payload per object")(payload))
            };
            if let Some(result) = query_payload(&mut row, id, &mut supply)? {
                return Ok(result);
            }
            let payload = match self.staged {
                Some(staged) => staged.read_shared(id)?,
                None => None,
            }
            .ok_or(Error::MissingObject(id))?;
            supply(&payload)
        };
        load().map_err(|error| materialize::Error::SourceRead(Box::new(error)))?
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn verified_staged_source_cannot_cover_damage_in_retained_rows() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        fs::create_dir(&project).unwrap();
        let repo = Repository::init(&project).unwrap();
        let parent = File::open(temp.path()).unwrap();
        let mut engine = Engine::new();
        let empty = engine.empty().unwrap();
        let blob = engine.blob(b"staged".to_vec()).unwrap();
        let root = engine
            .edit(
                empty,
                &[crate::engine::Edit {
                    path: vec![b"file".to_vec()],
                    expected: Entry::Absent,
                    value: Entry::File {
                        blob,
                        executable: true,
                    },
                }],
            )
            .unwrap();
        let mut staged = StagedObjects::default();
        for id in [root, blob] {
            staged
                .stage_object(&repo.connection, id, engine.object(id).unwrap())
                .unwrap();
        }
        let restore = |name| restore_staged_at(&repo, root, &staged, &parent, OsStr::new(name));
        restore("fresh").unwrap();
        assert_eq!(fs::read(temp.path().join("fresh/file")).unwrap(), b"staged");
        assert!(
            read_object_optional(&repo.connection, root)
                .unwrap()
                .is_none()
        );

        let insert = |id: Id, payload: &[u8]| {
            repo.connection
                .execute(
                    "INSERT INTO objects VALUES (?1, ?2, ?3)",
                    params![
                        id.to_bytes().unwrap().as_slice(),
                        payload.len() as i64,
                        payload,
                    ],
                )
                .unwrap();
        };
        insert(root, &encode_bounded(engine.object(root).unwrap()).unwrap());
        // A retained parent had lost its child. Don't borrow the staged child
        // to make the retained closure appear intact.
        assert!(matches!(restore("missing-child"), Err(Error::MissingObject(id)) if id == blob));
        assert!(!temp.path().join("missing-child").exists());
        insert(blob, b"damage");
        assert!(
            restore("damaged-child")
                .unwrap_err()
                .to_string()
                .contains("hash mismatch")
        );
        assert!(!temp.path().join("damaged-child").exists());
    }
}
