//! Materialize an exact retained source from one SQLite read snapshot.
use super::*;
use crate::{
    engine::CheckedSources,
    materialize::{self, RestoreSource},
};
use rusqlite::Transaction;

impl Repository {
    /// Write a retained source into a fresh directory without registering it.
    /// See [`materialize::restore`] for destination rules and failure behavior.
    pub fn restore_source(&self, root: Id, destination: &Path) -> Result<()> {
        with_retained_source(self, root, |source| {
            materialize::restore_checked_to(source, root, destination, limits())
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
    with_retained_source(repo, root, |source| {
        materialize::restore_checked_at(source, root, parent, name, limits())
    })
}

fn with_retained_source(
    repo: &Repository,
    root: Id,
    restore: impl FnOnce(&RetainedSource<'_, '_>) -> materialize::Result<()>,
) -> Result<()> {
    repo.ensure_idle()?;
    let tx = repo.connection.unchecked_transaction()?;
    let checked = {
        let mut row = tx.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        source_inventory::verify_sources([root], limits(), |id| read_graph_record(&mut row, id))?
    };
    // The transaction ties every payload read to the verified inventory. It
    // ends before a caller can register or publish a new working directory.
    restore(&RetainedSource { checked, tx: &tx }).map_err(Error::Materialize)?;
    tx.commit()?;
    Ok(())
}

struct RetainedSource<'a, 'conn> {
    checked: CheckedSources<Object, 1>,
    tx: &'a Transaction<'conn>,
}

impl RestoreSource for RetainedSource<'_, '_> {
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
            query_payload(&mut row, id, |payload| {
                if payload.len() != len {
                    return Err(invalid("unexpected length in verified source snapshot"));
                }
                Ok(use_blob(payload))
            })?
            .ok_or(Error::MissingObject(id))
        };
        load().map_err(|error| materialize::Error::SourceRead(Box::new(error)))?
    }
}
