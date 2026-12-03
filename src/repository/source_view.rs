//! Exact source inspection without requiring a materialized worktree.
use super::*;
use crate::{Conflict, engine::ObservationTree};

#[derive(Clone, Copy, Debug)]
pub enum SourceAt {
    Saved,
    Root(Id),
    Revision(Id),
}

/// One entry of a fully verified source. Only its requested payload is returned.
pub enum InspectedSource {
    Bytes(Vec<u8>),
    Directory(Vec<(Vec<u8>, Entry)>),
    Conflict(Id, Conflict),
}

/// Resolve an exact conflict using a listed term or an explicit byte input.
pub enum SourceResolution<'a> {
    Take(usize),
    File { input: &'a Path, executable: bool },
}

impl Repository {
    /// Resolve one conflict in the saved source without writing the worktree
    /// or changing the authored revision. Both the input (including discarded
    /// terms) and the result are checked as complete sources.
    pub fn resolve_source(
        &mut self,
        path: &[Vec<u8>],
        expected: Id,
        resolution: SourceResolution<'_>,
        generation: u64,
        key: &str,
    ) -> Result<SelectionReceipt> {
        let before = self.preparation_base(generation, key)?.root;
        let bounds = source_limits();
        let mut view = {
            let mut row = self
                .connection
                .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
            source_inventory::verify_sources([before], bounds, |id| {
                read_graph_record(&mut row, id)
            })?
            .into_observation(bounds, MAX_BLOB_BYTES)
        };
        let (root, body) = match resolution {
            SourceResolution::Take(take) => {
                (view.resolve_positive(before, path, expected, take)?, None)
            }
            SourceResolution::File { input, executable } => {
                if path.is_empty() || expected.kind != crate::CONFLICT_KIND {
                    return Err(invalid(
                        "file resolution requires a non-root path and its exact conflict ID",
                    ));
                }
                let witness = Entry::Conflict(expected);
                if view.read(before, path)? != witness {
                    return Err(invalid("stale witness: the path is not this conflict"));
                }
                let mut bytes = Vec::new();
                crate::capture::open_input(input)?
                    .take((MAX_BLOB_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > MAX_BLOB_BYTES {
                    return Err(invalid("input exceeds experimental object limit"));
                }
                let blob = view.record_blob(&bytes)?;
                let root = view.put(before, path, witness, Entry::File { blob, executable })?;
                (root, Some((blob, bytes)))
            }
        };
        let mutation = Mutation::Source {
            root,
            empty_only: false,
        };
        if let Some(prior) = self.selection_receipt(key)? {
            return self.reconcile(prior, generation, mutation);
        }
        let owning = view.verify_candidate(root)?;
        let mut staged = StagedObjects::default();
        if let Some((id, bytes)) = body {
            staged.stage(&self.connection, id, &bytes)?;
        }
        for (id, object) in view
            .observed_metadata()
            .filter(|(id, _)| owning.contains(id))
        {
            staged.stage_object(&self.connection, id, object)?;
        }
        self.publish_with(generation, key, mutation, move |tx| staged.install(tx))
    }

    pub fn source_at(&self, at: SourceAt) -> Result<Id> {
        self.ensure_idle()?;
        root_at(&self.connection, self.worktree, at)
    }

    /// Verify the complete source, then inspect one path in the same read
    /// snapshot. Unrelated blob bodies are not kept in memory.
    pub fn inspect_source(
        &self,
        at: SourceAt,
        path: &[Vec<u8>],
        variant: Option<Id>,
    ) -> Result<InspectedSource> {
        self.ensure_idle()?;
        let tx = self.connection.unchecked_transaction()?;
        let root = root_at(&tx, self.worktree, at)?;
        let inspected = {
            let mut row = tx.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
            let checked = source_inventory::verify_sources([root], source_limits(), |id| {
                read_graph_record(&mut row, id)
            })?;
            let view = checked.into_observation(source_limits(), MAX_BLOB_BYTES);
            let entry = view.read(root, path)?;
            if variant.is_some() && !matches!(entry, Entry::Conflict(_)) {
                return Err(invalid("--variant requires a conflict at this path"));
            }
            // The proof authenticated these blobs in the same read snapshot.
            let bytes = |row: &mut rusqlite::Statement<'_>, id| {
                query_payload(row, id, |raw| Ok(InspectedSource::Bytes(raw.to_vec())))?
                    .ok_or(Error::MissingObject(id))
            };
            match entry {
                Entry::File { blob, .. } | Entry::Symlink(blob) => bytes(&mut row, blob)?,
                Entry::Directory(directory) => InspectedSource::Directory(view.list(directory)?),
                Entry::Conflict(id) => {
                    let conflict =
                        query_payload(&mut row, id, |raw| match Object::decode(id, raw)? {
                            Object::Conflict(conflict) => Ok(conflict),
                            _ => Err(invalid("corrupt conflict type")),
                        })?
                        .ok_or(Error::MissingObject(id))?;
                    if let Some(blob) = variant {
                        if !conflict.positive.iter().chain(&conflict.negative).any(|(entry, _)| {
                            matches!(*entry, Entry::File { blob: id, .. } | Entry::Symlink(id) if id == blob)
                        }) {
                            return Err(invalid("this conflict has no file or symlink term with that blob ID"));
                        }
                        bytes(&mut row, blob)?
                    } else {
                        InspectedSource::Conflict(id, conflict)
                    }
                }
                Entry::Absent => return Err(invalid("path is absent in exact source")),
            }
        };
        tx.commit()?;
        Ok(inspected)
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
