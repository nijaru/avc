//! Line attribution along one authored path and its first-parent history.
use super::*;
use std::{ops::Range, sync::Arc};

#[derive(Debug, PartialEq, Eq)]
pub enum LineOrigin {
    Native { revision: Id, author: String },
    GitBoundary { revision: Id },
}

#[derive(Debug, PartialEq, Eq)]
pub struct BlameLine {
    /// Exact range, including the original line ending, in `BlameFile::text`.
    pub range: Range<usize>,
    pub origin: Arc<LineOrigin>,
    pub original_line: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BlameFile {
    pub text: String,
    pub lines: Vec<BlameLine>,
}

impl Repository {
    /// Attribute exact text lines at one path, following only first parents.
    /// A Git import with no native parent is a boundary, not evidence about
    /// who authored those lines. Does not consult live files or saved source.
    pub fn blame(&self, start: Option<Id>, path: &[Vec<u8>]) -> Result<BlameFile> {
        self.ensure_idle()?;
        crate::validate_path(path)?;
        if path.is_empty() {
            return Err(invalid("blame requires an exact nonempty path"));
        }
        let mut id = match start {
            Some(id) => id,
            None => self
                .status()?
                .revision
                .ok_or_else(|| invalid("no authored revision"))?,
        };
        let mut path = LogPath::new(&self.connection, path)?;
        let mut revision_bytes = 0;
        let mut record = self.read_log_record(id, &mut revision_bytes)?;
        let mut blob = file_blob(path.binding(record.root)?)?
            .ok_or_else(|| invalid("blame requires an authored regular file"))?;
        let initial = self.read_object(blob)?;
        let mut text = crate::text::LineHistory::default();
        let ranges = text.ranges(&initial).map_err(invalid)?;
        // Each open line carries its position in the current ancestor and the
        // immutable index of the output line. Matching preserves their order.
        let mut open: Vec<_> = (0..ranges.len()).map(|i| (i, i)).collect();
        let mut origins = vec![None; ranges.len()];
        let mut historical: Option<Vec<u8>> = None;
        let mut seen = BTreeSet::new();
        while !open.is_empty() {
            if seen.len() == MAX_OBJECTS {
                return Err(Error::Limit("blame ancestry records"));
            }
            if !seen.insert(id) {
                return Err(invalid("revision ancestry cycle"));
            }
            let parent = record
                .parents
                .first()
                .copied()
                .map(|parent| {
                    let record = self.read_log_record(parent, &mut revision_bytes)?;
                    let blob = file_blob(path.binding(record.root)?)?;
                    Ok::<_, Error>(blob.map(|blob| (parent, record, blob)))
                })
                .transpose()?
                .flatten();
            let mut origin = None;
            let mut attribute = |line: usize, index: usize| {
                let origin = origin.get_or_insert_with(|| {
                    Arc::new(
                        if record.parents.is_empty() && record.git_origin.is_some() {
                            LineOrigin::GitBoundary { revision: id }
                        } else {
                            LineOrigin::Native {
                                revision: id,
                                author: record.author.clone(),
                            }
                        },
                    )
                });
                origins[index] = Some((Arc::clone(origin), line + 1));
            };
            let Some((parent, next_record, next_blob)) = parent else {
                for (line, index) in open.drain(..) {
                    attribute(line, index);
                }
                break;
            };
            if blob != next_blob {
                let before = self.read_object(next_blob)?;
                let after = historical.as_deref().unwrap_or(&initial);
                let mut matches = text
                    .matches(&before, after)
                    .map_err(invalid)?
                    .into_iter()
                    .peekable();
                open.retain_mut(|(line, index)| {
                    while matches.peek().is_some_and(|&(_, child)| child < *line) {
                        matches.next();
                    }
                    if let Some((old, child)) = matches.peek().copied()
                        && child == *line
                    {
                        *line = old;
                        true
                    } else {
                        attribute(*line, *index);
                        false
                    }
                });
                historical = Some(before);
            }
            (id, record, blob) = (parent, next_record, next_blob);
        }
        let lines = ranges
            .into_iter()
            .zip(origins)
            .map(|(range, origin)| {
                let (origin, original_line) =
                    origin.expect("completed blame attributes every line");
                BlameLine {
                    range,
                    origin,
                    original_line,
                }
            })
            .collect();
        let text = String::from_utf8(initial).expect("line ranges require UTF-8");
        Ok(BlameFile { text, lines })
    }
}

fn file_blob(entry: Entry) -> Result<Option<Id>> {
    match entry {
        Entry::File { blob, .. } => Ok(Some(blob)),
        Entry::Conflict(id) => Err(crate::Error::Conflict(id).into()),
        _ => Ok(None),
    }
}
