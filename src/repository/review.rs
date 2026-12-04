//! Source review authenticates both roots before rendering file changes.
use super::capture::LiveBasis;
use super::observed_payloads::ObservedPayloads;
use super::*;
use crate::engine::{CheckedSources, Difference, GraphRecord, ObservationView};
use std::borrow::Cow;

pub enum ReviewSource<'a> {
    Roots(Id, Id),
    Saved,
    /// Review the exact revision, or pin the current authored head if omitted.
    Commit(Option<Id>),
    Capture(&'a str),
    Shelf(&'a str),
}

/// Exact comparison of two checked sources. Text consumers load matching
/// immutable payloads on demand; no live file is opened for review.
pub struct RetainedReview {
    repo: Repository,
    roots: [Id; 2],
    commit_range: Option<(Option<Id>, Id)>,
    view: ObservationView,
}

impl RetainedReview {
    pub fn open(project: &Path, source: ReviewSource<'_>) -> Result<Self> {
        let repo = match source {
            ReviewSource::Saved | ReviewSource::Commit(_) | ReviewSource::Shelf(_) => {
                Repository::open_for_inspection(project)?
            }
            // Keep the capture receipt's durability fence and the explicit
            // root command's existing open semantics.
            ReviewSource::Capture(_) | ReviewSource::Roots(_, _) => Repository::open(project)?,
        };
        let mut commit_range = None;
        let roots = match source {
            ReviewSource::Roots(left, right) => [left, right],
            ReviewSource::Saved => repo.saved_review_roots()?,
            ReviewSource::Commit(revision) => {
                let tx = repo.connection.unchecked_transaction()?;
                let id = match revision {
                    Some(id) => id,
                    None => selection(&tx, repo.worktree)?
                        .revision
                        .ok_or(Error::NoCommitsYet)?,
                };
                let revision = history::read_revision(&tx, id)?;
                let first_parent = revision.parents.first().copied();
                if first_parent.is_none() && revision.git_origin.is_some() {
                    return Err(Error::GitReviewBoundary(id));
                }
                let before = history::authored_root(&tx, first_parent)?;
                tx.commit()?;
                commit_range = Some((first_parent, id));
                [before, revision.root]
            }
            ReviewSource::Capture(key) => {
                let captured = repo.captured_source(key)?;
                [
                    history::authored_root(&repo.connection, captured.revision)?,
                    captured.root,
                ]
            }
            ReviewSource::Shelf(key) => repo.shelf_review_roots(key)?,
        };
        let view = {
            let mut statement = repo
                .connection
                .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
            let mut records: BTreeMap<Id, GraphRecord<Object>> = BTreeMap::new();
            for (i, &root) in roots.iter().enumerate() {
                if roots[..i].contains(&root) {
                    continue;
                }
                // Each walk charges all reachable bytes and objects, even
                // if some rows were already authenticated for the other root.
                let mut metadata = MAX_SOURCE_METADATA_BYTES;
                walk_closure([root], MAX_SOURCE_BYTES, |id| {
                    use std::collections::btree_map::Entry as Slot;
                    let row = match records.entry(id) {
                        Slot::Occupied(slot) => slot.into_mut(),
                        Slot::Vacant(slot) => slot.insert(read_graph_record(&mut statement, id)?),
                    };
                    if id.kind != crate::BLOB_KIND {
                        metadata = metadata
                            .checked_sub(row.encoded_len())
                            .ok_or(Error::Limit("closure metadata bytes"))?;
                    }
                    Ok((
                        row.encoded_len(),
                        row.object().map_or_else(Vec::new, owning_refs),
                    ))
                })?;
            }
            CheckedSources::verify_independently(roots, records, source_limits(), MAX_BLOB_BYTES)?
                .into_observation(source_limits(), MAX_BLOB_BYTES)
        };
        Ok(Self {
            repo,
            roots,
            commit_range,
            view,
        })
    }

    /// The exact first parent and commit pinned for `ReviewSource::Commit`.
    /// A native initial commit has no parent; other review modes return `None`.
    pub fn commit_range(&self) -> Option<(Option<Id>, Id)> {
        self.commit_range
    }

    pub fn changes(&self, path: &[Vec<u8>]) -> Result<Vec<Difference>> {
        let [left, right] = self.roots;
        Ok(self.view.diff_at(left, right, path)?)
    }

    pub fn list_directory_with_limit(
        &self,
        id: Id,
        limit: usize,
    ) -> crate::Result<Vec<(Vec<u8>, Entry)>> {
        self.view.list_directory_with_limit(id, limit)
    }

    pub fn file_len(&self, id: Id) -> Result<usize> {
        Ok(self.view.retained_blob_len(id)?)
    }

    pub fn file_bytes(&self, id: Id) -> Result<Vec<u8>> {
        // Do not turn this API into a reader of unrelated retained payloads.
        read_review_blob(&self.repo, id, self.file_len(id)?)
    }
}

/// Read-only comparison of live paths with their pinned basis. Retains new
/// bytes from the original guarded observation, never rereads live files.
pub struct ScopedLiveReview {
    repo: Repository,
    basis: LiveBasis,
    view: ObservationView,
    bodies: ObservedPayloads,
}

impl ScopedLiveReview {
    pub fn open(project: &Path, path: &[Vec<u8>]) -> Result<(Self, Vec<Difference>)> {
        let scope = CaptureScope::recursive_removing_missing(project, vec![path.to_vec()])?;
        Self::observe(project, &scope, path)
    }

    /// Review all tracked paths, leaving new names outside the comparison.
    pub fn tracked(project: &Path) -> Result<(Self, Vec<Difference>)> {
        Self::observe(project, &CaptureScope::tracked(project)?, &[])
    }

    fn observe(
        project: &Path,
        scope: &CaptureScope,
        path: &[Vec<u8>],
    ) -> Result<(Self, Vec<Difference>)> {
        let repo = Repository::open_for_inspection(project)?;
        let (_, basis) = repo.live_basis()?;
        let mut bodies = ObservedPayloads::default();
        let capture::ScopedObservation {
            observed,
            view,
            owning,
        } = repo.observe_changed_payloads(basis.root(), scope, |directory, id, bytes| {
            bodies.record(directory, id, bytes)
        })?;
        bodies.retain_owning(&owning);
        let changes = view.diff_at(basis.root(), observed.root, path)?;
        Ok((
            Self {
                repo,
                basis,
                view,
                bodies,
            },
            changes,
        ))
    }

    /// During preparation, compare with the pre-operation source, not the draft.
    pub fn compares_preparation_base(&self) -> bool {
        matches!(self.basis, LiveBasis::BeforePreparation(_))
    }

    pub fn list_directory_with_limit(
        &self,
        id: Id,
        limit: usize,
    ) -> crate::Result<Vec<(Vec<u8>, Entry)>> {
        self.view.list_directory_with_limit(id, limit)
    }

    pub fn file_len(&self, id: Id) -> Result<usize> {
        match self.bodies.len(id) {
            Some(len) => Ok(len),
            None => Ok(self.view.retained_blob_len(id)?),
        }
    }

    pub fn file_bytes(&self, id: Id) -> Result<Cow<'_, [u8]>> {
        match self.bodies.get(id)? {
            Some(bytes) => Ok(bytes),
            None => Ok(Cow::Owned(read_review_blob(
                &self.repo,
                id,
                self.view.retained_blob_len(id)?,
            )?)),
        }
    }
}

fn read_review_blob(repo: &Repository, id: Id, len: usize) -> Result<Vec<u8>> {
    let mut statement = repo
        .connection
        .prepare_cached("SELECT length, payload FROM objects WHERE id = ?1")?;
    query_payload(&mut statement, id, |raw| {
        if raw.len() != len {
            return Err(invalid("review payload length changed"));
        }
        Object::verify_blob(id, raw)?;
        Ok(raw.to_vec())
    })?
    .ok_or(Error::MissingObject(id))
}
