//! Authored revision metadata. Publication and receipts remain owned by the
//! repository's single SQLite transaction; source edits never author implicitly.
use super::*;
use crate::Revision;
use std::time::{SystemTime, UNIX_EPOCH};

mod blame;
pub use blame::{BlameFile, BlameLine, LineOrigin};

#[cfg(test)]
#[path = "merge_tests.rs"]
mod merge_tests;

#[cfg(test)]
#[path = "selection_tests.rs"]
mod selection_tests;

/// One entry in the local operation list. Use `Repository::receipt` for details.
#[derive(Debug)]
pub struct SelectionOperation {
    pub request_key: String,
    pub kind: &'static str,
    pub before: Selection,
    pub after: Selection,
}

fn read_selection_operation(
    connection: &Connection,
    worktree: i64,
    key: &str,
) -> Result<SelectionOperation> {
    check_request_key(key)?;
    let prior = selection_receipt(connection, key, worktree)?
        .ok_or_else(|| invalid("missing selection operation"))?;
    Ok(SelectionOperation {
        request_key: prior.request_key,
        kind: prior.operation.as_str(),
        before: prior.before,
        after: prior.after,
    })
}

impl Repository {
    /// Author the currently selected source, parenting the last authored revision.
    /// An explicit commit may have unchanged or empty source. Random ChangeId and
    /// UTC timestamp are generated once, inside publication; retries recover them
    /// from the original immutable revision, even after later selection changes.
    pub fn commit(
        &mut self,
        author: &str,
        message: &str,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.author(
            author,
            message,
            expected_generation,
            request_key,
            Authoring::Commit,
        )
    }

    /// Author selected source with ordered parents [selected head, parent].
    /// Requires two distinct stored revisions, but does not infer a merge base
    /// or prove that the selected bytes contain either parent's changes. Dirty,
    /// unchanged and conflicted source are allowed; files and refs are untouched.
    pub fn commit_merge(
        &mut self,
        parent: Id,
        author: &str,
        message: &str,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.author(
            author,
            message,
            expected_generation,
            request_key,
            Authoring::Merge { parent },
        )
    }

    /// Replace the selected tip with a new immutable revision of the same change.
    /// Authors selected source, retaining the predecessor's ChangeId and parents;
    /// it never parents the predecessor or reads live filesystem files.
    pub fn amend(
        &mut self,
        author: &str,
        message: &str,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.author(
            author,
            message,
            expected_generation,
            request_key,
            Authoring::Amend,
        )
    }

    fn author(
        &mut self,
        author: &str,
        message: &str,
        expected_generation: u64,
        request_key: &str,
        kind: Authoring,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        let mutation = Mutation::Author {
            author,
            message,
            kind,
        };
        if let Some(prior) = self.selection_receipt(request_key)? {
            return self.reconcile(prior, expected_generation, mutation);
        }
        validate_authoring(author, message)?;
        let current = self.status()?;
        if current.generation != expected_generation {
            if let Some(prior) = self.selection_receipt(request_key)? {
                return self.reconcile(prior, expected_generation, mutation);
            }
            return Err(Error::Stale {
                expected: expected_generation,
                actual: current.generation,
            });
        }
        if matches!(kind, Authoring::Amend) {
            let head = current
                .revision
                .ok_or_else(|| invalid("amend requires an authored head"))?;
            if self.git_origin(head)?.is_some() {
                return Err(invalid(
                    "cannot amend a foreign import anchor; author a native child first",
                ));
            }
        }
        // Validate the source being authored, not every ancestor's source again.
        // Retained parents are immutable and were admitted when first authored.
        self.load_root(current.root)?;
        self.publish(expected_generation, request_key, Vec::new(), mutation)
    }

