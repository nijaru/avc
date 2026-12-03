//! A selection lease spans filesystem effects, without keeping SQLite's write
//! lock held while talking to the filesystem. Only a checked completion moves
//! the branch; abort stops the operation without overwriting anything.
use super::*;

mod shelf;
use shelf::ShelfPlan;
pub(super) use shelf::require_shelf_descendant;
pub use shelf::{ShelfEntry, ShelfState};

pub(super) const FILE_WITNESS: usize = 56;
const MAX_FILES: usize = if cfg!(feature = "experimental-large-blobs") {
    1024
} else {
    512
};
pub(super) const MAX_WITNESS_BYTES: usize = MAX_FILES * FILE_WITNESS;

pub(super) fn read_pending_restore(
    connection: &Connection,
    worktree: i64,
) -> Result<Option<String>> {
    let key: Option<String> = connection
        .query_row(
            "SELECT request_key FROM file_restores WHERE worktree = ?1 AND state = 0",
            [worktree],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(key) = &key {
        check_key(key)?;
    }
    Ok(key)
}

pub(super) fn read_pending_switch(
    connection: &Connection,
    worktree: i64,
) -> Result<Option<(BranchName, String)>> {
    connection
        .query_row(
            "SELECT target, request_key FROM branch_switches WHERE worktree = ?1 AND state = 0",
            [worktree],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
        .map(|(name, key)| {
            check_key(&key)?;
            Ok((name.parse()?, key))
        })
        .transpose()
}

pub(super) fn require_no_pending(connection: &Connection, worktree: Option<i64>) -> Result<()> {
    let pending: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM branch_switches WHERE state = 0 AND (?1 IS NULL OR worktree = ?1))",
        [worktree], |row| row.get(0),
    )?;
    if pending {
        return Err(Error::SwitchPending);
    }
    let restore: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM file_restores WHERE state = 0 AND (?1 IS NULL OR worktree = ?1))",
        [worktree], |row| row.get(0),
    )?;
    if restore {
        return Err(Error::RestorePending);
    }
    Ok(())
}

pub(super) fn require_available(connection: &Connection, branch: &BranchName) -> Result<()> {
    let reserved: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM branch_switches WHERE state = 0 AND target = ?1)",
        [branch.as_str()],
        |row| row.get(0),
    )?;
    if reserved {
        return Err(invalid("branch is reserved by a pending switch"));
    }
    Ok(())
}

fn active_preparation(connection: &Connection, worktree: i64) -> Result<Option<String>> {
    Ok(connection
        .query_row(
            "SELECT preparation FROM integration_drafts WHERE worktree = ?1",
            [worktree],
            |row| row.get(0),
        )
        .optional()?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DraftKind {
    Merge,
    Pick,
    Revert,
    Shelf,
    GitRebase,
    Restack,
}

impl DraftKind {
    pub(super) fn of(operation: &Operation) -> Option<Self> {
        match operation {
            Operation::MergePrepare { .. } => Some(Self::Merge),
            Operation::PickPrepare { .. } => Some(Self::Pick),
            Operation::RevertPrepare { .. } => Some(Self::Revert),
            Operation::ShelfPrepare { .. } => Some(Self::Shelf),
            Operation::ReplayPrepare { draft, .. } => Some(draft.kind()),
            _ => None,
        }
    }

    pub(super) fn cancellation(self, preparation: &str) -> Operation {
        let preparation = preparation.to_owned();
        match self {
            Self::Merge => Operation::MergeCancel { preparation },
            Self::Pick => Operation::PickCancel { preparation },
            Self::Revert => Operation::RevertCancel { preparation },
            Self::Shelf => Operation::ShelfCancel { preparation },
            Self::GitRebase | Self::Restack => Operation::ReplayCancel {
                preparation,
                git: self == Self::GitRebase,
            },
        }
    }
}

pub(super) fn active_draft(
    connection: &Connection,
    worktree: i64,
    current: Selection,
) -> Result<Option<SelectionReceipt>> {
    active_preparation(connection, worktree)?
        .map(|key| require_draft(connection, worktree, &key, current, None))
        .transpose()
}

pub(super) fn require_no_draft(connection: &Connection, worktree: i64) -> Result<()> {
    if let Some(key) = active_preparation(connection, worktree)? {
        return Err(invalid(
            match DraftKind::of(&read_preparation(connection, worktree, &key)?.operation) {
                Some(DraftKind::Merge) => {
                    "a merge is active; run avc status, then finish or cancel it"
                }
                Some(DraftKind::Pick) => {
                    "a cherry-pick is active; run avc status, then finish or cancel it"
                }
                Some(DraftKind::Revert) => {
                    "a revert is active; run avc status, then finish or cancel it"
                }
                Some(DraftKind::Shelf) => {
                    "a shelf application is active; run avc status, then finish or cancel it"
                }
                Some(DraftKind::GitRebase) => {
                    "a Git replay is active; run avc status, then continue or cancel it"
                }
                Some(DraftKind::Restack) => {
                    "a restack is active; run avc status, then continue or cancel it"
                }
                None => "an invalid integration preparation reserves this worktree",
            },
        ));
    }
    Ok(())
}

pub(super) fn read_preparation(
    connection: &Connection,
    worktree: i64,
    key: &str,
) -> Result<SelectionReceipt> {
    check_key(key)?;
    // Check the kind before decoding; a malformed cancellation must not
    // recursively follow arbitrary operation links.
    let prepared: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM operations WHERE request_key = ?1 AND worktree = ?2 AND kind IN ('merge-prepare', 'pick-prepare', 'revert-prepare', 'shelf-prepare', 'git-rebase-prepare', 'restack-prepare'))",
        params![key, worktree], |row| row.get(0),
    )?;
    if !prepared {
        return Err(invalid(
            "integration preparation does not belong to this worktree",
        ));
    }
    selection_receipt(connection, key, worktree)?
        .ok_or_else(|| invalid("missing integration preparation"))
}

