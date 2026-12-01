//! Author only numbered text hunks from an immutable capture.
use super::*;
use crate::engine::Edit;

const MAX_PICKS: usize = 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HunkSelection {
    capture: String,
    path: Vec<Vec<u8>>,
    numbers: Vec<u32>,
}

impl HunkSelection {
    pub fn new(capture: String, path: Vec<Vec<u8>>, mut numbers: Vec<u32>) -> Result<Self> {
        numbers.sort_unstable();
        Self::from_sorted(capture, path, numbers)
    }

    fn from_sorted(capture: String, path: Vec<Vec<u8>>, numbers: Vec<u32>) -> Result<Self> {
        check_request_key(&capture)?;
        crate::codec::validate_path(&path)?;
        if path.is_empty() {
            return Err(invalid("hunk selection requires a file path"));
        }
        if numbers.len() > MAX_PICKS {
            return Err(Error::Limit("hunk picks (1024)"));
        }
        if numbers.first().is_none_or(|n| *n == 0) || numbers.windows(2).any(|n| n[0] >= n[1]) {
            return Err(invalid("specify distinct positive hunk numbers"));
        }
        Ok(Self {
            capture,
            path,
            numbers,
        })
    }

    pub fn capture(&self) -> &str {
        &self.capture
    }

    pub fn path(&self) -> &[Vec<u8>] {
        &self.path
    }

    pub fn numbers(&self) -> &[u32] {
        &self.numbers
    }
}

impl Repository {
    /// Review the numbered text hunks for one existing regular file without
    /// looking at the working directory. An older capture can be reviewed but
    /// can only be authored if its original selection is still current.
    pub fn review_captured_hunks(&self, capture: &str, path: &[Vec<u8>]) -> Result<String> {
        crate::codec::validate_path(path)?;
        let captured = self.captured_source(capture)?;
        let (engine, base) = self.load_hunk_inputs(captured)?;
        let (_, left, right) = hunk_inputs(&engine, base, captured.root, path)?;
        let review = crate::text::Review::default()
            .compare_hunks(left, right)
            .map_err(invalid)?;
        if review.is_empty() {
            return Err(invalid("capture contains no text hunks for that path"));
        }
        Ok(review)
    }

    fn load_hunk_inputs(&self, captured: Selection) -> Result<(Engine, Id)> {
        let parent = captured
            .revision
            .ok_or_else(|| invalid("hunk selection needs an existing authored file"))?;
        let base = self.revision(parent)?.root;
        Ok((self.load_roots([base, captured.root])?, base))
    }

    /// Author only the selected hunks in one regular file from a current
    /// capture. Do not read or modify live files. The original capture stays
    /// available for recovery, including changes outside the picked hunks.
    pub fn commit_hunks(
        &mut self,
        scope: &HunkSelection,
        author: &str,
        message: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(key)?;
        if let Some(prior) = self.selection_receipt(key)? {
            return self.reconcile_hunk_commit(prior, scope, author, message);
        }
        history::validate_authoring(author, message)?;
        let captured = self.captured_source(&scope.capture)?;
        let current = self.status()?;
        if captured != current {
            if let Some(prior) = self.selection_receipt(key)? {
                return self.reconcile_hunk_commit(prior, scope, author, message);
            }
            if current.generation != captured.generation {
                return Err(Error::Stale {
                    expected: captured.generation,
                    actual: current.generation,
                });
            }
            return Err(invalid(
                "current selection does not match the capture receipt",
            ));
        }
        let (mut engine, base) = self.load_hunk_inputs(captured)?;
        let (before, left, right) = hunk_inputs(&engine, base, captured.root, &scope.path)?;
        let bytes = crate::text::pick_hunks(left, right, &scope.numbers).map_err(invalid)?;
        let Entry::File { executable, .. } = before else {
            unreachable!("checked regular file")
        };
        let blob = engine.blob(bytes)?;
        let root = engine.edit(
            base,
            &[Edit {
                path: scope.path.clone(),
                expected: before,
                value: Entry::File { blob, executable },
            }],
        )?;
        if root == base {
            return Err(invalid("picked hunks do not change the authored source"));
        }
        let objects = collect_closure([root], |id| encode_bounded(engine.object(id)?))?;
        engine.verify(root, limits())?;
        if objects.keys().any(|id| id.kind == crate::CONFLICT_KIND) {
            return Err(invalid("unresolved conflicts in the proposed source"));
        }
        let prepared = self.prepare_objects(objects)?;
        self.publish(
            captured.generation,
            key,
            prepared,
            Mutation::CommitHunks {
                root,
                scope,
                author,
                message,
            },
        )
    }