    /// Select an exact stored revision's source and head without touching files
    /// or named refs. Refuses selected-but-uncommitted source; an unborn selection
    /// must be the canonical empty Map. Exact retries precede all health checks.
    pub fn select_revision(
        &mut self,
        revision: Id,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        let mutation = Mutation::Select { revision };
        if let Some(prior) = self.selection_receipt(request_key)? {
            return self.reconcile(prior, expected_generation, mutation);
        }
        let current = self.status()?;
        if current.generation != expected_generation {
            if let Some(prior) = self.selection_receipt(request_key)? {
                return self.reconcile(prior, expected_generation, mutation);
            }
            return Err(Error::Stale {
                expected: expected_generation,
                actual: current.generation,
            });
        }
        require_clean_selection(&self.connection, current)?;
        let target = self.revision(revision)?;
        // Verify the destination's current source, not its accumulated history
        // or the departing source. Metadata retention is not a health certificate.
        self.load_root(target.root)?;
        self.publish(expected_generation, request_key, Vec::new(), mutation)
    }

    /// List recent local selection operations, newest first. This is a
    /// read-only view of committed metadata, not a durability acknowledgement.
    /// Independent reference updates and Git publication are not included.
    pub fn selection_operations(project: &Path, limit: usize) -> Result<Vec<SelectionOperation>> {
        Self::selection_operations_before(project, None, limit)
    }

    /// Page through this worktree's operations strictly below a generation.
    /// Each page is checked in one read snapshot, starting at the current
    /// selection or at the before-selection of the operation at the cursor.
    pub fn selection_operations_before(
        project: &Path,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<SelectionOperation>> {
        if !(1..=100).contains(&limit) {
            return Err(Error::Limit("selection operation list (1..=100 records)"));
        }
        let repo = Self::open_for_inspection(project)?;
        let tx = repo.connection.unchecked_transaction()?;
        let selected = selection(&tx, repo.worktree)?;
        let mut tip = match before {
            Some(0 | 1) => return Ok(Vec::new()),
            Some(cursor) if cursor <= selected.generation => {
                let key: String = tx
                    .query_row(
                        "SELECT request_key FROM operations WHERE worktree = ?1 AND after_generation = ?2",
                        params![repo.worktree, cursor as i64],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| invalid("missing selection operation at cursor"))?;
                read_selection_operation(&tx, repo.worktree, &key)?.before
            }
            _ => selected,
        };
        let mut statement = tx.prepare(
            "SELECT request_key FROM operations WHERE worktree = ?1 AND after_generation <= ?2
             ORDER BY after_generation DESC LIMIT ?3",
        )?;
        let mut rows =
            statement.query(params![repo.worktree, tip.generation as i64, limit as i64])?;
        let mut operations = Vec::new();
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let prior = read_selection_operation(&tx, repo.worktree, &key)?;
            if prior.after != tip {
                return Err(invalid(
                    "selection operation chain does not match page boundary",
                ));
            }
            tip = prior.before;
            operations.push(prior);
        }
        if operations.len() < limit && tip.generation != 0 {
            return Err(invalid("missing selection operation"));
        }
        Ok(operations)
    }

    /// Restore the exact current operation's before-source/head values, under a
    /// NEW generation and receipt. No object deletion, filesystem or remote effect.
    /// Refuses if that operation no longer owns the current selection/generation.
    pub fn undo(
        &mut self,
        target: &str,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        let mutation = Mutation::Undo { target };
        if let Some(prior) = self.selection_receipt(request_key)? {
            return self.reconcile(prior, expected_generation, mutation);
        }
        check_request_key(target)?;
        let current = self.status()?;
        if current.generation != expected_generation {
            if let Some(prior) = self.selection_receipt(request_key)? {
                return self.reconcile(prior, expected_generation, mutation);
            }
            return Err(Error::Stale {
                expected: expected_generation,
                actual: current.generation,
            });
        }
        let restored = undo_selection(&self.connection, self.worktree, current, target)?;
        // Undo is new protection, not a promise to select a corrupt departed source.
        self.load_root(restored.root)?;
        if let Some(head) = restored.revision {
            self.revision(head)?;
        }
        self.publish(expected_generation, request_key, Vec::new(), mutation)
    }