pub(super) fn require_draft(
    connection: &Connection,
    worktree: i64,
    key: &str,
    current: Selection,
    kind: Option<DraftKind>,
) -> Result<SelectionReceipt> {
    let wrong_preparation = || {
        invalid(match kind {
            Some(DraftKind::Merge) => "not the active merge preparation in this worktree",
            Some(DraftKind::Pick) => "not the active cherry-pick preparation in this worktree",
            Some(DraftKind::Revert) => "not the active revert preparation in this worktree",
            Some(DraftKind::Shelf) => "not the active shelf preparation in this worktree",
            Some(DraftKind::GitRebase) => "not the active Git replay preparation in this worktree",
            Some(DraftKind::Restack) => "not the active restack preparation in this worktree",
            None => "not the active integration preparation in this worktree",
        })
    };
    if active_preparation(connection, worktree)?.as_deref() != Some(key) {
        return Err(wrong_preparation());
    }
    let draft = read_preparation(connection, worktree, key)?;
    if kind.is_some() && DraftKind::of(&draft.operation) != kind {
        return Err(wrong_preparation());
    }
    let (Operation::MergePrepare { name, .. }
    | Operation::PickPrepare { name, .. }
    | Operation::RevertPrepare { name, .. }
    | Operation::ShelfPrepare { name, .. }
    | Operation::ReplayPrepare { name, .. }) = &draft.operation
    else {
        return Err(invalid("invalid integration preparation kind"));
    };
    if current.revision != draft.before.revision
        || current.generation < draft.after.generation
        || branch::attached(connection, worktree)?.as_ref() != Some(name)
        || (current.generation == draft.after.generation && current != draft.after)
    {
        return Err(invalid(
            "integration preparation lost its branch or saved selection",
        ));
    }
    Ok(draft)
}

pub(super) fn draft_basis(connection: &Connection, draft: &SelectionReceipt) -> Result<Id> {
    match draft.operation {
        Operation::ReplayPrepare { .. } => {
            history::authored_root(connection, draft.before.revision)
        }
        _ => Ok(draft.before.root),
    }
}

pub(super) fn close_draft(connection: &Connection, worktree: i64, key: &str) -> Result<()> {
    if connection.execute(
        "DELETE FROM integration_drafts WHERE worktree = ?1 AND preparation = ?2",
        params![worktree, key],
    )? != 1
    {
        return Err(invalid("active integration preparation changed"));
    }
    Ok(())
}

/// The original physical worktree, selection and branch of a pending pull.
/// A transfer can run without holding the workspace lock; applying its result
/// then requires this same basis, not whichever branch is attached later.
pub struct BranchAdvanceBasis {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    physical: [u8; 48],
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    worktree: i64,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    from: Selection,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    branch: BranchName,
}

impl BranchAdvanceBasis {
    /// The branch attached when this pull was pinned.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn branch(&self) -> &BranchName {
        &self.branch
    }

    /// Fence configured ref reception against the checkout pinned for application.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn require_receiver(
        &self,
        database: [u8; 16],
        worktree: i64,
        from: Selection,
        branch: &BranchName,
    ) -> Result<()> {
        if self.physical[32..] != database
            || self.worktree != worktree
            || self.from != from
            || &self.branch != branch
        {
            return Err(invalid(
                "the branch, selection or store changed while starting pull",
            ));
        }
        Ok(())
    }

    /// Authored revision in the exact checkout pinned for this pull.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn authored_revision(&self) -> Option<Id> {
        self.from.revision
    }
}

/// One recorded Git fetch and the exact editor checkout it may update.
/// Fetching does not move the branch; applying may still decline the move.
pub struct GitPullObservation {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    basis: BranchAdvanceBasis,
    receipt: RefReceipt,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    snapshot: Option<crate::git::GitSnapshot>,
}

impl GitPullObservation {
    pub fn receipt(&self) -> &RefReceipt {
        &self.receipt
    }
}