    pub(super) fn reconcile_hunk_commit(
        &self,
        prior: SelectionReceipt,
        scope: &HunkSelection,
        author: &str,
        message: &str,
    ) -> Result<SelectionReceipt> {
        if !matches!(&prior.operation, Operation::CommitHunks { scope: committed } if committed == scope)
            || !history::authoring_matches(
                &self.connection,
                &prior,
                author,
                message,
                Authoring::Commit,
            )?
        {
            return Err(Error::RequestKeyReuse(prior.request_key));
        }
        Ok(prior)
    }
}

fn hunk_inputs<'a>(
    engine: &'a Engine,
    base: Id,
    capture: Id,
    path: &[Vec<u8>],
) -> Result<(Entry, &'a [u8], &'a [u8])> {
    let before = engine.read(base, path)?;
    let after = engine.read(capture, path)?;
    let (
        Entry::File {
            blob: left,
            executable: old_mode,
        },
        Entry::File {
            blob: right,
            executable: new_mode,
        },
    ) = (&before, &after)
    else {
        return Err(invalid(
            "hunk selection requires an existing regular file in both snapshots",
        ));
    };
    if old_mode != new_mode {
        return Err(invalid(
            "hunk selection does not include executable-bit changes",
        ));
    }
    let (Object::Blob(left), Object::Blob(right)) = (engine.object(*left)?, engine.object(*right)?)
    else {
        return Err(invalid("hunk selection requires regular file payloads"));
    };
    Ok((before, left, right))
}

pub(super) fn insert_scope(
    connection: &Connection,
    key: &str,
    scope: &HunkSelection,
) -> Result<()> {
    let path = scope.path.join(&b'/');
    let numbers: Vec<_> = scope.numbers.iter().flat_map(|n| n.to_le_bytes()).collect();
    connection.execute(
        "INSERT INTO hunk_commits (request_key, capture_key, path, numbers) VALUES (?1, ?2, ?3, ?4)",
        params![key, scope.capture, path, numbers],
    )?;
    Ok(())
}

pub(super) fn read_scope(connection: &Connection, key: &str) -> Result<HunkSelection> {
    let (capture, path, encoded): (String, Vec<u8>, Vec<u8>) = connection.query_row(
        "SELECT h.capture_key, h.path, h.numbers FROM hunk_commits h
         JOIN operations commit_op ON commit_op.request_key = h.request_key
         JOIN operations capture ON capture.request_key = h.capture_key
         WHERE h.request_key = ?1 AND commit_op.kind = 'commit-hunks' AND capture.kind = 'capture'
           AND capture.worktree = commit_op.worktree AND capture.after_generation = commit_op.before_generation
           AND capture.after_root = commit_op.before_root AND capture.after_revision = commit_op.before_revision",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?.ok_or_else(|| invalid("hunk commit receipt does not match its capture"))?;
    if encoded.len() > MAX_PICKS * 4 || !encoded.len().is_multiple_of(4) || path.len() > 4096 {
        return Err(invalid("invalid hunk commit scope"));
    }
    let path = path.split(|&ch| ch == b'/').map(<[u8]>::to_vec).collect();
    let numbers = encoded
        .as_chunks::<4>()
        .0
        .iter()
        .map(|n| u32::from_le_bytes(*n))
        .collect();
    HunkSelection::from_sorted(capture, path, numbers)
}