    /// Read checked revision metadata, without loading all historical file bytes.
    pub fn revision(&self, id: Id) -> Result<Revision> {
        self.ensure_idle()?;
        read_revision(&self.connection, id)
    }

    /// Newest-first first-parent history, starting at an explicit revision or
    /// the selected authored head. Limit bounds records; the existing byte budget
    /// also bounds aggregate metadata. No partial result is returned on error.
    pub fn log(&self, start: Option<Id>, limit: usize) -> Result<Vec<(Id, Revision)>> {
        self.ensure_idle()?;
        if limit > MAX_OBJECTS {
            return Err(Error::Limit("history records"));
        }
        let mut next = match start {
            Some(id) => Some(id),
            None => self.status()?.revision,
        };
        if next.is_some_and(|id| id.kind != crate::REVISION_KIND) {
            return Err(invalid("history requires a revision ID"));
        }
        let mut seen = BTreeSet::new();
        let mut records = Vec::new();
        let mut total = 0;
        while let Some(id) = next {
            if records.len() == limit {
                break;
            }
            if !seen.insert(id) {
                return Err(invalid("revision ancestry cycle"));
            }
            let revision = self.read_log_record(id, &mut total)?;
            next = revision.parents.first().copied();
            records.push((id, revision));
        }
        Ok(records)
    }

    /// Inspect both native parent edges, optionally excluding everything
    /// reachable from another exact revision. Descendants precede ancestors;
    /// shared revisions appear once and clocks do not determine ordering.
    /// The limit bounds output, not verification. Both reachable metadata
    /// graphs are checked within a shared budget, without reading file data.
    pub fn log_graph(
        &self,
        start: Option<Id>,
        exclude: Option<Id>,
        limit: usize,
    ) -> Result<Vec<(Id, Revision)>> {
        self.log_graph_filtered(start, exclude, limit, None)
    }

    /// Filter authored history by changes to one exact path binding relative
    /// to each revision's first parent. Reads map routes, not file payloads.
    pub fn log_path(
        &self,
        start: Option<Id>,
        exclude: Option<Id>,
        all_parents: bool,
        path: &[Vec<u8>],
        limit: usize,
    ) -> Result<Vec<(Id, Revision)>> {
        self.ensure_idle()?;
        crate::validate_path(path)?;
        if path.is_empty() {
            return Err(invalid("path history requires an exact nonempty path"));
        }
        let mut path = LogPath::new(&self.connection, path)?;
        if all_parents || exclude.is_some() {
            return self.log_graph_filtered(start, exclude, limit, Some(path));
        }
        if limit > MAX_OBJECTS {
            return Err(Error::Limit("history records"));
        }
        let mut next = match start {
            Some(id) => Some(id),
            None => self.status()?.revision,
        };
        let mut seen = BTreeSet::new();
        let mut records = Vec::new();
        let mut total = 0;
        let mut parent = None;
        while let Some(id) = next {
            if records.len() == limit {
                break;
            }
            let revision = match parent.take() {
                Some(revision) => revision,
                None => self.read_log_record(id, &mut total)?,
            };
            if !seen.insert(id) {
                return Err(invalid("revision ancestry cycle"));
            }
            next = revision.parents.first().copied();
            if let Some(id) = next {
                if seen.len() == MAX_OBJECTS {
                    return Err(Error::Limit("history ancestry records"));
                }
                parent = Some(self.read_log_record(id, &mut total)?);
            }
            if path.changed(&revision, parent.as_ref().map(|revision| revision.root))? {
                records.push((id, revision));
            }
        }
        Ok(records)
    }