/// Checked path states for the pending move in this physical worktree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceMoveReport {
    pub request_key: String,
    pub target: BranchName,
    pub paths: Vec<WorkspaceMovePath>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceMovePath {
    pub path: Vec<Vec<u8>>,
    pub state: WorkspacePathState,
    /// A regular file with the recorded before-inode is present in escrow.
    /// This does not promise that its current bytes can be read stably.
    pub displaced_file: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkspacePathState {
    Ready,
    Applied,
    Blocked(String),
}

impl Repository {
    /// Check the pending move's paths without changing files, escrow or lease.
    /// Individual observations can become stale; resume still checks them all.
    pub fn inspect_pending_move(project: &Path) -> Result<Option<WorkspaceMoveReport>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::inspect_pending(project);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = project;
            Err(invalid("workspace move inspection requires Linux or macOS"))
        }
    }

    /// Observe one displaced regular file from an exact workspace move.
    /// Returns its present escrow bytes and executable bit, not a historical
    /// blob or the staged replacement. Selection, live files and escrow stay put.
    pub fn displaced_workspace_file(
        project: &Path,
        key: &str,
        path: &[Vec<u8>],
    ) -> Result<(Vec<u8>, bool)> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::displaced_file(project, key, path);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, key, path);
            Err(invalid("displaced file recovery requires Linux or macOS"))
        }
    }

    /// Inspect a pending file restore without opening live source or escrow.
    pub fn pending_file_restore(project: &Path) -> Result<Option<String>> {
        let repo = Self::open_for_inspection(project)?;
        read_pending_restore(&repo.connection, repo.worktree)
    }

    /// Restore one regular file from the exact revision or current saved source.
    /// Selection and history stay unchanged. Retain any original bytes; never
    /// replace a file created after observing absence. False means no write needed.
    pub fn restore_file_here(
        project: &Path,
        path: &[Vec<u8>],
        revision: Option<Id>,
        key: &str,
    ) -> Result<bool> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::restore::start(project, path, revision, key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, path, revision, key);
            Err(invalid("file restore requires Linux or macOS"))
        }
    }

    /// Finish a checked file restore in its original worktree.
    pub fn resume_file_restore(project: &Path) -> Result<String> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::restore::resume(project);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = project;
            Err(invalid("file restore requires Linux or macOS"))
        }
    }

    /// Release a file restore lease. Does not roll back live effects.
    pub fn abort_file_restore(project: &Path) -> Result<String> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::restore::abort(project);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = project;
            Err(invalid("file restore requires Linux or macOS"))
        }
    }

    /// Return the checked bytes authorized for displacement by this worktree.
    /// Returns None if the original path was absent (not an empty file).
    pub fn file_before_restore(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.ensure_idle()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::restore::before(self, key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = key;
            Err(invalid("file restore requires Linux or macOS"))
        }
    }

    /// Inspect the pending operation without accessing source files or escrow.
    pub fn pending_switch(project: &Path) -> Result<Option<(BranchName, String)>> {
        let repo = Self::open_for_inspection(project)?;
        read_pending_switch(&repo.connection, repo.worktree)
    }

    /// Switch to a frozen branch in this physical worktree. Nothing is discarded:
    /// changed paths must match the authorized before-state, and displaced files
    /// remain in the private escrow, including writes through old editor FDs.
    pub fn switch_branch(
        project: &Path,
        target: &BranchName,
        key: &str,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::start(project, target, key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, target, key);
            Err(invalid("branch switch requires Linux or macOS"))
        }
    }

    /// Fast-forward the attached branch to an exact, fully verified revision.
    /// An already-current revision has no file effects or new receipt.
    pub fn advance_branch_here(
        project: &Path,
        revision: Id,
        key: &str,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::advance_native(project, revision, key, unix::Integration::FastForward(None));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, revision, key);
            Err(invalid(
                "same-directory branch advance requires Linux or macOS",
            ))
        }
    }

    /// Replay a clean, linear native range into the attached branch and its
    /// current folder. Conflicts and obstructing edits stop before file moves.
    pub fn restack_here(
        project: &Path,
        base: Id,
        onto: Id,
        expected_generation: Option<u64>,
        key: &str,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::restack_native(project, base, onto, expected_generation, key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, base, onto, expected_generation, key);
            Err(invalid("same-directory restack requires Linux or macOS"))
        }
    }

    /// Save one conflict in an exact native replay without applying it to live files.
    pub fn prepare_restack_draft(
        project: &Path,
        base: Id,
        onto: Id,
        expected_generation: Option<u64>,
        key: &str,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::draft_restack(project, base, onto, expected_generation, key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, base, onto, expected_generation, key);
            Err(invalid("same-directory restack requires Linux or macOS"))
        }
    }

    /// Accept a saved restack resolution and resume replay in the same folder.
    pub fn continue_restack(
        project: &Path,
        preparation: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::continue_replay(project, preparation, key, DraftKind::Restack);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, preparation, key);
            Err(invalid("same-directory restack requires Linux or macOS"))
        }
    }

    /// Cancel the saved candidate without touching live files.
    pub fn cancel_restack(
        project: &Path,
        preparation: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        Self::cancel_draft(project, preparation, key, DraftKind::Restack)
    }

    /// Pin a clean attached worktree before fetching for a pull.
    pub fn pin_branch_advance(project: &Path) -> Result<BranchAdvanceBasis> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::pin_native(project);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = project;
            Err(invalid("native pull requires Linux or macOS"))
        }
    }

    /// Apply a transfer only to the physical worktree and branch first pinned.
    /// If the branch already contains the incoming revision, do not move it.
    pub fn advance_pinned_branch(
        project: &Path,
        revision: Id,
        key: &str,
        basis: &BranchAdvanceBasis,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::advance_native(
            project,
            revision,
            key,
            unix::Integration::FastForward(Some(basis)),
        );
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, revision, key, basis);
            Err(invalid("native pull requires Linux or macOS"))
        }
    }

    /// Fast-forward the pinned branch, or author a clean merge if it diverged.
    /// Conflicts and changed checkout/selection refuse without moving files.
    pub fn merge_pinned_branch(
        project: &Path,
        revision: Id,
        author: &str,
        message: &str,
        key: &str,
        basis: &BranchAdvanceBasis,
    ) -> Result<Option<SelectionReceipt>> {
        Self::integrate_pinned_merge(project, revision, author, message, key, basis, false)
    }

    /// Like `merge_pinned_branch`, but save a typed candidate on conflict.
    /// A `MergePrepare` receipt binds the pinned selection and exact parent,
    /// not the author or message, which are supplied when finishing the merge.
    pub fn merge_or_prepare_pinned_branch(
        project: &Path,
        revision: Id,
        author: &str,
        message: &str,
        key: &str,
        basis: &BranchAdvanceBasis,
    ) -> Result<Option<SelectionReceipt>> {
        Self::integrate_pinned_merge(project, revision, author, message, key, basis, true)
    }

    fn integrate_pinned_merge(
        project: &Path,
        revision: Id,
        author: &str,
        message: &str,
        key: &str,
        basis: &BranchAdvanceBasis,
        save_conflicts: bool,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::advance_native(
            project,
            revision,
            key,
            unix::Integration::Merge {
                basis,
                author,
                message,
                save_conflicts,
            },
        );
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (
                project,
                revision,
                author,
                message,
                key,
                basis,
                save_conflicts,
            );
            Err(invalid("pull with merge requires Linux or macOS"))
        }
    }

    /// Fast-forward the pinned branch, or replay its linear suffix on the
    /// exact fetched revision. The caller must not use this to rewrite shared work.
    pub fn replay_pinned_branch(
        project: &Path,
        revision: Id,
        key: &str,
        basis: &BranchAdvanceBasis,
    ) -> Result<Option<SelectionReceipt>> {
        Self::integrate_pinned_replay(project, revision, key, basis, false)
    }

    /// Like `replay_pinned_branch`, but save a typed checkpoint on conflict.
    /// The draft retains the exact fetched parent and any clean replay prefix.
    pub fn replay_or_prepare_pinned_branch(
        project: &Path,
        revision: Id,
        key: &str,
        basis: &BranchAdvanceBasis,
    ) -> Result<Option<SelectionReceipt>> {
        Self::integrate_pinned_replay(project, revision, key, basis, true)
    }

    fn integrate_pinned_replay(
        project: &Path,
        revision: Id,
        key: &str,
        basis: &BranchAdvanceBasis,
        save_conflicts: bool,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::advance_native(
            project,
            revision,
            key,
            unix::Integration::Replay {
                basis,
                save_conflicts,
            },
        );
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, revision, key, basis, save_conflicts);
            Err(invalid("pull with rebase requires Linux or macOS"))
        }
    }

    /// Pin the editor checkout and fetch a bound Git branch without moving it.
    /// The workspace lock is released during the fetch.
    pub fn fetch_git_for_pull(
        project: &Path,
        upstream: &RefName,
        key: &str,
        https: &crate::git::GitHttpsOptions,
    ) -> Result<GitPullObservation> {
        Self::fetch_git_for_pull_from(project, Some(upstream), key, https)
    }

    /// As above, but use the pinned attached branch's configured default if
    /// no explicit upstream was supplied.
    pub fn fetch_git_for_pull_from(
        project: &Path,
        upstream: Option<&RefName>,
        key: &str,
        https: &crate::git::GitHttpsOptions,
    ) -> Result<GitPullObservation> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::fetch_git_for_pull(project, upstream, key, https);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, upstream, key, https);
            Err(invalid("git pull requires Linux or macOS"))
        }
    }

    /// Fast-forward only the originally pinned checkout to the exact Git observation.
    pub fn advance_git_pull(
        project: &Path,
        observation: GitPullObservation,
        key: &str,
        https: &crate::git::GitHttpsOptions,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::apply_git_pull(project, observation, key, https, unix::GitHere::Advance);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, observation, key, https);
            Err(invalid("git pull requires Linux or macOS"))
        }
    }

    /// Update the originally pinned checkout to the exact Git observation,
    /// replaying its unpublished linear suffix only if both sides advanced.
    pub fn replay_git_pull(
        project: &Path,
        observation: GitPullObservation,
        key: &str,
        https: &crate::git::GitHttpsOptions,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::apply_git_pull(
            project,
            observation,
            key,
            https,
            unix::GitHere::PullReplay {
                save_conflicts: false,
            },
        );
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, observation, key, https);
            Err(invalid("git pull --rebase requires Linux or macOS"))
        }
    }

    /// Integrate the pinned Git observation without rewriting shared native
    /// history. A snapshot anchor can advance directly; otherwise the fetched
    /// Git ancestry must contain the exact native head projection.
    pub fn merge_git_pull(
        project: &Path,
        observation: GitPullObservation,
        key: &str,
        https: &crate::git::GitHttpsOptions,
        author: &str,
        message: &str,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::apply_git_pull(
            project,
            observation,
            key,
            https,
            unix::GitHere::PullMerge { author, message },
        );
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, observation, key, https, author, message);
            Err(invalid("git pull --merge requires Linux or macOS"))
        }
    }

    /// Integrate the pinned observation and replay only the unpublished
    /// linear suffix above an independently proven shared native prefix.
    pub fn merge_replay_git_pull(
        project: &Path,
        observation: GitPullObservation,
        key: &str,
        https: &crate::git::GitHttpsOptions,
        author: &str,
        message: &str,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::apply_git_pull(
            project,
            observation,
            key,
            https,
            unix::GitHere::PullMergeReplay {
                author,
                message,
                save_conflicts: false,
            },
        );
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, observation, key, https, author, message);
            Err(invalid("git pull --merge --rebase requires Linux or macOS"))
        }
    }

    /// Replay onto the exact fetched Git tip, saving a checkpoint instead of
    /// moving live files if the replay conflicts. Merge authoring metadata
    /// selects integration above the shared native prefix before replaying.
    pub fn replay_or_prepare_git_pull(
        project: &Path,
        observation: GitPullObservation,
        key: &str,
        https: &crate::git::GitHttpsOptions,
        integration: Option<(&str, &str)>,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::apply_git_pull(
            project,
            observation,
            key,
            https,
            match integration {
                Some((author, message)) => unix::GitHere::PullMergeReplay {
                    author,
                    message,
                    save_conflicts: true,
                },
                None => unix::GitHere::PullReplay {
                    save_conflicts: true,
                },
            },
        );
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, observation, key, https, integration);
            Err(invalid(
                "git pull --rebase --prepare requires Linux or macOS",
            ))
        }
    }

    /// Merge divergent native history into the attached branch and this directory.
    /// An ancestor already included by the branch has no effects. Conflicts,
    /// incomplete ancestry and obstructing local edits refuse before file moves.
    pub fn merge_branch_here(
        project: &Path,
        parent: Id,
        author: &str,
        message: &str,
        key: &str,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::merge_native(project, parent, author, message, key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, parent, author, message, key);
            Err(invalid("same-directory merge requires Linux or macOS"))
        }
    }

    /// Apply one exact single-parent native change in this directory.
    /// The new revision has only the current head as parent. Conflicts,
    /// unchanged results and overlapping live edits refuse before file moves.
    pub fn cherry_pick_here(
        project: &Path,
        picked: Id,
        author: &str,
        message: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::apply_change(project, ChangeEdit::Pick(picked), author, message, key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, picked, author, message, key);
            Err(invalid(
                "same-directory cherry-pick requires Linux or macOS",
            ))
        }
    }

    /// Invert an exact native single-parent ancestor as a new revision.
    /// Keep the branch and its editor directory attached throughout.
    pub fn revert_here(
        project: &Path,
        reverted: Id,
        author: &str,
        message: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::apply_change(project, ChangeEdit::Revert(reverted), author, message, key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, reverted, author, message, key);
            Err(invalid("same-directory revert requires Linux or macOS"))
        }
    }

    /// Read the active merge identity without scanning any live files.
    pub fn pending_merge(project: &Path) -> Result<Option<SelectionReceipt>> {
        let repo = Self::open_for_inspection(project)?;
        let tx = repo.connection.unchecked_transaction()?;
        let draft = active_draft(&tx, repo.worktree, selection(&tx, repo.worktree)?)?;
        tx.commit()?;
        Ok(draft.filter(|r| DraftKind::of(&r.operation) == Some(DraftKind::Merge)))
    }

    /// Save an unresolved merge against the current attached branch, with no live effects.
    pub fn prepare_branch_merge(project: &Path, parent: Id, key: &str) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::draft_merge(project, parent, key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, parent, key);
            Err(invalid("same-directory merge requires Linux or macOS"))
        }
    }

    /// Apply the resolved saved selection for one exact preparation and author both parents.
    pub fn finish_branch_merge(
        project: &Path,
        preparation: &str,
        author: &str,
        message: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::finish_draft(project, preparation, author, message, key, DraftKind::Merge);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, preparation, author, message, key);
            Err(invalid("same-directory merge requires Linux or macOS"))
        }
    }

    /// Cancel one exact merge preparation. Never write or roll back live files.
    pub fn cancel_branch_merge(
        project: &Path,
        preparation: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        Self::cancel_draft(project, preparation, key, DraftKind::Merge)
    }

    /// Save a conflicting cherry-pick without touching live files or advancing the branch.
    pub fn prepare_cherry_pick(project: &Path, picked: Id, key: &str) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::draft_change(project, ChangeEdit::Pick(picked), key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, picked, key);
            Err(invalid(
                "same-directory cherry-pick requires Linux or macOS",
            ))
        }
    }

    /// Author and apply one exact resolved cherry-pick, with a single parent.
    pub fn finish_cherry_pick(
        project: &Path,
        preparation: &str,
        author: &str,
        message: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::finish_draft(project, preparation, author, message, key, DraftKind::Pick);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, preparation, author, message, key);
            Err(invalid(
                "same-directory cherry-pick requires Linux or macOS",
            ))
        }
    }

    /// Cancel one exact cherry-pick preparation, leaving live files alone.
    pub fn cancel_cherry_pick(
        project: &Path,
        preparation: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        Self::cancel_draft(project, preparation, key, DraftKind::Pick)
    }

    /// Save a conflicting inverse without writing working files or moving the branch.
    pub fn prepare_revert(project: &Path, reverted: Id, key: &str) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::draft_change(project, ChangeEdit::Revert(reverted), key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, reverted, key);
            Err(invalid("same-directory revert requires Linux or macOS"))
        }
    }

    /// Author the resolved inverse as a new commit and apply its workspace delta.
    pub fn finish_revert(
        project: &Path,
        preparation: &str,
        author: &str,
        message: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::finish_draft(
            project,
            preparation,
            author,
            message,
            key,
            DraftKind::Revert,
        );
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, preparation, author, message, key);
            Err(invalid("same-directory revert requires Linux or macOS"))
        }
    }

    /// End one exact revert preparation without touching live files.
    pub fn cancel_revert(project: &Path, preparation: &str, key: &str) -> Result<SelectionReceipt> {
        Self::cancel_draft(project, preparation, key, DraftKind::Revert)
    }

    fn cancel_draft(
        project: &Path,
        preparation: &str,
        key: &str,
        kind: DraftKind,
    ) -> Result<SelectionReceipt> {
        check_key(preparation)?;
        check_key(key)?;
        let mut repo = Self::open(project)?;
        if let Some(prior) = repo.selection_receipt(key)? {
            return if prior.operation == kind.cancellation(preparation) {
                Ok(prior)
            } else {
                Err(Error::RequestKeyReuse(key.to_owned()))
            };
        }
        let generation = repo.status()?.generation;
        repo.publish(
            generation,
            key,
            Vec::new(),
            Mutation::CancelDraft { preparation, kind },
        )
    }

    /// Merge an exact observed Git snapshot that already contains the branch's
    /// verified Git projection, retaining the authored head and staying here.
    pub fn merge_git_here(
        project: &Path,
        upstream: &RefName,
        author: &str,
        message: &str,
        key: &str,
        https: &crate::git::GitHttpsOptions,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::merge_git(project, upstream, author, message, key, https, false);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, upstream, author, message, key, https);
            Err(invalid("same-directory Git merge requires Linux or macOS"))
        }
    }

    /// Integrate the fetched Git snapshot on the shared native prefix and
    /// replay unpublished linear revisions in the current directory.
    pub fn merge_rebase_git_here(
        project: &Path,
        upstream: &RefName,
        author: &str,
        message: &str,
        key: &str,
        https: &crate::git::GitHttpsOptions,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::merge_git(project, upstream, author, message, key, https, true);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, upstream, author, message, key, https);
            Err(invalid(
                "same-directory Git merge and replay requires Linux or macOS",
            ))
        }
    }

    /// Advance the attached branch to the exact verified upstream snapshot in
    /// this physical directory, retaining every displaced entry in escrow.
    pub fn advance_git_here(
        project: &Path,
        upstream: &RefName,
        key: &str,
        https: &crate::git::GitHttpsOptions,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::update_git(project, upstream, key, https, false);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, upstream, key, https);
            Err(invalid("same-directory Git update requires Linux or macOS"))
        }
    }

    /// Replay unpublished linear commits onto a verified Git observation in
    /// this physical directory. The previous history and displaced files remain retained.
    pub fn rebase_git_here(
        project: &Path,
        upstream: &RefName,
        key: &str,
        https: &crate::git::GitHttpsOptions,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::update_git(project, upstream, key, https, true);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, upstream, key, https);
            Err(invalid("same-directory Git update requires Linux or macOS"))
        }
    }

    /// Save the first unresolved replay step against a pinned Git observation.
    pub fn prepare_git_rebase(
        project: &Path,
        upstream: &RefName,
        key: &str,
        https: &crate::git::GitHttpsOptions,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::draft_git_rebase(project, upstream, key, https, None);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, upstream, key, https);
            Err(invalid("same-directory Git replay requires Linux or macOS"))
        }
    }

    /// Save a replay conflict above an integration merge at the shared prefix.
    pub fn prepare_git_merge_rebase(
        project: &Path,
        upstream: &RefName,
        author: &str,
        message: &str,
        key: &str,
        https: &crate::git::GitHttpsOptions,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::draft_git_rebase(project, upstream, key, https, Some((author, message)));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, upstream, author, message, key, https);
            Err(invalid("same-directory Git replay requires Linux or macOS"))
        }
    }

    /// Accept one exact saved resolution. Stop at the next conflict or apply
    /// the completed replay here. No upstream contact is needed.
    pub fn continue_git_rebase(
        project: &Path,
        preparation: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::continue_replay(project, preparation, key, DraftKind::GitRebase);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, preparation, key);
            Err(invalid("same-directory Git replay requires Linux or macOS"))
        }
    }

    /// Discard the saved candidate and leave live files as they are.
    pub fn cancel_git_rebase(
        project: &Path,
        preparation: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        Self::cancel_draft(project, preparation, key, DraftKind::GitRebase)
    }

    /// Continue applying exactly the plan whose lease is still pending.
    pub fn resume_switch(project: &Path) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::resume(project);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = project;
            Err(invalid("branch switch requires Linux or macOS"))
        }
    }

    /// Release the lease and keep the old branch selected. Leave every live and
    /// escrow entry as it is, even if some of the file effects already happened.
    pub fn abort_switch(project: &Path) -> Result<String> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::abort(project);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = project;
            Err(invalid("branch switch requires Linux or macOS"))
        }
    }
}

