//! Checkout-free edits over authenticated source metadata.
use super::*;
use crate::engine::{ObservationTree, ObservationView};

/// Binding type for explicitly supplied bytes.
pub enum SourceInputKind {
    File { executable: bool },
    Symlink,
}

/// A checkout-free edit of a checked source.
pub enum SourceEdit<'a> {
    Put {
        path: &'a [Vec<u8>],
        input: &'a Path,
        kind: SourceInputKind,
    },
    Mkdir(&'a [Vec<u8>]),
    Remove(&'a [Vec<u8>]),
    Relocate {
        source: &'a [Vec<u8>],
        destination: &'a [Vec<u8>],
        copy: bool,
        overwrite: bool,
    },
    Resolve {
        path: &'a [Vec<u8>],
        expected: Id,
        resolution: SourceResolution<'a>,
    },
}

/// Resolve an exact conflict using a listed term or an explicit byte input.
pub enum SourceResolution<'a> {
    Take(usize),
    File { input: &'a Path, executable: bool },
}

impl Repository {
    /// Resolve one exact conflict in the saved source, leaving the worktree
    /// and authored revision unchanged.
    pub fn resolve_source(
        &mut self,
        path: &[Vec<u8>],
        expected: Id,
        resolution: SourceResolution<'_>,
        generation: u64,
        key: &str,
    ) -> Result<SelectionReceipt> {
        self.edit_source(
            None,
            SourceEdit::Resolve {
                path,
                expected,
                resolution,
            },
            generation,
            key,
        )
    }

    /// Edit the saved source or an explicit retained source and save the
    /// result at the pinned selection generation. Check the complete input,
    /// including discarded bindings, without retaining its blob bodies.
    pub fn edit_source(
        &mut self,
        base: Option<Id>,
        edit: SourceEdit<'_>,
        generation: u64,
        key: &str,
    ) -> Result<SelectionReceipt> {
        let previous = self.preparation_base(generation, key)?;
        let before = base.unwrap_or(previous.root);
        require_source_root(before)?;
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
        let mut body = None;
        let root = match edit {
            SourceEdit::Put { path, input, kind } => {
                let expected = view.read(before, path)?;
                let (blob, bytes) = read_input(&mut view, input)?;
                body = Some((blob, bytes));
                let value = match kind {
                    SourceInputKind::File { executable } => Entry::File { blob, executable },
                    SourceInputKind::Symlink => Entry::Symlink(blob),
                };
                view.put(before, path, expected, value)?
            }
            SourceEdit::Mkdir(path) => {
                if view.read(before, path)? != Entry::Absent {
                    return Err(invalid("mkdir requires an absent entry"));
                }
                let empty = view.empty()?;
                view.put(before, path, Entry::Absent, Entry::Directory(empty))?
            }
            SourceEdit::Remove(path) => {
                let expected = view.read(before, path)?;
                if expected == Entry::Absent {
                    return Err(invalid("path is already absent"));
                }
                view.put(before, path, expected, Entry::Absent)?
            }
            SourceEdit::Relocate {
                source,
                destination,
                copy,
                overwrite,
            } => view.relocate(before, source, destination, copy, overwrite)?,
            SourceEdit::Resolve {
                path,
                expected,
                resolution: SourceResolution::Take(take),
            } => view.resolve_positive(before, path, expected, take)?,
            SourceEdit::Resolve {
                path,
                expected,
                resolution: SourceResolution::File { input, executable },
            } => {
                if path.is_empty() || expected.kind != crate::CONFLICT_KIND {
                    return Err(invalid(
                        "file resolution requires a non-root path and its exact conflict ID",
                    ));
                }
                let witness = Entry::Conflict(expected);
                if view.read(before, path)? != witness {
                    return Err(invalid("stale witness: the path is not this conflict"));
                }
                let (blob, bytes) = read_input(&mut view, input)?;
                body = Some((blob, bytes));
                view.put(before, path, witness, Entry::File { blob, executable })?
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
            // Compare exact bytes even if this ID is already retained.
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
}

fn read_input(view: &mut ObservationView, input: &Path) -> Result<(Id, Vec<u8>)> {
    // Explicit byte supplier, not a workspace observation. Bound the read
    // even if the file's size changes after opening.
    let mut bytes = Vec::new();
    crate::capture::open_input(input)?
        .take((MAX_BLOB_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BLOB_BYTES {
        return Err(invalid("input exceeds experimental object limit"));
    }
    Ok((view.record_blob(&bytes)?, bytes))
}