    fn log_graph_filtered(
        &self,
        start: Option<Id>,
        exclude: Option<Id>,
        limit: usize,
        mut path: Option<LogPath<'_>>,
    ) -> Result<Vec<(Id, Revision)>> {
        self.ensure_idle()?;
        if limit > MAX_OBJECTS {
            return Err(Error::Limit("history records"));
        }
        let start = match start {
            Some(id) => Some(id),
            None => self.status()?.revision,
        };
        if [start, exclude]
            .into_iter()
            .flatten()
            .any(|id| id.kind != crate::REVISION_KIND)
        {
            return Err(invalid("history requires a revision ID"));
        }
        let mut seen = BTreeMap::new();
        let mut roots = BTreeMap::new();
        let mut total = 0;
        let mut records = Vec::new();
        // Excluded ancestry is closed under parents, so it can seed the
        // visited set. The second walk both verifies and orders the difference.
        for (tip, include) in [(exclude, false), (start, true)] {
            let Some(tip) = tip else { continue };
            let mut stack = vec![LogVisit::Enter(tip)];
            while let Some(visit) = stack.pop() {
                match visit {
                    LogVisit::Enter(id) => {
                        match seen.get(&id) {
                            Some(LogState::Complete) => continue,
                            Some(LogState::Active) => {
                                return Err(invalid("revision ancestry cycle"));
                            }
                            None => {}
                        }
                        if seen.len() == MAX_OBJECTS {
                            return Err(Error::Limit("history ancestry records"));
                        }
                        seen.insert(id, LogState::Active);
                        let revision = self.read_log_record(id, &mut total)?;
                        if path.is_some() {
                            roots.insert(id, revision.root);
                        }
                        // LIFO visits the last parent first. Reversing the
                        // postorder favors the first parent where edges allow.
                        let parents = revision.parents.clone();
                        stack.push(LogVisit::Leave(id, include.then_some(revision)));
                        stack.extend(parents.into_iter().map(LogVisit::Enter));
                    }
                    LogVisit::Leave(id, revision) => {
                        seen.insert(id, LogState::Complete);
                        if let Some(revision) = revision {
                            records.push((id, revision));
                        }
                    }
                }
            }
        }
        records.reverse();
        if let Some(path) = &mut path {
            let mut matches = Vec::new();
            for (id, revision) in records {
                if matches.len() == limit {
                    break;
                }
                let parent = revision
                    .parents
                    .first()
                    .map(|id| {
                        roots
                            .get(id)
                            .copied()
                            .ok_or_else(|| invalid("missing path history comparison root"))
                    })
                    .transpose()?;
                if path.changed(&revision, parent)? {
                    matches.push((id, revision));
                }
            }
            Ok(matches)
        } else {
            records.truncate(limit);
            Ok(records)
        }
    }

    /// Count exact native revisions exclusive to each side. Qualify the
    /// complete metadata union once, then propagate reachability over its
    /// reverse postorder. Neither file blobs nor foreign ancestry are read.
    pub(super) fn history_distance(&self, head: Option<Id>, tip: Id) -> Result<(usize, usize)> {
        enum Visit {
            Enter(Id),
            Leave(Id),
        }
        struct Seen {
            parents: Vec<Id>,
            complete: bool,
            sides: usize,
        }
        let mut graph = BTreeMap::<Id, Seen>::new();
        let mut order = Vec::new();
        let mut bytes = 0;
        for root in [head, Some(tip)].into_iter().flatten() {
            let mut pending = vec![Visit::Enter(root)];
            while let Some(visit) = pending.pop() {
                match visit {
                    Visit::Enter(id) => {
                        if let Some(node) = graph.get(&id) {
                            if !node.complete {
                                return Err(invalid("revision ancestry cycle"));
                            }
                            continue;
                        }
                        if graph.len() == MAX_OBJECTS {
                            return Err(Error::Limit("history ancestry records"));
                        }
                        let parents = self.read_log_record(id, &mut bytes)?.parents;
                        pending.push(Visit::Leave(id));
                        pending.extend(parents.iter().copied().map(Visit::Enter));
                        graph.insert(
                            id,
                            Seen {
                                parents,
                                complete: false,
                                sides: 0,
                            },
                        );
                    }
                    Visit::Leave(id) => {
                        graph.get_mut(&id).expect("active ancestor").complete = true;
                        order.push(id);
                    }
                }
            }
        }
        if let Some(head) = head {
            graph.get_mut(&head).expect("verified head").sides |= 1;
        }
        graph.get_mut(&tip).expect("verified tip").sides |= 2;
        let mut counts = [0; 4];
        for id in order.into_iter().rev() {
            let node = graph.get_mut(&id).expect("verified ancestry");
            let sides = node.sides;
            counts[sides] += 1;
            for parent in std::mem::take(&mut node.parents) {
                graph.get_mut(&parent).expect("verified parent").sides |= sides;
            }
        }
        debug_assert_eq!(counts[0], 0);
        Ok((counts[1], counts[2]))
    }

