//! Private bodies from a guarded workspace observation. Not repository authority.
use super::*;
use std::{borrow::Cow, cell::RefCell, io::Seek};

const INLINE_BYTES: usize = 4 * 1024 * 1024;

/// Keep small edits in memory. Spill further bodies to one private file, not
/// to the object store. The scanner already bounds the total observed bytes,
/// including duplicates and bodies that the final candidate doesn't reach.
#[derive(Default)]
pub(super) struct ObservedPayloads {
    index: BTreeMap<Id, Payload>,
    inline_bytes: usize,
    spill: Option<RefCell<File>>,
}

enum Payload {
    Inline(Vec<u8>),
    Spilled { offset: u64, len: usize },
}

impl Payload {
    fn len(&self) -> usize {
        match self {
            Self::Inline(bytes) => bytes.len(),
            Self::Spilled { len, .. } => *len,
        }
    }
}

impl ObservedPayloads {
    pub(super) fn ids(&self) -> impl Iterator<Item = Id> + '_ {
        self.index.keys().copied()
    }

    pub(super) fn retain_owning(&mut self, owning: &BTreeSet<Id>) {
        self.index.retain(|id, _| owning.contains(id));
    }

    pub(super) fn len(&self, id: Id) -> Option<usize> {
        self.index.get(&id).map(Payload::len)
    }

    /// `id` was computed from `bytes` by the guarded observer. Duplicate
    /// bodies must compare exactly even if neither will be rendered as text.
    pub(super) fn record(&mut self, directory: &Path, id: Id, bytes: Vec<u8>) -> Result<()> {
        if let Some(prior) = self.get(id)? {
            return if prior == bytes {
                Ok(())
            } else {
                Err(invalid("object collision"))
            };
        }
        let body = if bytes.capacity() <= INLINE_BYTES - self.inline_bytes {
            self.inline_bytes += bytes.capacity();
            Payload::Inline(bytes)
        } else {
            let file = match &mut self.spill {
                Some(file) => file,
                slot @ None => slot.insert(RefCell::new(scratch_outside(directory)?)),
            };
            let file = file.get_mut();
            let offset = file.seek(std::io::SeekFrom::End(0))?;
            file.write_all(&bytes)?;
            Payload::Spilled {
                offset,
                len: bytes.len(),
            }
        };
        self.index.insert(id, body);
        Ok(())
    }

    pub(super) fn get(&self, id: Id) -> Result<Option<Cow<'_, [u8]>>> {
        Ok(match self.index.get(&id) {
            None => None,
            Some(Payload::Inline(bytes)) => Some(Cow::Borrowed(bytes)),
            Some(&Payload::Spilled { offset, len }) => {
                let file = self
                    .spill
                    .as_ref()
                    .expect("spilled observation bodies have scratch");
                let bytes = staged_objects::read_at(&mut file.borrow_mut(), offset, len)?;
                Object::verify_blob(id, &bytes)?;
                Some(Cow::Owned(bytes))
            }
        })
    }
}

/// Scratch must not appear among the names the observer is attesting.
pub(super) fn scratch_outside(directory: &Path) -> Result<File> {
    let scratch = std::env::temp_dir().canonicalize()?;
    if scratch.starts_with(directory) {
        return Err(invalid(
            "large observation needs TMPDIR outside the workspace",
        ));
    }
    Ok(tempfile::tempfile_in(scratch)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spilled_review_checks_duplicate_and_read_bytes() {
        let project = tempfile::tempdir().unwrap();
        let tiny = b"inline\n".to_vec();
        let large = vec![42; INLINE_BYTES];
        let tiny_id = Id::hash(crate::BLOB_KIND, &tiny).unwrap();
        let large_id = Id::hash(crate::BLOB_KIND, &large).unwrap();
        let mut bodies = ObservedPayloads::default();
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
        assert_eq!(scratch.metadata().unwrap().len(), INLINE_BYTES as u64);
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