fn check_key(key: &str) -> Result<()> {
    if !key.strip_prefix("local-").is_some_and(|s| {
        s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) {
        return Err(invalid(
            "invalid branch switch key (expected local- plus 32 lowercase hex digits)",
        ));
    }
    Ok(())
}

struct Plan {
    key: String,
    worktree: i64,
    target: BranchName,
    previous: Option<BranchName>,
    from: Selection,
    to: Selection,
    upstream: Option<(RefName, RefValue)>,
    replay: Option<RestackScope>,
    // A verified shared native boundary may project to an earlier Git commit
    // than the observation. Pin that exact projection for offline replay.
    replay_git_base: Option<GitReplayBase>,
    shelf: Option<ShelfPlan>,
    merge_parent: Option<Id>,
    change: Option<ChangeEdit>,
    preparation: Option<String>,
    // The on-disk comparison basis is the original authored root, not the
    // resolved saved source used for the selection CAS and operation receipt.
    live_basis: Id,
    // Worktree root, .avc, physical database, private stage. None of these
    // authorize effects in a restored database or a copied working directory.
    physical: [u8; 64],
    files: Vec<u8>,
}

impl Plan {
    fn checksum(&self) -> Result<blake3::Hash> {
        let mut h = blake3::Hasher::new();
        h.update(b"AVCSWITCH17");
        h.update(self.key.as_bytes());
        h.update(&self.worktree.to_le_bytes());
        for name in [Some(&self.target), self.previous.as_ref()] {
            let raw = name.map_or("", BranchName::as_str).as_bytes();
            h.update(&(raw.len() as u64).to_le_bytes());
            h.update(raw);
        }
        for selected in [self.from, self.to] {
            h.update(&selected.generation.to_le_bytes());
            h.update(&selected.root.to_bytes()?);
            h.update(&switch_revision(selected)?.to_bytes()?);
        }
        if let Some((name, pin)) = &self.upstream {
            h.update(&[1]);
            h.update(&(name.as_str().len() as u64).to_le_bytes());
            h.update(name.as_str().as_bytes());
            h.update(&pin.generation.to_le_bytes());
            h.update(&pin.revision.to_bytes()?);
        } else {
            h.update(&[0]);
        }
        let replay = self.replay.as_ref().map_or(&[][..], RestackScope::bytes);
        h.update(&(replay.len() as u64).to_le_bytes());
        h.update(replay);
        match self.replay_git_base {
            None => h.update(&[0]),
            Some(GitReplayBase::Integration) => h.update(&[2]),
            Some(GitReplayBase::Corridor(oid)) => {
                h.update(&[1]);
                h.update(&oid.to_bytes())
            }
        };
        if let Some(shelf) = &self.shelf {
            h.update(&[1]);
            h.update(&shelf.root().to_bytes()?);
            let source = shelf.source().unwrap_or_default().as_bytes();
            h.update(&(source.len() as u64).to_le_bytes());
            h.update(source);
            if let Some(scope) = shelf.scope() {
                h.update(scope);
            }
        } else {
            h.update(&[0]);
        }
        if let Some(parent) = self.merge_parent {
            h.update(&[1]);
            h.update(&parent.to_bytes()?);
        } else {
            h.update(&[0]);
        }
        let preparation = self.preparation.as_deref().unwrap_or_default();
        h.update(&(preparation.len() as u64).to_le_bytes());
        h.update(preparation.as_bytes());
        if let Some(change) = self.change {
            h.update(&[if change.is_inverse() { 2 } else { 1 }]);
            h.update(&change.revision().to_bytes()?);
        } else {
            h.update(&[0]);
        }
        h.update(&self.live_basis.to_bytes()?);
        h.update(&self.physical);
        h.update(&self.files);
        Ok(h.finalize())
    }

    fn read(connection: &Connection, key: &str) -> Result<(Self, i64)> {
        check_key(key)?;
        let (worktree, target, previous, generation, before, after, physical, files, checksum, state, upstream, upstream_generation, upstream_revision, merge_parent, before_root, preparation, replay, shelf_root, shelf_source, shelf_scope, replay_git_base, change_revision, change_inverse) = connection.query_row(
            "SELECT worktree, target, previous, generation, before_revision, after_revision, physical, files, checksum, state, upstream, upstream_generation, upstream_revision, merge_parent, before_root, preparation, replay_scope, shelf_root, shelf_source, shelf_scope, replay_git_base, change_revision, change_inverse FROM branch_switches WHERE request_key = ?1",
            [key], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, i64>(3)?, row.get::<_, [u8; 33]>(4)?, row.get::<_, [u8; 33]>(5)?, row.get::<_, [u8; 64]>(6)?, row.get::<_, Vec<u8>>(7)?, row.get::<_, [u8; 32]>(8)?, row.get::<_, i64>(9)?, row.get::<_, Option<String>>(10)?, row.get::<_, Option<i64>>(11)?, row.get::<_, Option<[u8; 33]>>(12)?, row.get::<_, Option<[u8; 33]>>(13)?, row.get::<_, [u8; 33]>(14)?, row.get::<_, Option<String>>(15)?, row.get::<_, Option<Vec<u8>>>(16)?, row.get::<_, Option<[u8; 33]>>(17)?, row.get::<_, Option<String>>(18)?, row.get::<_, Option<[u8; 32]>>(19)?, row.get::<_, Option<Vec<u8>>>(20)?, row.get::<_, Option<[u8; 33]>>(21)?, row.get::<_, i64>(22)?)),
        )?;
        let shelf = ShelfPlan::decode(shelf_root, shelf_source, shelf_scope)?;
        let upstream = match (upstream, upstream_generation, upstream_revision) {
            (None, None, None)
                if previous.as_ref() != Some(&target) || before != after || shelf.is_some() =>
            {
                None
            }
            (Some(name), Some(n), Some(pin))
                if n > 0 && previous.as_ref() == Some(&target) && before != after =>
            {
                let matches_origin: bool = connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM operations r JOIN git_origins o ON o.revision = ?4 AND o.commit_oid = r.git_commit WHERE r.ref_name = ?1 AND r.after_ref_generation = ?2 AND r.after_ref_revision = ?3 AND r.kind IN ('track-git', 'refresh-git'))",
                    params![name, n, pin.as_slice(), if replay.is_some() || merge_parent.is_some() { &pin } else { &after }.as_slice()],
                    |row| row.get(0),
                )?;
                if !matches_origin {
                    return Err(invalid("workspace update lost its pinned Git observation"));
                }
                Some((
                    name.parse()?,
                    RefValue {
                        generation: n as u64,
                        revision: Id::from_bytes(&pin)?,
                    },
                ))
            }
            _ => return Err(invalid("invalid workspace move kind")),
        };
        if files.len() > MAX_WITNESS_BYTES || files.len() % FILE_WITNESS != 0 {
            return Err(invalid("invalid switch witness length"));
        }
        let generation =
            u64::try_from(generation).map_err(|_| invalid("negative branch switch generation"))?;
        let before = Id::from_bytes(&before)?;
        let after = Id::from_bytes(&after)?;
        let merge_parent = merge_parent
            .as_ref()
            .map(|raw| Id::from_bytes(raw))
            .transpose()?;
        let after_revision = history::read_revision(connection, after)?;
        let live_basis = history::read_revision(connection, before)?.root;
        let before_root = Id::from_bytes(&before_root)?;
        let replay = replay
            .map(|bytes| {
                if bytes.len() > restack::MAX_WORKSPACE_SCOPE {
                    return Err(invalid("workspace replay scope exceeds its limit"));
                }
                RestackScope::decode(bytes)
            })
            .transpose()?;
        let plan = Self {
            key: key.to_owned(),
            worktree,
            target: target.parse()?,
            previous: previous.map(|name| name.parse()).transpose()?,
            from: Selection {
                generation,
                revision: Some(before),
                root: before_root,
            },
            to: Selection {
                generation: generation
                    .checked_add(1)
                    .ok_or(Error::Limit("generation"))?,
                revision: Some(after),
                root: after_revision.root,
            },
            upstream,
            replay,
            replay_git_base: replay_git_base
                .as_deref()
                .map(GitReplayBase::decode)
                .transpose()?,
            shelf,
            merge_parent,
            change: match (change_revision.as_ref(), change_inverse) {
                (Some(raw), 0) => Some(ChangeEdit::Pick(Id::from_bytes(raw)?)),
                (Some(raw), 1) => Some(ChangeEdit::Revert(Id::from_bytes(raw)?)),
                (None, 0) => None,
                _ => return Err(invalid("invalid workspace change direction")),
            },
            preparation,
            live_basis,
            physical,
            files,
        };
        if plan.checksum()?.as_bytes() != &checksum {
            return Err(invalid("branch switch plan checksum mismatch"));
        }
        if let Some(key) = &plan.preparation {
            plan.verify_draft(connection, &read_preparation(connection, worktree, key)?)?;
        } else if plan.from.root != plan.live_basis {
            return Err(invalid(
                "workspace move has a different saved and authored basis",
            ));
        }
        plan.verify_merge(connection, &after_revision)?;
        plan.verify_replay(connection)?;
        plan.verify_shelf(connection)?;
        plan.verify_change(connection)?;
        Ok((plan, state))
    }

    fn verify_merge(&self, connection: &Connection, after: &crate::Revision) -> Result<()> {
        let Some(parent) = self.merge_parent else {
            return Ok(());
        };
        let before = switch_revision(self.from)?;
        if self.switches_attachment()
            || parent == before
            || self.from.revision == self.to.revision
            || after.parents != [before, parent]
            || after.git_origin.is_some()
        {
            return Err(invalid(
                "workspace merge does not match its ordered parents",
            ));
        }
        if let Some((_, pin)) = &self.upstream
            && (pin.revision != parent
                || self.preparation.is_some()
                || history::read_revision(connection, parent)?.root != self.to.root)
        {
            return Err(invalid(
                "workspace Git merge must keep the exact observed source",
            ));
        }
        Ok(())
    }

    fn verify_draft(&self, connection: &Connection, draft: &SelectionReceipt) -> Result<()> {
        let mut resolution = self.to.root;
        let matches = match &draft.operation {
            Operation::MergePrepare { name, parent, .. } => {
                name == &self.target && Some(*parent) == self.merge_parent
            }
            Operation::PickPrepare { name, picked } => {
                name == &self.target && Some(ChangeEdit::Pick(*picked)) == self.change
            }
            Operation::RevertPrepare { name, reverted } => {
                name == &self.target && Some(ChangeEdit::Revert(*reverted)) == self.change
            }
            Operation::ReplayPrepare { name, draft } => {
                resolution = self.from.root; // verify_replay checks the resolved step after its objects are installed.
                name == &self.target
                    && self.replay.is_some()
                    && match (&draft.git, &self.upstream) {
                        (Some(git), Some((name, pin))) => {
                            *name == git.upstream
                                && *pin == git.observed
                                && self.replay_git_base == git.basis
                        }
                        (None, None) => self.replay_git_base.is_none(),
                        _ => false,
                    }
            }
            Operation::ShelfPrepare { name, source } => match &self.shelf {
                Some(ShelfPlan::Apply {
                    source: saved,
                    root,
                }) if saved == source => {
                    resolution = *root;
                    name == &self.target
                }
                _ => false,
            },
            _ => false,
        };
        if !matches
            || draft.before.revision != self.from.revision
            || draft_basis(connection, draft)? != self.live_basis
            || draft.after.generation > self.from.generation
            || self.from.root != resolution
        {
            return Err(invalid("workspace move does not match its preparation"));
        }
        Ok(())
    }

    fn verify_change(&self, connection: &Connection) -> Result<()> {
        let Some(change) = self.change else {
            return Ok(());
        };
        if self.upstream.is_some()
            || self.merge_parent.is_some()
            || self.replay.is_some()
            || self.shelf.is_some()
            || self.switches_attachment()
            || self.live_basis == self.to.root
        {
            return Err(invalid("invalid workspace single-change scope"));
        }
        let head = switch_revision(self.from)?;
        let (_, original) = change.endpoints(connection, head)?;
        let authored = history::read_revision(connection, switch_revision(self.to)?)?;
        if authored.parents != [head]
            || authored.change == original.change
            || authored.git_origin.is_some()
            || authored.root != self.to.root
        {
            return Err(invalid(
                "workspace change does not match its authored revision",
            ));
        }
        Ok(())
    }

    fn verify_replay(&self, connection: &Connection) -> Result<()> {
        let Some(scope) = &self.replay else {
            if self.replay_git_base.is_some() {
                return Err(invalid("Git replay base without a replay"));
            }
            return Ok(());
        };
        if scope.base() == scope.onto()
            || scope.bytes().len() > restack::MAX_WORKSPACE_SCOPE
            || scope
                .rewrites()
                .iter()
                .any(|pair| pair.before == pair.after)
            || self.switches_attachment()
            || (self.preparation.is_none() && self.from.root != self.live_basis)
            || self.merge_parent.is_some()
            || self.change.is_some()
            || self.shelf.is_some()
        {
            return Err(invalid("invalid workspace replay scope"));
        }
        scope.check_endpoints(self.from, self.to)?;
        if let Some((_, pin)) = &self.upstream {
            git_update::verify_replay_observation(
                connection,
                scope.base(),
                scope.onto(),
                pin.revision,
                self.replay_git_base,
            )?;
        } else if self.replay_git_base.is_some() {
            return Err(invalid("native replay cannot claim a Git observation"));
        }
        restack::verify_replay_lineage(connection, scope, self.to.root)?;
        if let Some(key) = &self.preparation {
            let prepared = read_preparation(connection, self.worktree, key)?;
            self.verify_draft(connection, &prepared)?;
            let Operation::ReplayPrepare { draft, .. } = prepared.operation else {
                return Err(invalid("workspace replay requires a replay preparation"));
            };
            draft.checkpoint.verify_continuation(
                connection,
                scope.base(),
                scope.onto(),
                scope.rewrites(),
                self.from.root,
            )?;
        }
        Ok(())
    }

    fn verify_shelf(&self, connection: &Connection) -> Result<()> {
        let Some(plan) = &self.shelf else {
            return Ok(());
        };
        let source_matches = match self.preparation {
            Some(_) => plan.source().is_some() && self.from.root == plan.root(),
            None => self.from.root == self.live_basis,
        };
        if self.switches_attachment()
            || self.from.revision != self.to.revision
            || self.to.root != self.live_basis
            || !source_matches
            || self.merge_parent.is_some()
            || self.upstream.is_some()
            || self.replay.is_some()
            || plan.root() == self.live_basis
            || !matches!(
                plan.root().kind,
                crate::MAP_LEAF_KIND | crate::MAP_BRANCH_KIND
            )
            || self.files.is_empty()
        {
            return Err(invalid("invalid shelf workspace plan"));
        }
        if let Some(key) = plan.source() {
            let (source, base_root) = shelf::read_shelf(connection, key)?;
            if source.state == ShelfState::Pending {
                return Err(invalid("shelf application refers to an unfinished save"));
            }
            if Some(source.base) == self.from.revision
                && (base_root != self.from.root || source.root != plan.root())
            {
                return Err(invalid("shelf plan does not match its original snapshot"));
            }
            // For a descendant, admission verifies ancestry and computes the
            // candidate before reserving the paths. Resume uses the exact
            // checksummed root rather than recomposing against later state.
        }
        Ok(())
    }

    fn live_roots(&self) -> [Id; 2] {
        self.shelf
            .as_ref()
            .map_or([self.live_basis, self.to.root], |shelf| {
                shelf.file_roots(self.live_basis)
            })
    }

    fn switches_attachment(&self) -> bool {
        self.previous.as_ref() != Some(&self.target)
    }

    fn operation(&self) -> Operation {
        if let Some(shelf) = &self.shelf {
            return match shelf {
                ShelfPlan::Save { root, scope } => Operation::ShelfSave {
                    branch: self.target.clone(),
                    root: *root,
                    scope: *scope,
                },
                ShelfPlan::Apply { source, .. } => Operation::ShelfApply {
                    branch: self.target.clone(),
                    source: source.clone(),
                    preparation: self.preparation.clone(),
                },
            };
        }
        match &self.upstream {
            Some((name, pin)) if let Some(scope) = &self.replay => Operation::GitRebaseHere {
                branch: self.target.clone(),
                upstream: name.clone(),
                generation: pin.generation,
                preparation: self.preparation.clone(),
                merge_parent: (self.replay_git_base == Some(GitReplayBase::Integration))
                    .then_some(pin.revision),
                replay: Box::new(GitUpdateReplay {
                    base: scope.base(),
                    onto: scope.onto(),
                    rewrites: scope.rewrites().to_vec(),
                }),
            },
            Some((name, pin)) if let Some(parent) = self.merge_parent => Operation::GitMergeHere {
                branch: self.target.clone(),
                upstream: name.clone(),
                generation: pin.generation,
                parent,
            },
            Some((name, pin)) => Operation::GitAdvanceHere {
                branch: self.target.clone(),
                upstream: name.clone(),
                generation: pin.generation,
            },
            None if let Some(scope) = &self.replay => Operation::RestackHere {
                branch: self.target.clone(),
                base: scope.base(),
                onto: scope.onto(),
                rewrites: scope.rewrites().to_vec(),
                preparation: self.preparation.clone(),
            },
            None if self.switches_attachment() => Operation::BranchSwitch {
                name: self.target.clone(),
            },
            None if let Some(parent) = self.merge_parent => Operation::BranchMerge {
                name: self.target.clone(),
                parent,
                preparation: self.preparation.clone(),
            },
            None if let Some(change) = self.change => {
                change.operation(self.target.clone(), self.preparation.clone())
            }
            None => Operation::BranchAdvance {
                name: self.target.clone(),
            },
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ChangeEdit {
    Pick(Id),
    Revert(Id),
}

impl ChangeEdit {
    fn revision(self) -> Id {
        match self {
            Self::Pick(id) | Self::Revert(id) => id,
        }
    }

    fn is_inverse(self) -> bool {
        matches!(self, Self::Revert(_))
    }

    fn operation(self, name: BranchName, preparation: Option<String>) -> Operation {
        match self {
            Self::Pick(picked) => Operation::BranchPick {
                name,
                picked,
                preparation,
            },
            Self::Revert(reverted) => Operation::BranchRevert {
                name,
                reverted,
                preparation,
            },
        }
    }

    pub(super) fn preparation(self, name: BranchName) -> Operation {
        match self {
            Self::Pick(picked) => Operation::PickPrepare { name, picked },
            Self::Revert(reverted) => Operation::RevertPrepare { name, reverted },
        }
    }

    pub(super) fn endpoints(
        self,
        connection: &Connection,
        head: Id,
    ) -> Result<(Id, crate::Revision)> {
        let revision = self.revision();
        if self.is_inverse() && !history::owns_revision(connection, head, revision)? {
            return Err(invalid(
                "revert target is not in the branch's native ancestry",
            ));
        }
        single_parent_change(connection, revision, self.is_inverse())
    }
}

fn single_parent_change(
    connection: &Connection,
    picked: Id,
    inverse: bool,
) -> Result<(Id, crate::Revision)> {
    let changed = history::read_revision(connection, picked)?;
    if let [parent] = changed.parents.as_slice()
        && changed.git_origin.is_none()
    {
        let base = history::read_revision(connection, *parent)?;
        if base.root == changed.root {
            return Err(invalid("the requested revision did not change the source"));
        }
        return Ok((base.root, changed));
    }
    Err(invalid(if inverse {
        "revert requires a native change with exactly one parent"
    } else {
        "cherry-pick requires a native change with exactly one parent"
    }))
}

fn switch_revision(selected: Selection) -> Result<Id> {
    selected
        .revision
        .ok_or_else(|| invalid("commit before switching branches"))
}

pub(super) fn read_receipt(
    connection: &Connection,
    key: &str,
    owner: Option<i64>,
    name: &BranchName,
    before: Selection,
    after: Selection,
) -> Result<Operation> {
    let (plan, state) = Plan::read(connection, key)?;
    if state != 1
        || Some(plan.worktree) != owner
        || plan.from != before
        || plan.to != after
        || &plan.target != name
    {
        return Err(invalid("branch switch receipt does not match its plan"));
    }
    Ok(plan.operation())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