    fn read_log_record(&self, id: Id, total: &mut usize) -> Result<Revision> {
        let payload = self.read_object(id)?;
        budget(total, payload.len())?;
        let Object::Revision(revision) = Object::decode(id, &payload)? else {
            return Err(invalid("history requires a revision ID"));
        };
        Ok(revision)
    }
}

struct LogPath<'a> {
    objects: rusqlite::Statement<'a>,
    path: &'a [Vec<u8>],
    bindings: BTreeMap<Id, Entry>,
    visits: usize,
    bytes: usize,
}

impl<'a> LogPath<'a> {
    fn new(connection: &'a Connection, path: &'a [Vec<u8>]) -> Result<Self> {
        Ok(Self {
            objects: connection.prepare("SELECT length, payload FROM objects WHERE id = ?1")?,
            path,
            bindings: BTreeMap::new(),
            visits: 0,
            bytes: 0,
        })
    }

    fn binding(&mut self, root: Id) -> Result<Entry> {
        if let Some(entry) = self.bindings.get(&root) {
            return Ok(entry.clone());
        }
        let entry = crate::engine::read_history_binding(root, self.path, |id| {
            if self.visits == MAX_OBJECTS {
                return Err(Error::Limit("path history map visits"));
            }
            self.visits += 1;
            query_payload(&mut self.objects, id, |bytes| {
                budget(&mut self.bytes, bytes.len())?;
                Ok(crate::engine::decode_path_node(id, bytes)?)
            })?
            .ok_or(Error::MissingObject(id))
        })?;
        self.bindings.insert(root, entry.clone());
        Ok(entry)
    }

    fn changed(&mut self, revision: &Revision, parent: Option<Id>) -> Result<bool> {
        let here = self.binding(revision.root)?;
        if let Some(root) = parent {
            Ok(here != self.binding(root)?)
        } else {
            // An anchor is a visible boundary even when the path is absent.
            Ok(revision.git_origin.is_some() || here != Entry::Absent)
        }
    }
}

enum LogVisit {
    Enter(Id),
    Leave(Id, Option<Revision>),
}

enum LogState {
    Active,
    Complete,
}

pub(super) fn read_revision(connection: &Connection, id: Id) -> Result<Revision> {
    if id.kind != crate::REVISION_KIND {
        return Err(invalid("expected a revision ID"));
    }
    let payload = read_object_optional(connection, id)?.ok_or(Error::MissingObject(id))?;
    let Object::Revision(revision) = Object::decode(id, &payload)? else {
        return Err(invalid("expected a revision ID"));
    };
    Ok(revision)
}

/// Prove an exact native parent path, without reading historical file contents
/// or following projected Git parents. Both ordered parent edges count.
pub(super) fn owns_revision(connection: &Connection, tip: Id, ancestor: Id) -> Result<bool> {
    let mut discovered = BTreeSet::from([tip]);
    let mut pending = vec![tip];
    let mut bytes = 0;
    while let Some(id) = pending.pop() {
        let payload = read_object_optional(connection, id)?.ok_or(Error::MissingObject(id))?;
        budget(&mut bytes, payload.len())?;
        let Object::Revision(revision) = Object::decode(id, &payload)? else {
            return Err(invalid("ancestry requires exact revision IDs"));
        };
        if id == ancestor {
            return Ok(true);
        }
        for parent in revision.parents.into_iter().rev() {
            if discovered.insert(parent) {
                if discovered.len() > MAX_OBJECTS {
                    return Err(Error::Limit("revision ancestry records"));
                }
                pending.push(parent);
            }
        }
    }
    Ok(false)
}

