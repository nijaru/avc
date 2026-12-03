//! Source review authenticates both roots before rendering file changes.
use super::*;
use crate::engine::{CheckedSources, Difference, GraphRecord, ObservationView};
use std::{borrow::Cow, cell::RefCell, io::Seek};

pub enum ReviewSource<'a> {
    Roots(Id, Id),
    Saved,
    Capture(&'a str),
    Shelf(&'a str),
}

/// Exact comparison of two checked sources. Text consumers load matching
/// immutable payloads on demand; no live file is opened for review.
pub struct RetainedReview {
    repo: Repository,
    roots: [Id; 2],
    view: ObservationView,
}

impl RetainedReview {
    pub fn open(project: &Path, source: ReviewSource<'_>) -> Result<Self> {
        let repo = match source {
            ReviewSource::Saved | ReviewSource::Shelf(_) => {
                Repository::open_for_inspection(project)?
            }
            // Keep the capture receipt's durability fence and the explicit
            // root command's existing open semantics.
            ReviewSource::Capture(_) | ReviewSource::Roots(_, _) => Repository::open(project)?,
        };
        let roots = match source {
            ReviewSource::Roots(left, right) => [left, right],
            ReviewSource::Saved => repo.saved_review_roots()?,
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
                walk_closure([root], MAX_CLOSURE_BYTES, |id| {
                    use std::collections::btree_map::Entry as Slot;
                    let row = match records.entry(id) {
                        Slot::Occupied(slot) => slot.into_mut(),
                        Slot::Vacant(slot) => slot.insert(read_graph_record(&mut statement, id)?),
                    };
                    Ok((
                        row.encoded_len(),
                        row.object().map_or_else(Vec::new, owning_refs),
                    ))
                })?;
            }
            CheckedSources::verify_independently(roots, records, limits(), MAX_OBJECT_BYTES)?
                .into_observation(limits(), MAX_OBJECT_BYTES)
        };
        Ok(Self { repo, roots, view })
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
    view: ObservationView,
    bodies: ReviewBodies,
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
        let mut bodies = ReviewBodies::default();
        let capture::ScopedObservation {
            observed,
            view,
            owning,
        } = repo.observe_changed_payloads(basis, scope, |directory, id, bytes| {
            bodies.record(directory, id, bytes)
        })?;
        bodies.index.retain(|id, _| owning.contains(id));
        let changes = view.diff_at(basis, observed.root, path)?;
        Ok((Self { repo, view, bodies }, changes))
    }

    pub fn list_directory_with_limit(
        &self,
        id: Id,
        limit: usize,
    ) -> crate::Result<Vec<(Vec<u8>, Entry)>> {
        self.view.list_directory_with_limit(id, limit)
    }

    pub fn file_len(&self, id: Id) -> Result<usize> {
        match self.bodies.index.get(&id) {
            Some(body) => Ok(body.len()),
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

const INLINE_REVIEW_BYTES: usize = 4 * 1024 * 1024;

/// Keep small edits in memory. Spill further bodies to one private file, not
/// to the object store. The scanner already bounds the total observed bytes,
/// including duplicates and bodies that the final candidate doesn't reach.
#[derive(Default)]
struct ReviewBodies {
    index: BTreeMap<Id, ReviewBody>,
    inline_bytes: usize,
    spill: Option<RefCell<File>>,
}

enum ReviewBody {
    Inline(Vec<u8>),
    Spilled { offset: u64, len: usize },
}

impl ReviewBody {
    fn len(&self) -> usize {
        match self {
            Self::Inline(bytes) => bytes.len(),
            Self::Spilled { len, .. } => *len,
        }
    }
}

impl ReviewBodies {
    /// `id` was computed from `bytes` by the guarded observer. Duplicate
    /// bodies must compare exactly even if neither will be rendered as text.
    fn record(&mut self, directory: &Path, id: Id, bytes: Vec<u8>) -> Result<()> {
        if let Some(prior) = self.get(id)? {
            return if prior == bytes {
                Ok(())
            } else {
                Err(invalid("object collision"))
            };
        }
        let body = if bytes.capacity() <= INLINE_REVIEW_BYTES - self.inline_bytes {
            self.inline_bytes += bytes.capacity();
            ReviewBody::Inline(bytes)
        } else {
            let file = match &mut self.spill {
                Some(file) => file,
                slot @ None => {
                    let scratch = std::env::temp_dir().canonicalize()?;
                    if scratch.starts_with(directory) {
                        return Err(invalid("live review needs TMPDIR outside the workspace"));
                    }
                    slot.insert(RefCell::new(tempfile::tempfile_in(scratch)?))
                }
            };
            let file = file.get_mut();
            let offset = file.seek(std::io::SeekFrom::End(0))?;
            file.write_all(&bytes)?;
            ReviewBody::Spilled {
                offset,
                len: bytes.len(),
            }
        };
        self.index.insert(id, body);
        Ok(())
    }

    fn get(&self, id: Id) -> Result<Option<Cow<'_, [u8]>>> {
        Ok(match self.index.get(&id) {
            None => None,
            Some(ReviewBody::Inline(bytes)) => Some(Cow::Borrowed(bytes)),
            Some(&ReviewBody::Spilled { offset, len }) => {
                let file = self
                    .spill
                    .as_ref()
                    .expect("spilled review bodies have scratch");
                let bytes = staged_objects::read_at(&mut file.borrow_mut(), offset, len)?;
                Object::verify_blob(id, &bytes)?;
                Some(Cow::Owned(bytes))
            }
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spilled_review_checks_duplicate_and_read_bytes() {
        let project = tempfile::tempdir().unwrap();
        let tiny = b"inline\n".to_vec();
        let large = vec![42; INLINE_REVIEW_BYTES];
        let tiny_id = Id::hash(crate::BLOB_KIND, &tiny).unwrap();
        let large_id = Id::hash(crate::BLOB_KIND, &large).unwrap();
        let mut bodies = ReviewBodies::default();
        bodies.record(project.path(), tiny_id, tiny).unwrap();
        assert!(bodies.spill.is_none());
        bodies
            .record(project.path(), large_id, large.clone())
            .unwrap();
        bodies
            .record(project.path(), large_id, large.clone())
            .unwrap();
        assert!(matches!(
            bodies.get(tiny_id).unwrap(),
            Some(Cow::Borrowed(_))
        ));
        assert_eq!(bodies.get(large_id).unwrap().unwrap(), large);
        let mut different = large;
        different[0] = 7;
        assert!(matches!(
            bodies.record(project.path(), large_id, different),
            Err(Error::Invalid(message)) if message.contains("object collision")
        ));
        let scratch = bodies.spill.as_mut().unwrap().get_mut();
        assert_eq!(
            scratch.metadata().unwrap().len(),
            INLINE_REVIEW_BYTES as u64
        );
        scratch.rewind().unwrap();
        scratch.write_all(&[0]).unwrap();
        assert!(
            bodies
                .get(large_id)
                .unwrap_err()
                .to_string()
                .contains("hash mismatch")
        );
    }
}
