//! Exact source inspection without requiring a materialized worktree.
use super::*;

#[derive(Clone, Copy, Debug)]
pub enum SourceAt {
    Saved,
    Root(Id),
    Revision(Id),
}

impl Repository {
    pub fn source_at(&self, at: SourceAt) -> Result<Id> {
        self.ensure_idle()?;
        root_at(&self.connection, self.worktree, at)
    }

    /// Verify only the exact map route and final file/symlink blob. This does
    /// not verify the enclosing source, siblings, or revision ancestry.
    pub fn inspect_source_leaf(project: &Path, at: SourceAt, path: &[Vec<u8>]) -> Result<Vec<u8>> {
        if path.is_empty() {
            return Err(invalid("path-only inspection needs a file or symlink path"));
        }
        let repo = Self::open_for_inspection(project)?;
        let tx = repo.connection.unchecked_transaction()?;
        let root = root_at(&tx, repo.worktree, at)?;
        let bytes = {
            let mut row = tx.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
            let entry = crate::engine::read_path_scoped(root, path, |id| {
                query_payload(&mut row, id, |raw| {
                    Ok(crate::engine::decode_path_node(id, raw)?)
                })?
                .ok_or(Error::MissingObject(id))
            })?;
            let blob = match entry {
                Entry::File { blob, .. } | Entry::Symlink(blob) => blob,
                Entry::Absent => return Err(invalid("path is absent in exact source")),
                _ => return Err(invalid("path-only inspection requires a file or symlink")),
            };
            query_payload(&mut row, blob, |raw| match Object::decode(blob, raw)? {
                Object::Blob(bytes) => Ok(bytes),
                _ => Err(invalid("path-only inspection expected a blob")),
            })?
            .ok_or(Error::MissingObject(blob))?
        };
        tx.commit()?;
        Ok(bytes)
    }
}

fn root_at(connection: &Connection, worktree: i64, at: SourceAt) -> Result<Id> {
    let root = match at {
        SourceAt::Saved => selection(connection, worktree)?.root,
        SourceAt::Root(root) => root,
        SourceAt::Revision(id) => history::read_revision(connection, id)?.root,
    };
    require_source_root(root)?;
    Ok(root)
}