pub(super) fn authored_root(connection: &Connection, head: Option<Id>) -> Result<Id> {
    match head {
        Some(head) => Ok(read_revision(connection, head)?.root),
        None => Ok(Object::Map(crate::Node::Leaf(Vec::new())).id()?),
    }
}

pub(super) fn require_clean_selection(connection: &Connection, current: Selection) -> Result<()> {
    if current.root != authored_root(connection, current.revision)? {
        return Err(invalid(
            "revision selection refuses selected-but-uncommitted source; commit it or undo its current source operation first",
        ));
    }
    Ok(())
}

pub(super) fn undo_selection(
    connection: &Connection,
    worktree: i64,
    current: Selection,
    target: &str,
) -> Result<Selection> {
    let original = match receipt(connection, target, Some(worktree))? {
        Some(Receipt::Selection(original)) => original,
        Some(Receipt::Ref(_)) => {
            return Err(invalid(
                "selection undo cannot target a reference operation",
            ));
        }
        Some(Receipt::GitPush(_)) => {
            return Err(invalid("selection undo cannot undo Git publication"));
        }
        None => return Err(invalid("undo target has no committed receipt")),
    };
    if original.after.generation != current.generation {
        return Err(Error::Stale {
            expected: original.after.generation,
            actual: current.generation,
        });
    }
    if matches!(
        original.operation,
        Operation::MergePrepare { .. } | Operation::MergeCancel { .. }
    ) {
        return Err(invalid(
            "undo cannot change merge preparation state; use merge --cancel",
        ));
    }
    if matches!(
        original.operation,
        Operation::PickPrepare { .. } | Operation::PickCancel { .. }
    ) {
        return Err(invalid(
            "undo cannot change cherry-pick preparation state; use cherry-pick --cancel",
        ));
    }
    if matches!(
        original.operation,
        Operation::RevertPrepare { .. } | Operation::RevertCancel { .. }
    ) {
        return Err(invalid(
            "undo cannot change revert preparation state; use revert --cancel",
        ));
    }
    if matches!(
        original.operation,
        Operation::ShelfPrepare { .. } | Operation::ShelfCancel { .. }
    ) {
        return Err(invalid(
            "undo cannot change shelf preparation state; use shelf cancel",
        ));
    }
    if matches!(
        original.operation,
        Operation::ShelfSave { .. } | Operation::ShelfApply { .. }
    ) {
        return Err(invalid(
            "undo does not change shelved files; use shelf list or shelf apply",
        ));
    }
    if matches!(original.operation, Operation::BranchRevert { .. }) {
        return Err(invalid(
            "undo does not reverse a workspace revert; use revert on the new revision",
        ));
    }
    if matches!(
        original.operation,
        Operation::BranchAdvance { .. }
            | Operation::BranchMerge { .. }
            | Operation::BranchPick { .. }
            | Operation::GitMergeHere { .. }
    ) {
        return Err(invalid(
            "undo cannot reverse a workspace advance, merge or cherry-pick",
        ));
    }
    if matches!(
        original.operation,
        Operation::ReplayPrepare { .. } | Operation::ReplayCancel { .. }
    ) {
        return Err(invalid(
            "undo cannot change a replay preparation; use the cancellation command from status",
        ));
    }
    if matches!(original.operation, Operation::RestackHere { .. }) {
        return Err(invalid(
            "undo cannot reverse the file effects of restack --here",
        ));
    }
    if matches!(
        original.operation,
        Operation::Branch { .. }
            | Operation::BranchSwitch { .. }
            | Operation::GitAdvanceHere { .. }
            | Operation::GitRebaseHere { .. }
            | Operation::GitBranchUpdate(_)
    ) {
        return Err(invalid(
            "undo does not change branch attachment; use branch switch, attach or detach",
        ));
    }
    if original.after != current {
        return Err(invalid(
            "undo target does not match the current source/head",
        ));
    }
    Ok(original.before)
}

pub(super) fn validate_authoring(author: &str, message: &str) -> Result<()> {
    if author.trim().is_empty() {
        return Err(invalid("author must not be blank"));
    }
    if author.len() > crate::codec::MAX_AUTHOR || message.len() > crate::codec::MAX_MESSAGE {
        return Err(Error::Limit("revision metadata"));
    }
    Ok(())
}

pub(super) fn authoring_matches(
    connection: &Connection,
    prior: &SelectionReceipt,
    author: &str,
    message: &str,
    kind: Authoring,
) -> Result<bool> {
    let id = prior
        .after
        .revision
        .ok_or_else(|| invalid("commit receipt has no revision"))?;
    let revision = read_revision(connection, id)?;
    if revision.author != author || revision.message != message || revision.root != prior.after.root
    {
        return Ok(false);
    }
    Ok(match kind {
        Authoring::Amend => {
            let predecessor = read_revision(
                connection,
                prior
                    .before
                    .revision
                    .ok_or_else(|| invalid("amend receipt has no predecessor"))?,
            )?;
            revision.parents == predecessor.parents && revision.change == predecessor.change
        }
        Authoring::Commit => {
            revision.parents == prior.before.revision.into_iter().collect::<Vec<_>>()
        }
        Authoring::Merge { parent } => {
            let head = prior
                .before
                .revision
                .ok_or_else(|| invalid("merge commit receipt has no predecessor"))?;
            revision.parents == [head, parent]
        }
    })
}

pub(super) fn prepare(
    connection: &Connection,
    before: Selection,
    author: &str,
    message: &str,
    kind: Authoring,
) -> Result<(Id, Vec<u8>)> {
    let (parents, predecessor) = match kind {
        Authoring::Commit => (before.revision.into_iter().collect(), None),
        Authoring::Merge { parent } => {
            let head = before
                .revision
                .ok_or_else(|| invalid("merge commit requires an authored head"))?;
            if head == parent {
                return Err(invalid("merge commit requires distinct parents"));
            }
            (vec![head, parent], None)
        }
        Authoring::Amend => {
            let id = before
                .revision
                .ok_or_else(|| invalid("amend requires an authored head"))?;
            let previous = read_revision(connection, id)?;
            (previous.parents, Some((previous.change, previous.time_ns)))
        }
    };
    // An amend's actual parents are its predecessor's parents, not the
    // predecessor itself. Check those direct metadata rows before publication.
    for &parent in &parents {
        read_revision(connection, parent)?;
    }
    let (change, previous_time) = if let Some((change, time)) = predecessor {
        (change, Some(time))
    } else {
        let mut change = [0; 16];
        getrandom::fill(&mut change).map_err(std::io::Error::other)?;
        (change, None)
    };
    let mut time_ns: i64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(std::io::Error::other)?
        .as_nanos()
        .try_into()
        .map_err(|_| Error::Limit("revision timestamp"))?;
    // Even an unchanged amend in the same clock tick is a distinct immutable
    // revision. No monotonic-clock claim is made for ordinary authored times.
    if previous_time == Some(time_ns) {
        time_ns = time_ns
            .checked_add(1)
            .ok_or(Error::Limit("revision timestamp"))?;
    }
    let object = Object::Revision(Revision {
        root: before.root,
        parents,
        change,
        author: author.to_owned(),
        message: message.to_owned(),
        time_ns,
        timezone_minutes: 0,
        git_origin: None,
    });
    let payload = encode_bounded(&object)?;
    Ok((object.id()?, payload))
}
