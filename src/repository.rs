//! Experimental local storage and authored history, using SQLite WAL/FULL.
//!
//! SQLite WAL/FULL owns canonical payloads, selection and the immutable journal.
//! Each selection or independent named-reference transition commits with its ACK.
//! Compression, extents, large-object streaming, deletion and GC are deferred.
//! Closure materialization and transfers buffer bounded data. Read-only
//! revision verification retains graph context, not the historical payloads.
//! No leases are needed while retained object rows are never removed or changed.
//!
//! Requires a trusted administration directory and a local filesystem honoring
//! SQLite locking, file sync and directory sync. AVC-owned sync failures are
//! fatal; SQLite may internally fall back from macOS F_FULLFSYNC to fsync.
//! OS/device power-loss behavior and hostile directory replacement
//! have not been qualified. macOS uses F_FULLFSYNC as well as SQLite fullfsync.
//!
//! Object-only export v1 is `AVCEXP01`, a 33-byte typed root, a little-endian
//! u64 record count, then sorted records `(typed ID[33], length u64 LE, payload)`.
//! `AVCEND01` and a 32-byte BLAKE3 digest of every preceding byte complete the
//! stream; EOF is mandatory. This is not a backup of mutable repository state.

use crate::{
    Entry, Id, Node, Object, Revision,
    engine::{Engine, Limits},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

pub type Result<T> = std::result::Result<T, Error>;

/// Physical implementation limits, not canonical format restrictions.
/// Non-blob objects, and objects in existing portable stream formats.
pub const MAX_OBJECT_BYTES: usize = 16 * 1024 * 1024;
/// Physical payload limit for Blob objects in this build's SQLite schema.
/// Existing portable native streams use `MAX_OBJECT_BYTES`.
pub const MAX_BLOB_BYTES: usize = if cfg!(feature = "experimental-large-blobs") {
    32 * 1024 * 1024
} else {
    MAX_OBJECT_BYTES
};
pub const MAX_CLOSURE_BYTES: usize = 256 * 1024 * 1024;
/// Canonical owning payload budget for a source checked without buffering blobs.
pub const MAX_SOURCE_BYTES: usize = if cfg!(feature = "experimental-large-blobs") {
    512 * 1024 * 1024
} else {
    MAX_CLOSURE_BYTES
};
pub(crate) const MAX_SOURCE_METADATA_BYTES: usize = MAX_CLOSURE_BYTES;
pub const MAX_OBJECTS: usize = 100_000;
const MAX_REQUEST_BYTES: usize = 1024;
const APPLICATION_ID: i64 = 0x41564331;
// Native peer receipts do not change the portable history framing.
#[cfg(not(feature = "experimental-large-blobs"))]
const SCHEMA_VERSION: i64 = 68;
// Older recovery cannot verify the larger sources of a pending move.
#[cfg(feature = "experimental-large-blobs")]
const SCHEMA_VERSION: i64 = 73;
const PRIMARY_WORKTREE: i64 = 1;

mod backup;
mod branch;
pub use branch::{
    BranchAction, BranchInfo, BranchLocation, BranchName, BranchNameChange, BranchNameReceipt,
};
mod branch_switch;
pub use branch_switch::{
    BranchAdvanceBasis, GitPullObservation, ShelfEntry, ShelfState, WorkspaceMovePath,
    WorkspaceMoveReport, WorkspacePathState,
};
mod capture;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod fresh_project;
mod worktree;
pub use capture::{
    CaptureScope, CapturedSource, LiveComparison, LiveStatus, StatusInspection, StatusReport,
    WorktreeStatus,
};
use worktree::OpenTarget;
mod git_binding;
pub use git_binding::GitBranchUpstream;
mod git_bridge;
pub use git_bridge::GitOrigin;
mod git_push;
pub use git_push::{GitPushObservation, GitPushReceipt, GitPushRequest, GitPushResult};
mod git_update;
pub use git_update::{
    GitBranchUpdate, GitContainment, GitReplayBase, GitUpdateMode, GitUpdateReplay,
};
mod history;
pub use history::{BlameFile, BlameLine, LineOrigin, SelectionOperation};
mod hunk_commit;
pub use hunk_commit::HunkSelection;
mod merge_base;
pub use merge_base::MergeBase;
mod observed_payloads;
mod origin_scope;
use origin_scope::OriginScope;
mod rebase;
mod replay_draft;
mod restack;
mod review;
pub use review::{RetainedReview, ReviewSource, ScopedLiveReview};
mod restack_scope;
#[cfg(unix)]
mod retained_materialize;
pub use replay_draft::{ReplayDraft, ReplayGitPin};
pub use restack::ReplayCheckpoint;
mod revert;
mod source_edit;
mod source_inventory;
mod source_merge;
pub use source_edit::{SourceEdit, SourceInputKind, SourceResolution};
mod source_view;
pub use source_view::{InspectedSource, SourceAt};
mod staged_objects;
use restack_scope::RestackScope;
pub use restack_scope::RevisionRewrite;
use staged_objects::StagedObjects;
mod references;
pub use references::{
    NamedRef, RefAbsenceProof, RefComparison, RefFileProof, RefName, RefOperation, RefReceipt,
    RefState, RefValue, TrackedGit,
};
mod transfer;
pub use transfer::{FileReplacement, ForkPoint, SavedFileProposal};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use transfer::{
    NativeFetchTarget, NativePeerBinding, NativePublication, NativeRefPage, PullHistory, TlsPeer,
    serve_native,
};

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    Source(crate::Error),
    Materialize(crate::materialize::Error),
    AlreadyExists(PathBuf),
    WorktreeAttach {
        path: PathBuf,
        error: Box<Error>,
    },
    Invalid(String),
    Limit(&'static str),
    Stale {
        expected: u64,
        actual: u64,
    },
    StaleReference {
        name: RefName,
        expected: u64,
        actual: u64,
    },
    ReferenceRetired(RefName),
    NotFastForward,
    NotGitUpstream(RefName),
    GitUpstreamRequiresFetch(RefName),
    StaleGitTip {
        expected: crate::git::GitOid,
        actual: crate::git::GitOid,
    },
    GitObjectUnavailable {
        oid: crate::git::GitOid,
        kind: crate::git::GitObjectKind,
        availability: crate::git::GitUnavailable,
    },
    GitPathNotFound {
        tree: crate::git::GitOid,
        name: Vec<u8>,
    },
    StaleGitBinding {
        expected: crate::git::GitBinding,
        actual: crate::git::GitBinding,
    },
    RequestKeyReuse(String),
    NotEmpty,
    SavedChangesPending,
    NoCommitsYet,
    GitReviewBoundary(Id),
    RecoveryRequired,
    SwitchPending,
    RestorePending,
    DurabilityPending,
    PublicationBusy,
    MissingObject(Id),
    NoMergeBase,
    AmbiguousMergeBase(Vec<Id>),
    IncompleteMergeAncestry(Id),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Sqlite(e) => e.fmt(f),
            Self::Source(e) => e.fmt(f),
            Self::Materialize(e) => e.fmt(f),
            Self::AlreadyExists(p) => write!(f, "repository path already exists: {}", p.display()),
            Self::WorktreeAttach { path, error } => write!(
                f,
                "created worktree at {path:?}, but branch attachment was not acknowledged: {error}; inspect that worktree with status"
            ),
            Self::Invalid(s) => write!(f, "invalid repository data: {s}"),
            Self::SavedChangesPending => f.write_str("saved changes are pending"),
            Self::NoCommitsYet => f.write_str("no commits yet"),
            Self::GitReviewBoundary(id) => write!(f, "{id} is a Git import boundary with no retained native parent; review its patch in the original Git repository"),
            Self::SwitchPending => f.write_str("workspace changes are incomplete; run `avc recover workspace` in that worktree before resuming or stopping"),
            Self::RestorePending => f.write_str("file restore pending; use avc --experimental restore --resume or restore --abort in that worktree"),
            Self::Limit(s) => write!(f, "repository resource limit: {s}"),
            Self::Stale { expected, actual } => {
                write!(f, "stale selection: expected {expected}, actual {actual}")
            }
            Self::StaleReference {
                name,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "stale reference {}: expected {expected}, actual {actual}",
                    name.as_str().escape_debug()
                )
            }
            Self::ReferenceRetired(name) => write!(f, "reference {} is retired; reopen it explicitly", name.as_str().escape_debug()),
            Self::NotFastForward => f.write_str("not a fast-forward: the requested revision does not descend from the current branch tip"),
            Self::NotGitUpstream(name) => {
                write!(f, "not a Git upstream: {}", name.as_str().escape_debug())
            }
            Self::GitUpstreamRequiresFetch(name) => {
                write!(
                    f,
                    "Git upstream {} can only advance with git fetch --upstream",
                    name.as_str().escape_debug()
                )
            }
            Self::StaleGitTip { expected, actual } => {
                write!(
                    f,
                    "stale Git branch tip: expected {expected}, fetched {actual}"
                )
            }
            Self::GitObjectUnavailable {
                oid,
                kind,
                availability,
            } => {
                let state = match availability {
                    crate::git::GitUnavailable::Promised => "promised but unavailable offline",
                    crate::git::GitUnavailable::Unclassified => {
                        "unavailable offline (no promise established)"
                    }
                };
                write!(
                    f,
                    "foreign Git {} {oid} is {state}; no hydration attempted",
                    kind.name()
                )
            }
            Self::GitPathNotFound { tree, name } => {
                write!(
                    f,
                    "Git path component not found in tree {tree}: {}",
                    name.escape_ascii()
                )
            }
            Self::StaleGitBinding { expected, actual } => {
                write!(
                    f,
                    "stale Git path binding: expected {expected}, actual {actual}"
                )
            }
            Self::RequestKeyReuse(key) => {
                write!(
                    f,
                    "request key reused with a different identity: {}",
                    key.escape_debug()
                )
            }
            Self::NotEmpty => f.write_str("import requires an untouched initialized repository"),
            Self::RecoveryRequired => {
                f.write_str("unfinished SQLite transaction: drop this repository handle and reopen")
            }
            Self::DurabilityPending => f.write_str(
                "WAL durability checkpoint incomplete: retry after active readers/writers release",
            ),
            Self::PublicationBusy => f.write_str(
                "publication contention: retry the same proposal, lease and request key",
            ),
            Self::MissingObject(id) => write!(f, "missing retained object {id}"),
            Self::NoMergeBase => f.write_str("no common revision; no merge base was inferred"),
            Self::AmbiguousMergeBase(candidates) => {
                write!(
                    f,
                    "ambiguous merge base ({} best common revisions):",
                    candidates.len()
                )?;
                for candidate in candidates.iter().take(4) {
                    write!(f, " {candidate}")?;
                }
                if candidates.len() > 4 {
                    f.write_str(" ...")?;
                }
                f.write_str("; choose an explicit source base to compose")
            }
            Self::IncompleteMergeAncestry(anchor) => {
                write!(
                    f,
                    "merge ancestry incomplete at Git import anchor {anchor}; no merge base was inferred"
                )
            }
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Sqlite(e) => Some(e),
            Self::Source(e) => Some(e),
            Self::Materialize(e) => Some(e),
            _ => None,
        }
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}
impl From<crate::Error> for Error {
    fn from(e: crate::Error) -> Self {
        Self::Source(e)
    }
}
fn invalid(s: &str) -> Error {
    Error::Invalid(s.to_owned())
}
pub(crate) fn limits() -> Limits {
    Limits {
        objects: MAX_OBJECTS,
        bindings: 1_000_000,
        bytes: MAX_CLOSURE_BYTES,
    }
}

pub(crate) fn source_limits() -> Limits {
    Limits {
        bytes: MAX_SOURCE_BYTES,
        ..limits()
    }
}

/// The selected source and last authored revision share one CAS generation.
/// Source edits preserve the revision; initialization authors no revision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Selection {
    pub root: Id,
    pub generation: u64,
    pub revision: Option<Id>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Operation {
    Source,
    Capture {
        scope: CaptureScope,
    },
    Commit,
    CommitWorktree {
        scope: CaptureScope,
    },
    CommitHunks {
        scope: HunkSelection,
    },
    MergeCommit {
        parent: Id,
    },
    Amend,
    Rebase {
        onto: Id,
    },
    RevertSource {
        target: Id,
    },
    Restack {
        base: Id,
        onto: Id,
        rewrites: Vec<RevisionRewrite>,
    },
    Select {
        revision: Id,
    },
    Branch {
        action: BranchAction,
        name: BranchName,
    },
    BranchSwitch {
        name: BranchName,
    },
    BranchAdvance {
        name: BranchName,
    },
    BranchPick {
        name: BranchName,
        picked: Id,
        preparation: Option<String>,
    },
    BranchRevert {
        name: BranchName,
        reverted: Id,
        preparation: Option<String>,
    },
    RevertPrepare {
        name: BranchName,
        reverted: Id,
    },
    RevertCancel {
        preparation: String,
    },
    PickPrepare {
        name: BranchName,
        picked: Id,
    },
    PickCancel {
        preparation: String,
    },
    BranchMerge {
        name: BranchName,
        parent: Id,
        preparation: Option<String>,
    },
    MergePrepare {
        name: BranchName,
        base: Id,
        parent: Id,
    },
    MergeCancel {
        preparation: String,
    },
    GitAdvanceHere {
        branch: BranchName,
        upstream: RefName,
        generation: u64,
    },
    GitMergeHere {
        branch: BranchName,
        upstream: RefName,
        generation: u64,
        parent: Id,
    },
    GitRebaseHere {
        branch: BranchName,
        upstream: RefName,
        generation: u64,
        replay: Box<GitUpdateReplay>,
        merge_parent: Option<Id>,
        preparation: Option<String>,
    },
    ReplayPrepare {
        name: BranchName,
        draft: Box<ReplayDraft>,
    },
    ReplayCancel {
        preparation: String,
        git: bool,
    },
    RestackHere {
        branch: BranchName,
        base: Id,
        onto: Id,
        rewrites: Vec<RevisionRewrite>,
        preparation: Option<String>,
    },
    GitBranchUpdate(GitBranchUpdate),
    ShelfSave {
        branch: BranchName,
        root: Id,
        scope: [u8; 32],
    },
    ShelfApply {
        branch: BranchName,
        source: String,
        preparation: Option<String>,
    },
    ShelfPrepare {
        name: BranchName,
        source: String,
    },
    ShelfCancel {
        preparation: String,
    },
    ImportHistory,
    ImportGit {
        commit: crate::git::GitOid,
    },
    Undo {
        target: String,
    },
}
impl Operation {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Capture { .. } => "capture",
            Self::Commit => "commit",
            Self::CommitWorktree { .. } => "commit-worktree",
            Self::CommitHunks { .. } => "commit-hunks",
            Self::MergeCommit { .. } => "merge-commit",
            Self::Amend => "amend",
            Self::Rebase { .. } => "rebase",
            Self::RevertSource { .. } => "revert-source",
            Self::Restack { .. } => "restack",
            Self::Select { .. } => "select",
            Self::Branch { action, .. } => action.journal_kind(),
            Self::BranchSwitch { .. } => "branch-switch",
            Self::BranchAdvance { .. } => "branch-advance",
            Self::BranchMerge { .. } => "branch-merge",
            Self::BranchPick { .. } => "branch-pick",
            Self::BranchRevert { .. } => "branch-revert",
            Self::MergePrepare { .. } => "merge-prepare",
            Self::PickPrepare { .. } => "pick-prepare",
            Self::PickCancel { .. } => "pick-cancel",
            Self::RevertPrepare { .. } => "revert-prepare",
            Self::RevertCancel { .. } => "revert-cancel",
            Self::MergeCancel { .. } => "merge-cancel",
            Self::GitAdvanceHere { .. } => "git-advance-here",
            Self::GitMergeHere { .. } => "git-merge-here",
            Self::GitRebaseHere { .. } => "git-rebase-here",
            Self::ReplayPrepare { draft, .. } if draft.git.is_some() => "git-rebase-prepare",
            Self::ReplayPrepare { .. } => "restack-prepare",
            Self::ReplayCancel { git: true, .. } => "git-rebase-cancel",
            Self::ReplayCancel { .. } => "restack-cancel",
            Self::RestackHere { .. } => "restack-here",
            Self::ShelfSave { .. } => "shelf-save",
            Self::ShelfApply { .. } => "shelf-apply",
            Self::ShelfPrepare { .. } => "shelf-prepare",
            Self::ShelfCancel { .. } => "shelf-cancel",
            Self::GitBranchUpdate(update) => {
                if update.arrival {
                    "git-update-arrive"
                } else {
                    "git-update-depart"
                }
            }
            Self::ImportHistory => "import-history",
            Self::ImportGit { .. } => "import-git",
            Self::Undo { .. } => "undo",
        }
    }
    fn capture_scope(&self) -> Option<Vec<u8>> {
        match self {
            Self::Capture { scope } | Self::CommitWorktree { scope } => Some(scope.encode()),
            _ => None,
        }
    }
    fn git_commit(&self) -> Option<crate::git::GitOid> {
        match self {
            Self::ImportGit { commit } => Some(*commit),
            _ => None,
        }
    }
    fn target_revision(&self) -> Option<Id> {
        match self {
            Self::Rebase { onto } => Some(*onto),
            Self::RevertSource { target } => Some(*target),
            Self::MergePrepare { base, .. } => Some(*base),
            Self::PickPrepare { picked, .. } => Some(*picked),
            Self::RevertPrepare { reverted, .. } => Some(*reverted),
            _ => None,
        }
    }
    fn merge_parent(&self) -> Option<Id> {
        match self {
            Self::MergeCommit { parent } | Self::MergePrepare { parent, .. } => Some(*parent),
            _ => None,
        }
    }
    fn branch_name(&self) -> Option<&str> {
        match self {
            Self::Branch { name, .. }
            | Self::MergePrepare { name, .. }
            | Self::PickPrepare { name, .. }
            | Self::RevertPrepare { name, .. }
            | Self::ShelfPrepare { name, .. }
            | Self::ReplayPrepare { name, .. } => Some(name.as_str()),
            _ => None,
        }
    }
    fn undo_target(&self) -> Option<&str> {
        match self {
            Self::Undo { target } => Some(target),
            Self::MergeCancel { preparation }
            | Self::PickCancel { preparation }
            | Self::RevertCancel { preparation }
            | Self::ShelfCancel { preparation }
            | Self::ReplayCancel { preparation, .. } => Some(preparation),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Authoring {
    Commit,
    Merge { parent: Id },
    Amend,
}
impl Authoring {
    fn operation(self) -> Operation {
        match self {
            Self::Commit => Operation::Commit,
            Self::Merge { parent } => Operation::MergeCommit { parent },
            Self::Amend => Operation::Amend,
        }
    }
}

#[derive(Clone, Copy)]
enum Mutation<'a> {
    Capture {
        root: Id,
        scope: &'a CaptureScope,
        witnesses: &'a [u8],
    },
    Source {
        root: Id,
        empty_only: bool,
    },
    Author {
        author: &'a str,
        message: &'a str,
        kind: Authoring,
    },
    CommitWorktree {
        root: Id,
        scope: &'a CaptureScope,
        witnesses: &'a [u8],
        author: &'a str,
        message: &'a str,
    },
    CommitHunks {
        root: Id,
        scope: &'a HunkSelection,
        author: &'a str,
        message: &'a str,
    },
    ImportHistory {
        root: Id,
        revision: Option<Id>,
        scope: &'a OriginScope,
    },
    ImportGit {
        root: Id,
        origin: &'a GitOrigin,
    },
    Undo {
        target: &'a str,
    },
    Select {
        revision: Id,
    },
    Branch {
        action: BranchAction,
        name: &'a BranchName,
        lost: bool,
    },
    MergePrepare {
        name: &'a BranchName,
        base: Id,
        parent: Id,
        root: Id,
    },
    ChangePrepare {
        name: &'a BranchName,
        edit: branch_switch::ChangeEdit,
        root: Id,
    },
    ShelfPrepare {
        name: &'a BranchName,
        source: &'a str,
        root: Id,
    },
    ReplayPrepare {
        name: &'a BranchName,
        draft: &'a ReplayDraft,
        root: Id,
    },
    CancelDraft {
        preparation: &'a str,
        kind: branch_switch::DraftKind,
    },
    Rebase {
        onto: Id,
        root: Id,
        revision: Id,
    },
    RevertSource {
        root: Id,
        target: Id,
    },
    Restack {
        root: Id,
        revision: Id,
        scope: &'a RestackScope,
    },
}
impl Mutation<'_> {
    fn operation(self) -> Operation {
        match self {
            Self::Source { .. } => Operation::Source,
            Self::Capture { scope, .. } => Operation::Capture {
                scope: scope.clone(),
            },
            Self::Author { kind, .. } => kind.operation(),
            Self::CommitWorktree { scope, .. } => Operation::CommitWorktree {
                scope: scope.clone(),
            },
            Self::CommitHunks { scope, .. } => Operation::CommitHunks {
                scope: scope.clone(),
            },
            Self::ImportHistory { .. } => Operation::ImportHistory,
            Self::ImportGit { origin, .. } => Operation::ImportGit {
                commit: origin.commit,
            },
            Self::Rebase { onto, .. } => Operation::Rebase { onto },
            Self::RevertSource { target, .. } => Operation::RevertSource { target },
            Self::Restack { scope, .. } => scope.operation(),
            Self::Select { revision } => Operation::Select { revision },
            Self::Branch { action, name, .. } => Operation::Branch {
                action,
                name: name.clone(),
            },
            Self::Undo { target } => Operation::Undo {
                target: target.to_owned(),
            },
            Self::MergePrepare {
                name, base, parent, ..
            } => Operation::MergePrepare {
                name: name.clone(),
                base,
                parent,
            },
            Self::ChangePrepare { name, edit, .. } => edit.preparation(name.clone()),
            Self::ShelfPrepare { name, source, .. } => Operation::ShelfPrepare {
                name: name.clone(),
                source: source.to_owned(),
            },
            Self::ReplayPrepare { name, draft, .. } => Operation::ReplayPrepare {
                name: name.clone(),
                draft: Box::new(draft.clone()),
            },
            Self::CancelDraft { preparation, kind } => kind.cancellation(preparation),
        }
    }
}

/// Immutable private retention of both selections. Not exported by `export`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectionReceipt {
    pub request_key: String,
    pub operation: Operation,
    pub before: Selection,
    pub after: Selection,
}

/// Retained outcome or external-effect intent from the shared request-key namespace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Receipt {
    Selection(SelectionReceipt),
    Ref(RefReceipt),
    GitPush(GitPushReceipt),
}

pub struct Repository {
    connection: Connection,
    worktree: i64,
}

impl Repository {
    /// Exclusively creates `.avc`; refuses any existing entry, including dangling
    /// symlinks. On a later initialization error the partial directory is left
    /// intact for inspection, never silently removed or reinitialized.
    pub fn init(project_dir: &Path) -> Result<Self> {
        let directory = project_dir.join(".avc");
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(Error::AlreadyExists(directory));
            }
            Err(e) => return Err(e.into()),
        }
        let mut connection = Connection::open_with_flags(
            directory.join("store.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )?;
        configure(&connection, true)?;
        let mut engine = Engine::new();
        let root = engine.empty()?;
        let payload = engine.object(root)?.encode()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(&objects_schema())?;
        tx.execute_batch(&schema())?;
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.execute("INSERT INTO repository VALUES (1, randomblob(16))", [])?;
        tx.execute(
            "INSERT INTO objects VALUES (?1, ?2, ?3)",
            params![root.to_bytes()?.as_slice(), payload.len() as i64, payload],
        )?;
        tx.execute(
            "INSERT INTO worktrees (worktree) VALUES (?1)",
            [PRIMARY_WORKTREE],
        )?;
        tx.execute(
            "INSERT INTO selection VALUES (?1, ?2, 0, NULL)",
            params![PRIMARY_WORKTREE, root.to_bytes()?.as_slice()],
        )?;
        tx.commit()?;
        sync_repository_installation(&directory, project_dir)?;
        durability_fence(&connection)?;
        Ok(Self {
            connection,
            worktree: PRIMARY_WORKTREE,
        })
    }

    /// Opens only a recognized existing database; never creates a missing DB.
    pub fn open(project_dir: &Path) -> Result<Self> {
        Self::open_target(OpenTarget::resolve(project_dir)?)
    }

    fn open_target(target: OpenTarget) -> Result<Self> {
        let connection = open_existing(&target.primary, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        configure_bounds(&connection)?;
        require_live_format(&connection)?;
        let worktree = target.worktree(&connection)?;
        configure(&connection, false)?;
        let repo = Self {
            connection,
            worktree,
        };
        repo.status()?;
        // A creator can fail or die after schema commit but before directory
        // installation is synced. Every opener completes that idempotent phase
        // before returning a handle that could acknowledge a new root.
        sync_repository_installation(&target.primary.join(".avc"), &target.primary)?;
        target.sync_link_installation()?;
        durability_fence(&repo.connection)?;
        Ok(repo)
    }

    fn open_for_inspection(project: &Path) -> Result<Self> {
        let target = OpenTarget::resolve(project)?;
        let connection = open_existing(&target.primary, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure_bounds(&connection)?;
        require_live_format(&connection)?;
        let worktree = target.worktree(&connection)?;
        Ok(Self {
            connection,
            worktree,
        })
    }

    fn ensure_idle(&self) -> Result<()> {
        if !self.connection.is_autocommit() {
            return Err(Error::RecoveryRequired);
        }
        Ok(())
    }

    /// Metadata only: does not assert physical availability or source custody.
    pub fn status(&self) -> Result<Selection> {
        self.ensure_idle()?;
        selection(&self.connection, self.worktree)
    }

    /// A visible recovered WAL record is not by itself a durable acknowledgement.
    /// Complete the checked SQLite fence before reporting a committed receipt.
    pub fn receipt(&self, request_key: &str) -> Result<Option<Receipt>> {
        self.ensure_idle()?;
        let prior = receipt(&self.connection, request_key, Some(self.worktree))?;
        if prior.is_some() {
            durability_fence(&self.connection)?;
        }
        Ok(prior)
    }

    fn selection_receipt(&self, request_key: &str) -> Result<Option<SelectionReceipt>> {
        self.ensure_idle()?;
        let prior = selection_receipt(&self.connection, request_key, self.worktree)?;
        if prior.is_some() {
            durability_fence(&self.connection)?;
        }
        Ok(prior)
    }

    /// Resolve the original source base for a conditional request/retry. Receipt
    /// and selection are one SQLite read snapshot: an identical concurrent
    /// commit cannot turn a valid preparation into a spurious Stale result.
    pub fn preparation_base(
        &self,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<Selection> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        let tx = self.connection.unchecked_transaction()?;
        let previous = match selection_receipt(&tx, request_key, self.worktree)? {
            Some(prior) => {
                if prior.operation != Operation::Source
                    || prior.before.generation != expected_generation
                {
                    return Err(Error::RequestKeyReuse(request_key.to_owned()));
                }
                prior.before
            }
            None => selection(&tx, self.worktree)?,
        };
        if previous.generation != expected_generation {
            return Err(Error::Stale {
                expected: expected_generation,
                actual: previous.generation,
            });
        }
        tx.commit()?;
        Ok(previous)
    }

    /// Reads one selection snapshot and fully verifies its exact owning closure.
    /// Concurrent selection advances cannot invalidate the immutable locations.
    pub fn load(&self) -> Result<(Selection, Engine)> {
        let selected = self.status()?;
        Ok((selected, self.load_root(selected.root)?))
    }

    pub fn load_root(&self, root: Id) -> Result<Engine> {
        self.load_roots([root])
    }

    /// Fresh-directory restore requires Unix dirfd operations.
    #[cfg(not(unix))]
    pub fn restore_source(&self, root: Id, destination: &Path) -> Result<()> {
        let engine = self.load_root(root)?;
        crate::materialize::restore(&engine, root, destination).map_err(Error::Materialize)
    }

    /// Load both exact sources for review. Every shared payload is decoded and
    /// hashed once per command, but both roots must satisfy their own complete
    /// closure and contextual limits. This is not a combined byte cap.
    pub fn load_review_sources(&self, left: Id, right: Id) -> Result<Engine> {
        let mut engine = self.load_root(left)?;
        if left == right {
            return Ok(engine);
        }
        let mut statement = self
            .connection
            .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        let mut added = BTreeMap::new();
        walk_closure([right], MAX_CLOSURE_BYTES, |id| {
            if let Some(cached) = engine.admitted_object(id) {
                return Ok((cached.encoded_len(), owning_refs(cached.object())));
            }
            let decoded = query_payload(&mut statement, id, |raw| {
                Ok(crate::engine::DecodedObject::decode(id, raw)?)
            })?
            .ok_or(Error::MissingObject(id))?;
            let record = (decoded.encoded_len(), owning_refs(decoded.object()));
            added.insert(id, decoded);
            Ok(record)
        })?;
        engine.extend_decoded_closure(added, right, limits())?;
        Ok(engine)
    }

    /// Check every native owning object and its source context without retaining
    /// historical payloads. This verifies native custody, not adapter evidence
    /// or remote Git availability. Source-only verification retains its byte bound.
    pub fn verify(&self, root: Id) -> Result<()> {
        self.ensure_idle()?;
        let mut limits = source_limits();
        if root.kind == crate::REVISION_KIND {
            // A materialized closure's byte budget is not a history lifetime
            // limit. Object and graph-work bounds, including row size, remain.
            limits.bytes = usize::MAX;
        }
        self.verify_graph([root], limits, |_| Ok(None)).map(drop)
    }

    /// Check a graph of immutable stored objects and optional planned objects.
    /// The caller decides whether the graph is subject to the buffered byte cap.
    fn verify_graph<'a>(
        &self,
        roots: impl IntoIterator<Item = Id>,
        limits: Limits,
        staged: impl FnMut(Id) -> Result<Option<Cow<'a, Object>>>,
    ) -> Result<BTreeSet<Id>> {
        self.verify_graph_visiting(roots, limits, staged, |_, _| ())
    }

    // `visit` observes decoded revisions during traversal. Its observations
    // are usable only if the whole graph verifies.
    fn verify_graph_visiting<'a>(
        &self,
        roots: impl IntoIterator<Item = Id>,
        limits: Limits,
        mut staged: impl FnMut(Id) -> Result<Option<Cow<'a, Object>>>,
        mut visit: impl FnMut(Id, &Revision),
    ) -> Result<BTreeSet<Id>> {
        let mut statement = self
            .connection
            .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        use crate::engine::{DecodedObject, GraphRecord, verify_graph_records};
        verify_graph_records(roots, limits, MAX_BLOB_BYTES, |id| -> Result<_> {
            let record: GraphRecord<Cow<'_, Object>> = match staged(id)? {
                Some(object) => DecodedObject::constructed(object)?.into(),
                None => query_payload(&mut statement, id, |raw| {
                    if id.kind == crate::BLOB_KIND {
                        Ok(GraphRecord::blob(id, raw)?)
                    } else {
                        Ok(DecodedObject::decode(id, raw)?.into_overlay().into())
                    }
                })?
                .ok_or(Error::MissingObject(id))?,
            };
            if let Some(Object::Revision(revision)) = record.object() {
                visit(id, revision);
            }
            Ok(record)
        })
    }

    fn load_roots<const N: usize>(&self, roots: [Id; N]) -> Result<Engine> {
        self.ensure_idle()?;
        // This walk reads every owning dependency, so a separate existence
        // query for each edge would be redundant. Decode the borrowed SQLite
        // bytes directly into the objects that the engine will verify in context.
        let mut statement = self
            .connection
            .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        use crate::engine::DecodedObject;
        let decode = |id, payload: &[u8]| Ok((payload.len(), DecodedObject::decode(id, payload)?));
        let objects = gather_closure(
            roots,
            |id| {
                query_payload(&mut statement, id, |payload| decode(id, payload))?
                    .ok_or(Error::MissingObject(id))
            },
            |_, decoded| Ok(owning_refs(decoded.object())),
        )?;
        Engine::from_decoded_closure(objects, roots, limits()).map_err(Error::from)
    }

    /// Durably admits only the exact owning closure, then atomically advances
    /// the selection and retains before/after roots in a receipt. Request identity
    /// is `(request_key, root, expected_generation)`. A committed retry returns
    /// its original receipt before stale checks or consulting the supplied engine.
    /// Object payloads, selection and receipt commit in one SQLite transaction.
    pub fn commit_source(
        &mut self,
        engine: &Engine,
        root: Id,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        let mutation = Mutation::Source {
            root,
            empty_only: false,
        };
        if let Some(prior) = self.selection_receipt(request_key)? {
            return self.reconcile(prior, expected_generation, mutation);
        }
        require_source_root(root)?;
        i64::try_from(expected_generation).map_err(|_| Error::Limit("generation"))?;
        // Refuse known stale work before preparing data. Recheck under the write
        // transaction, including a receipt created by a concurrent same request.
        let current = self.status()?;
        if current.generation != expected_generation {
            // Reconcile an identical request that won the race to selection.
            if let Some(prior) = self.selection_receipt(request_key)? {
                return self.reconcile(prior, expected_generation, mutation);
            }
            return Err(Error::Stale {
                expected: expected_generation,
                actual: current.generation,
            });
        }
        let records = collect_closure([root], |id| encode_bounded(engine.object(id)?))?;
        engine.verify(root, limits())?;
        let prepared = self.prepare_objects(records)?;
        self.publish(expected_generation, request_key, prepared, mutation)
    }

    fn prepare_objects(&self, records: BTreeMap<Id, Vec<u8>>) -> Result<Vec<(Id, Vec<u8>)>> {
        let mut prepared = Vec::new();
        for (id, payload) in records {
            if with_verified_object_payload(&self.connection, id, |stored| {
                if stored != payload {
                    return Err(invalid("object collision"));
                }
                Ok(())
            })?
            .is_none()
            {
                prepared.push((id, payload));
            }
        }
        Ok(prepared)
    }

    fn publish(
        &mut self,
        expected_generation: u64,
        request_key: &str,
        prepared: Vec<(Id, Vec<u8>)>,
        mutation: Mutation<'_>,
    ) -> Result<SelectionReceipt> {
        self.publish_with(expected_generation, request_key, mutation, |tx| {
            insert_objects(tx, prepared)
        })
    }

    fn publish_with(
        &mut self,
        expected_generation: u64,
        request_key: &str,
        mutation: Mutation<'_>,
        install: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<SelectionReceipt> {
        let expected =
            i64::try_from(expected_generation).map_err(|_| Error::Limit("generation"))?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(prior) = selection_receipt(&tx, request_key, self.worktree)? {
            tx.rollback()?;
            durability_fence(&self.connection)?;
            return self.reconcile(prior, expected_generation, mutation);
        }
        branch_switch::require_no_pending(&tx, Some(self.worktree))?;
        let before = selection(&tx, self.worktree)?;
        if matches!(
            mutation,
            Mutation::Source {
                empty_only: true,
                ..
            } | Mutation::ImportHistory { .. }
                | Mutation::ImportGit { .. }
        ) && (self.worktree != PRIMARY_WORKTREE || before.generation != 0)
        {
            return Err(Error::NotEmpty);
        }
        if before.generation != expected_generation {
            return Err(Error::Stale {
                expected: expected_generation,
                actual: before.generation,
            });
        }
        let next = expected
            .checked_add(1)
            .ok_or(Error::Limit("generation exhausted"))?;
        if !matches!(
            mutation,
            Mutation::Source {
                empty_only: false,
                ..
            } | Mutation::CancelDraft { .. }
                | Mutation::ReplayPrepare {
                    draft: ReplayDraft {
                        previous: Some(_),
                        ..
                    },
                    ..
                }
                | Mutation::Branch {
                    action: BranchAction::Detach,
                    lost: true,
                    ..
                }
        ) {
            branch_switch::require_no_draft(&tx, self.worktree)?;
        }
        install(&tx)?;
        let after = match mutation {
            Mutation::ReplayPrepare { name, draft, root } => {
                if branch::attached(&tx, self.worktree)?.as_ref() != Some(name) {
                    return Err(invalid("replay lost its branch attachment"));
                }
                draft.require_pin(&tx)?;
                draft.verify(&tx, before)?;
                if let Some(previous) = &draft.previous {
                    let prior = branch_switch::require_draft(
                        &tx,
                        self.worktree,
                        previous,
                        before,
                        Some(draft.kind()),
                    )?;
                    let Operation::ReplayPrepare { draft: prior, .. } = prior.operation else {
                        return Err(invalid("missing prior replay checkpoint"));
                    };
                    draft.verify_successor(&prior, &tx, before.root)?;
                    branch_switch::close_draft(&tx, self.worktree, previous)?;
                } else {
                    history::require_clean_selection(&tx, before)?;
                }
                draft.insert(&tx, request_key)?;
                tx.execute(
                    "INSERT INTO integration_drafts (worktree, preparation) VALUES (?1, ?2)",
                    params![self.worktree, request_key],
                )?;
                Selection {
                    root,
                    generation: next as u64,
                    ..before
                }
            }
            Mutation::MergePrepare { name, root, .. }
            | Mutation::ChangePrepare { name, root, .. }
            | Mutation::ShelfPrepare { name, root, .. } => {
                if branch::attached(&tx, self.worktree)?.as_ref() != Some(name) {
                    return Err(invalid(
                        "integration preparation lost its branch attachment",
                    ));
                }
                history::require_clean_selection(&tx, before)?;
                if let Mutation::ChangePrepare { edit, .. } = mutation {
                    edit.endpoints(
                        &tx,
                        before
                            .revision
                            .ok_or_else(|| invalid("missing integration head"))?,
                    )?;
                }
                if let Mutation::ShelfPrepare { source, .. } = mutation {
                    branch_switch::require_shelf_descendant(&tx, source, before)?;
                }
                tx.execute(
                    "INSERT INTO integration_drafts (worktree, preparation) VALUES (?1, ?2)",
                    params![self.worktree, request_key],
                )?;
                Selection {
                    root,
                    generation: next as u64,
                    ..before
                }
            }
            Mutation::CancelDraft { preparation, kind } => {
                let draft = branch_switch::require_draft(
                    &tx,
                    self.worktree,
                    preparation,
                    before,
                    Some(kind),
                )?;
                branch_switch::close_draft(&tx, self.worktree, preparation)?;
                Selection {
                    root: branch_switch::draft_basis(&tx, &draft)?,
                    generation: next as u64,
                    ..before
                }
            }
            Mutation::ImportHistory { root, revision, .. } => Selection {
                root,
                revision,
                generation: next as u64,
            },
            Mutation::ImportGit { root, origin } => Selection {
                root,
                revision: Some(origin.revision),
                generation: next as u64,
            },
            Mutation::Rebase { root, revision, .. } | Mutation::Restack { root, revision, .. } => {
                Selection {
                    root,
                    revision: Some(revision),
                    generation: next as u64,
                }
            }
            Mutation::Branch { action, name, lost } => {
                if lost {
                    // Explicit release of a lost linked directory retains its
                    // selected and previous resolutions, but no longer reserves the branch.
                    tx.execute(
                        "DELETE FROM integration_drafts WHERE worktree = ?1",
                        [self.worktree],
                    )?;
                }
                branch::apply(&tx, self.worktree, before, action, name)?;
                Selection {
                    generation: next as u64,
                    ..before
                }
            }
            Mutation::Select { revision } => {
                if branch::attached(&tx, self.worktree)?.is_some() {
                    return Err(invalid(
                        "history select requires a detached worktree; detach the branch first",
                    ));
                }
                history::require_clean_selection(&tx, before)?;
                let target = history::read_revision(&tx, revision)?;
                Selection {
                    root: target.root,
                    revision: Some(revision),
                    generation: next as u64,
                }
            }
            Mutation::Capture {
                root,
                scope,
                witnesses,
            } => {
                capture::insert_observation(&tx, request_key, root, scope, witnesses)?;
                Selection {
                    root,
                    generation: next as u64,
                    revision: before.revision,
                }
            }
            Mutation::Source { root, .. } | Mutation::RevertSource { root, .. } => Selection {
                root,
                generation: next as u64,
                revision: before.revision,
            },
            Mutation::Undo { target } => {
                let restored = history::undo_selection(&tx, self.worktree, before, target)?;
                Selection {
                    generation: next as u64,
                    ..restored
                }
            }
            Mutation::Author {
                author,
                message,
                kind,
            } => {
                let (id, payload) = history::prepare(&tx, before, author, message, kind)?;
                insert_objects(&tx, [(id, payload)])?;
                Selection {
                    root: before.root,
                    generation: next as u64,
                    revision: Some(id),
                }
            }
            Mutation::CommitWorktree {
                root,
                scope,
                witnesses,
                author,
                message,
            } => {
                capture::require_worktree_commit_base(&tx, before)?;
                let candidate = Selection { root, ..before };
                let (id, payload) =
                    history::prepare(&tx, candidate, author, message, Authoring::Commit)?;
                insert_objects(&tx, [(id, payload)])?;
                capture::insert_observation(&tx, request_key, root, scope, witnesses)?;
                Selection {
                    root,
                    generation: next as u64,
                    revision: Some(id),
                }
            }
            Mutation::CommitHunks {
                root,
                scope,
                author,
                message,
            } => {
                let candidate = Selection { root, ..before };
                let (id, payload) =
                    history::prepare(&tx, candidate, author, message, Authoring::Commit)?;
                insert_objects(&tx, [(id, payload)])?;
                hunk_commit::insert_scope(&tx, request_key, scope)?;
                Selection {
                    root,
                    generation: next as u64,
                    revision: Some(id),
                }
            }
        };
        let before_revision = before.revision.map(Id::to_bytes).transpose()?;
        let after_revision = after.revision.map(Id::to_bytes).transpose()?;
        let changed = tx.execute(
            "UPDATE selection SET root = ?1, generation = ?2, revision = ?3 WHERE worktree = ?4 AND generation = ?5",
            params![after.root.to_bytes()?.as_slice(), next, after_revision.as_ref().map(|id| id.as_slice()), self.worktree, expected],
        )?;
        if changed != 1 {
            return Err(invalid("worktree selection CAS invariant"));
        }
        let operation = mutation.operation();
        let target = operation.target_revision().map(Id::to_bytes).transpose()?;
        let git_commit = operation.git_commit().map(|oid| oid.to_bytes());
        let merge_parent = operation.merge_parent().map(Id::to_bytes).transpose()?;
        tx.execute(
            "INSERT INTO operations (request_key, kind, before_root, before_generation, before_revision, after_root, after_generation, after_revision, undo_target, target_revision, git_commit, capture_scope, import_origins, merge_parent, restack_scope, worktree, branch_name, shelf_donor) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                request_key,
                operation.as_str(),
                before.root.to_bytes()?.as_slice(),
                expected,
                before_revision.as_ref().map(|id| id.as_slice()),
                after.root.to_bytes()?.as_slice(),
                next,
                after_revision.as_ref().map(|id| id.as_slice()),
                operation.undo_target(),
                target.as_ref().map(|id| id.as_slice()),
                git_commit.as_ref().map(|oid| oid.as_slice()),
                operation.capture_scope(),
                match mutation { Mutation::ImportHistory { scope, .. } => Some(scope.bytes()), _ => None },
                merge_parent.as_ref().map(|id| id.as_slice()),
                match mutation { Mutation::Restack { scope, .. } => Some(scope.bytes()), _ => None },
                self.worktree,
                operation.branch_name(),
                match mutation { Mutation::ShelfPrepare { source, .. } => Some(source), _ => None },
            ],
        )?;
        tx.commit()?;
        Ok(SelectionReceipt {
            request_key: request_key.to_owned(),
            operation,
            before,
            after,
        })
    }

    fn reconcile(
        &self,
        prior: SelectionReceipt,
        expected: u64,
        mutation: Mutation<'_>,
    ) -> Result<SelectionReceipt> {
        if let Mutation::ImportGit { origin, .. } = mutation {
            return self.reconcile_git_import(prior, origin.commit);
        }
        if let Mutation::Capture { scope, .. } = mutation {
            return self.reconcile_capture(prior, expected, scope);
        }
        if let Mutation::CommitWorktree {
            scope,
            author,
            message,
            ..
        } = mutation
        {
            return self.reconcile_worktree_commit(prior, expected, scope, author, message);
        }
        if let Mutation::CommitHunks {
            scope,
            author,
            message,
            ..
        } = mutation
        {
            if prior.before.generation != expected {
                return Err(Error::RequestKeyReuse(prior.request_key));
            }
            return self.reconcile_hunk_commit(prior, scope, author, message);
        }
        if let Mutation::CancelDraft { preparation, kind } = mutation {
            return if prior.operation == kind.cancellation(preparation) {
                Ok(prior)
            } else {
                Err(Error::RequestKeyReuse(prior.request_key))
            };
        }
        if let Mutation::RevertSource { target, .. } = mutation {
            return revert::reconcile(prior, expected, target);
        }
        if let Mutation::Rebase { onto, .. } = mutation {
            return self.reconcile_rebase(prior, expected, onto);
        }
        if let Mutation::Restack { scope, .. } = mutation {
            return restack::reconcile(prior, expected, scope.base(), scope.onto());
        }
        if let Mutation::ReplayPrepare { draft, root, .. } = mutation {
            return if matches!(&prior.operation, Operation::ReplayPrepare { draft: other, .. } if &**other == draft)
                && prior.before.generation == expected
                && prior.after.root == root
            {
                Ok(prior)
            } else {
                Err(Error::RequestKeyReuse(prior.request_key))
            };
        }
        let same = prior.before.generation == expected
            && match (&prior.operation, mutation) {
                (
                    Operation::ImportHistory,
                    Mutation::ImportHistory {
                        root,
                        revision,
                        scope,
                        ..
                    },
                ) => {
                    let retained: Vec<u8> = self.connection.query_row(
                        "SELECT import_origins FROM operations WHERE request_key = ?1",
                        [&prior.request_key],
                        |r| r.get(0),
                    )?;
                    prior.after.root == root
                        && prior.after.revision == revision
                        && OriginScope::decode(retained)? == *scope
                }
                (Operation::Source, Mutation::Source { root, .. }) => prior.after.root == root,
                (Operation::Select { revision: previous }, Mutation::Select { revision }) => {
                    *previous == revision && prior.after.revision == Some(revision)
                }
                (
                    Operation::Branch {
                        action: old,
                        name: previous,
                    },
                    Mutation::Branch { action, name, .. },
                ) => *old == action && previous == name,
                (Operation::Undo { target: previous }, Mutation::Undo { target }) => {
                    previous == target
                }
                (
                    operation,
                    Mutation::Author {
                        author,
                        message,
                        kind,
                    },
                ) if *operation == kind.operation() => {
                    history::authoring_matches(&self.connection, &prior, author, message, kind)?
                }
                _ => false,
            };
        if !same {
            return Err(Error::RequestKeyReuse(prior.request_key));
        }
        Ok(prior)
    }

    fn read_object(&self, id: Id) -> Result<Vec<u8>> {
        read_object_optional(&self.connection, id)?.ok_or(Error::MissingObject(id))
    }
}

fn objects_schema() -> String {
    // SQLite owns the same immutable typed payload. Only a Blob row in the
    // experimental schema may exceed the established metadata limit.
    let maximum = if cfg!(feature = "experimental-large-blobs") {
        format!(
            "CASE WHEN substr(id, 1, 1) = X'{:02X}' THEN {MAX_BLOB_BYTES} ELSE {MAX_OBJECT_BYTES} END",
            crate::BLOB_KIND
        )
    } else {
        MAX_OBJECT_BYTES.to_string()
    };
    format!(
        "CREATE TABLE objects (
    id BLOB PRIMARY KEY CHECK(length(id) = 33),
    length INTEGER NOT NULL CHECK(length BETWEEN 0 AND {maximum}),
    payload BLOB NOT NULL CHECK(length(payload) = length)
) STRICT;"
    )
}

fn schema() -> String {
    // The journal uses one fixed-width witness per changed path. Derive its
    // SQL constraint from the same bound as admission and plan re-reading.
    SCHEMA
        .replace(
            "@switch_witness_bytes@",
            &branch_switch::MAX_WITNESS_BYTES.to_string(),
        )
        .replace(
            "@switch_witness_width@",
            &branch_switch::FILE_WITNESS.to_string(),
        )
}

const SCHEMA: &str = "
CREATE TABLE repository (singleton INTEGER PRIMARY KEY CHECK(singleton = 1), instance BLOB NOT NULL CHECK(length(instance) = 16)) STRICT;
CREATE TABLE worktrees (
    worktree INTEGER PRIMARY KEY CHECK(worktree > 0),
    token BLOB UNIQUE CHECK(length(token) = 16),
    project BLOB CHECK(length(project) BETWEEN 1 AND 65536),
    directory BLOB CHECK(length(directory) = 16),
    database_file BLOB CHECK(length(database_file) = 16),
    CHECK((worktree = 1 AND token IS NULL AND project IS NULL AND directory IS NULL AND database_file IS NULL) OR
          (worktree > 1 AND token IS NOT NULL AND project IS NOT NULL AND directory IS NOT NULL AND database_file IS NOT NULL))
) STRICT;
CREATE TRIGGER worktrees_no_update BEFORE UPDATE ON worktrees BEGIN SELECT RAISE(ABORT, 'immutable worktree registration'); END;
CREATE TRIGGER worktrees_no_delete BEFORE DELETE ON worktrees BEGIN SELECT RAISE(ABORT, 'retained worktree registration'); END;
CREATE TABLE selection (
    worktree INTEGER PRIMARY KEY REFERENCES worktrees(worktree),
    root BLOB NOT NULL REFERENCES objects(id),
    generation INTEGER NOT NULL CHECK(generation >= 0),
    revision BLOB REFERENCES objects(id),
    CHECK(worktree = 1 OR revision IS NOT NULL)
) STRICT;
CREATE TABLE branches (
    name TEXT PRIMARY KEY COLLATE BINARY CHECK(length(CAST(name AS BLOB)) BETWEEN 1 AND 1024),
    worktree INTEGER UNIQUE REFERENCES selection(worktree),
    detached_revision BLOB REFERENCES objects(id) CHECK(length(detached_revision) = 33 AND substr(detached_revision, 1, 1) = X'05'),
    CHECK((worktree IS NULL) != (detached_revision IS NULL))
) STRICT;
CREATE TABLE file_restores (
    request_key TEXT PRIMARY KEY CHECK(length(request_key) = 38 AND substr(request_key, 1, 6) = 'local-'),
    worktree INTEGER NOT NULL REFERENCES worktrees(worktree),
    path BLOB NOT NULL CHECK(length(path) BETWEEN 1 AND 4096),
    generation INTEGER NOT NULL CHECK(generation >= 0),
    root BLOB NOT NULL REFERENCES objects(id) CHECK(substr(root, 1, 1) IN (X'02', X'03')),
    source_revision BLOB REFERENCES objects(id) CHECK(substr(source_revision, 1, 1) = X'05'),
    before_blob BLOB REFERENCES objects(id) CHECK(substr(before_blob, 1, 1) = X'01'),
    physical BLOB NOT NULL CHECK(length(physical) = 64),
    witness BLOB NOT NULL CHECK(length(witness) = 56),
    checksum BLOB NOT NULL CHECK(length(checksum) = 32),
    state INTEGER NOT NULL CHECK(state IN (0, 1, 2, 3))
) STRICT;
CREATE UNIQUE INDEX restore_pending_worktree ON file_restores(worktree) WHERE state = 0;
CREATE TRIGGER file_restore_state BEFORE UPDATE ON file_restores
WHEN OLD.state != 0 OR NEW.state NOT IN (1, 2) OR NEW.request_key != OLD.request_key
    OR NEW.worktree != OLD.worktree OR NEW.path != OLD.path OR NEW.generation != OLD.generation
    OR NEW.root != OLD.root OR NEW.source_revision IS NOT OLD.source_revision
    OR NEW.before_blob IS NOT OLD.before_blob OR NEW.physical != OLD.physical
    OR NEW.witness != OLD.witness OR NEW.checksum != OLD.checksum
BEGIN SELECT RAISE(ABORT, 'immutable file restore plan'); END;
CREATE TRIGGER file_restore_no_delete BEFORE DELETE ON file_restores
BEGIN SELECT RAISE(ABORT, 'retained file restore plan'); END;
CREATE TRIGGER file_restore_selection_lease BEFORE UPDATE ON selection
WHEN EXISTS(SELECT 1 FROM file_restores WHERE worktree = OLD.worktree AND state = 0)
BEGIN SELECT RAISE(ABORT, 'file restore pending; resume or abort in the affected worktree'); END;
CREATE TABLE branch_switches (
    request_key TEXT PRIMARY KEY CHECK(length(request_key) = 38 AND substr(request_key, 1, 6) = 'local-'),
    worktree INTEGER NOT NULL REFERENCES worktrees(worktree),
    target TEXT NOT NULL CHECK(length(CAST(target AS BLOB)) BETWEEN 1 AND 1024),
    previous TEXT CHECK(length(CAST(previous AS BLOB)) BETWEEN 1 AND 1024),
    generation INTEGER NOT NULL CHECK(generation BETWEEN 0 AND 9223372036854775806),
    before_revision BLOB NOT NULL REFERENCES objects(id),
    after_revision BLOB NOT NULL REFERENCES objects(id),
    before_root BLOB NOT NULL REFERENCES objects(id),
    preparation TEXT REFERENCES operations(request_key) CHECK(preparation IS NULL OR merge_parent IS NOT NULL OR change_revision IS NOT NULL OR shelf_source IS NOT NULL OR replay_scope IS NOT NULL),
    physical BLOB NOT NULL CHECK(length(physical) = 64),
    files BLOB NOT NULL CHECK(length(files) <= @switch_witness_bytes@ AND length(files) % @switch_witness_width@ = 0),
    checksum BLOB NOT NULL CHECK(length(checksum) = 32),
    state INTEGER NOT NULL CHECK(state IN (0, 1, 2)),
    upstream TEXT COLLATE BINARY,
    upstream_generation INTEGER CHECK(upstream_generation > 0),
    upstream_revision BLOB REFERENCES objects(id),
    replay_scope BLOB CHECK(replay_scope IS NULL OR (length(replay_scope) BETWEEN 176 AND 4334 AND previous IS target AND before_revision != after_revision AND shelf_root IS NULL AND change_revision IS NULL AND merge_parent IS NULL)),
    replay_git_base BLOB CHECK(replay_git_base IS NULL OR (replay_scope IS NOT NULL AND upstream IS NOT NULL AND
        ((length(replay_git_base) = 21 AND substr(replay_git_base, 1, 1) = X'01') OR replay_git_base = X'02'))),
    shelf_root BLOB REFERENCES objects(id) CHECK(shelf_root IS NULL OR (((preparation IS NULL AND shelf_root != before_root) OR (preparation IS NOT NULL AND shelf_root = before_root AND shelf_source IS NOT NULL)) AND length(shelf_root) = 33 AND substr(shelf_root, 1, 1) IN (X'02', X'03') AND previous IS target AND before_revision = after_revision AND upstream IS NULL AND merge_parent IS NULL AND length(files) > 0)),
    shelf_source TEXT REFERENCES branch_switches(request_key) CHECK(shelf_source IS NULL OR shelf_root IS NOT NULL),
    shelf_scope BLOB CHECK((shelf_scope IS NOT NULL) = (shelf_root IS NOT NULL AND shelf_source IS NULL) AND (shelf_scope IS NULL OR length(shelf_scope) = 32)),
    merge_parent BLOB REFERENCES objects(id) CHECK(merge_parent IS NULL OR ((upstream IS NULL OR (merge_parent IS upstream_revision AND preparation IS NULL)) AND previous IS target AND before_revision != merge_parent AND before_revision != after_revision AND length(merge_parent) = 33 AND substr(merge_parent, 1, 1) = X'05')),
    change_revision BLOB REFERENCES objects(id) CHECK(change_revision IS NULL OR (upstream IS NULL AND merge_parent IS NULL AND shelf_root IS NULL AND previous IS target AND before_revision != after_revision AND length(change_revision) = 33 AND substr(change_revision, 1, 1) = X'05')),
    change_inverse INTEGER NOT NULL DEFAULT 0 CHECK(change_inverse IN (0, 1) AND (change_inverse = 0 OR change_revision IS NOT NULL)),
    FOREIGN KEY(upstream, upstream_generation) REFERENCES operations(ref_name, after_ref_generation),
    CHECK((upstream IS NULL AND upstream_generation IS NULL AND upstream_revision IS NULL AND (previous IS NOT target OR before_revision != after_revision OR shelf_root IS NOT NULL)) OR
          (upstream IS NOT NULL AND upstream_generation IS NOT NULL AND upstream_revision IS NOT NULL AND previous IS target AND before_revision != after_revision))
) STRICT;
CREATE INDEX switch_pending_upstream ON branch_switches(upstream) WHERE state = 0 AND upstream IS NOT NULL;
CREATE UNIQUE INDEX switch_pending_worktree ON branch_switches(worktree) WHERE state = 0;
CREATE UNIQUE INDEX switch_pending_target ON branch_switches(target) WHERE state = 0;
CREATE TRIGGER switch_plan_names BEFORE INSERT ON branch_switches
WHEN NOT EXISTS(SELECT 1 FROM branches WHERE name = NEW.target) OR
    (NEW.previous IS NOT NULL AND NOT EXISTS(SELECT 1 FROM branches WHERE name = NEW.previous AND worktree = NEW.worktree))
BEGIN SELECT RAISE(ABORT, 'workspace move requires live branch names at admission'); END;
CREATE TRIGGER switch_plan_observation BEFORE INSERT ON branch_switches
WHEN NEW.upstream IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM operations r JOIN git_origins o ON o.revision = CASE WHEN NEW.replay_scope IS NULL AND NEW.merge_parent IS NULL THEN NEW.after_revision ELSE NEW.upstream_revision END AND o.commit_oid = r.git_commit
    WHERE r.ref_name = NEW.upstream AND r.after_ref_generation = NEW.upstream_generation
        AND r.after_ref_revision = NEW.upstream_revision AND r.kind IN ('track-git', 'refresh-git')
)
BEGIN SELECT RAISE(ABORT, 'workspace update requires its exact Git observation'); END;
CREATE TRIGGER switch_shelf_source BEFORE INSERT ON branch_switches
WHEN NEW.shelf_source IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM branch_switches WHERE request_key = NEW.shelf_source AND shelf_source IS NULL
       AND state IN (1, 2) AND shelf_root IS NOT NULL
       AND (before_revision != NEW.before_revision OR (shelf_root = NEW.shelf_root AND before_root = NEW.before_root))
)
BEGIN SELECT RAISE(ABORT, 'shelf application requires its exact retained save'); END;
CREATE TRIGGER switch_plan_state BEFORE UPDATE ON branch_switches
WHEN OLD.state != 0 OR NEW.state NOT IN (1, 2) OR NEW.request_key != OLD.request_key
    OR NEW.worktree != OLD.worktree OR NEW.target != OLD.target OR NEW.previous IS NOT OLD.previous
    OR NEW.generation != OLD.generation OR NEW.before_revision != OLD.before_revision
    OR NEW.before_root != OLD.before_root OR NEW.preparation IS NOT OLD.preparation
    OR NEW.after_revision != OLD.after_revision OR NEW.physical != OLD.physical
    OR NEW.files != OLD.files OR NEW.checksum != OLD.checksum
    OR NEW.upstream IS NOT OLD.upstream OR NEW.upstream_generation IS NOT OLD.upstream_generation
    OR NEW.upstream_revision IS NOT OLD.upstream_revision OR NEW.merge_parent IS NOT OLD.merge_parent
    OR NEW.replay_scope IS NOT OLD.replay_scope OR NEW.replay_git_base IS NOT OLD.replay_git_base
    OR NEW.change_revision IS NOT OLD.change_revision OR NEW.change_inverse != OLD.change_inverse
    OR NEW.shelf_root IS NOT OLD.shelf_root OR NEW.shelf_source IS NOT OLD.shelf_source OR NEW.shelf_scope IS NOT OLD.shelf_scope
BEGIN SELECT RAISE(ABORT, 'immutable switch plan'); END;
CREATE TRIGGER switch_plan_no_delete BEFORE DELETE ON branch_switches
BEGIN SELECT RAISE(ABORT, 'retained switch plan'); END;
CREATE TRIGGER switch_selection_lease BEFORE UPDATE ON selection
WHEN EXISTS(SELECT 1 FROM branch_switches WHERE worktree = OLD.worktree AND state = 0)
BEGIN SELECT RAISE(ABORT, 'branch switch pending; resume or abort in the affected worktree'); END;
CREATE TRIGGER switch_target_lease BEFORE UPDATE ON branches
WHEN EXISTS(SELECT 1 FROM branch_switches WHERE target = OLD.name AND state = 0)
BEGIN SELECT RAISE(ABORT, 'branch reserved by a pending switch'); END;
CREATE TRIGGER branch_move_name BEFORE UPDATE OF name ON branches
WHEN NEW.name != OLD.name AND (OLD.worktree IS NOT NULL OR EXISTS(
    SELECT 1 FROM branch_switches WHERE state = 0 AND (target = OLD.name OR previous = OLD.name)
)) BEGIN SELECT RAISE(ABORT, 'cannot rename an attached or reserved branch'); END;
CREATE TRIGGER branch_remove_name BEFORE DELETE ON branches
WHEN OLD.worktree IS NOT NULL OR EXISTS(
    SELECT 1 FROM branch_switches WHERE state = 0 AND (target = OLD.name OR previous = OLD.name)
) BEGIN SELECT RAISE(ABORT, 'cannot delete an attached or reserved branch'); END;
CREATE TABLE branch_name_changes (
    request_key TEXT PRIMARY KEY CHECK(length(CAST(request_key AS BLOB)) BETWEEN 1 AND 1024),
    name TEXT NOT NULL CHECK(length(CAST(name AS BLOB)) BETWEEN 1 AND 1024),
    tip BLOB NOT NULL REFERENCES objects(id) CHECK(length(tip) = 33 AND substr(tip, 1, 1) = X'05'),
    renamed_to TEXT CHECK(renamed_to != name AND length(CAST(renamed_to AS BLOB)) BETWEEN 1 AND 1024),
    merged_into BLOB REFERENCES objects(id) CHECK(length(merged_into) = 33 AND substr(merged_into, 1, 1) = X'05'),
    created INTEGER NOT NULL CHECK(created IN (0, 1)),
    CHECK((renamed_to IS NOT NULL) + (merged_into IS NOT NULL) + created = 1)
) STRICT;
CREATE TRIGGER branch_name_created BEFORE INSERT ON branch_name_changes
WHEN NEW.created = 1 AND NOT EXISTS (
    SELECT 1 FROM branches WHERE name = NEW.name AND worktree IS NULL AND detached_revision = NEW.tip
)
BEGIN SELECT RAISE(ABORT, 'branch creation receipt requires the exact detached tip'); END;
CREATE TRIGGER branch_name_changes_no_update BEFORE UPDATE ON branch_name_changes
BEGIN SELECT RAISE(ABORT, 'immutable branch name receipt'); END;
CREATE TRIGGER branch_name_changes_no_delete BEFORE DELETE ON branch_name_changes
BEGIN SELECT RAISE(ABORT, 'retained branch name receipt'); END;
CREATE TABLE integration_drafts (
    worktree INTEGER PRIMARY KEY REFERENCES selection(worktree),
    preparation TEXT NOT NULL UNIQUE REFERENCES operations(request_key) DEFERRABLE INITIALLY DEFERRED
) STRICT;
CREATE TRIGGER integration_draft_no_update BEFORE UPDATE ON integration_drafts
BEGIN SELECT RAISE(ABORT, 'immutable integration preparation'); END;
CREATE TRIGGER integration_draft_head BEFORE UPDATE OF revision ON selection
WHEN OLD.revision IS NOT NEW.revision AND EXISTS(SELECT 1 FROM integration_drafts WHERE worktree = OLD.worktree)
BEGIN SELECT RAISE(ABORT, 'finish or cancel the active integration preparation first'); END;
CREATE TRIGGER integration_draft_branch BEFORE UPDATE ON branches
WHEN EXISTS(SELECT 1 FROM integration_drafts WHERE worktree IN (OLD.worktree, NEW.worktree))
BEGIN SELECT RAISE(ABORT, 'finish or cancel the active integration preparation first'); END;
CREATE TABLE git_origins (
    revision BLOB PRIMARY KEY REFERENCES objects(id),
    commit_oid BLOB NOT NULL CHECK(length(commit_oid) = 21 AND substr(commit_oid,1,1) = X'01'),
    tree_oid BLOB NOT NULL CHECK(length(tree_oid) = 21 AND substr(tree_oid,1,1) = X'01'),
    parents BLOB NOT NULL CHECK(length(parents) % 21 = 0 AND length(parents) <= 336),
    raw_commit BLOB NOT NULL CHECK(length(raw_commit) <= 16777216),
    checksum BLOB NOT NULL CHECK(length(checksum) = 32)
) STRICT;
CREATE TABLE git_exports (
    revision BLOB NOT NULL REFERENCES objects(id),
    algorithm INTEGER NOT NULL CHECK(algorithm = 1),
    policy INTEGER NOT NULL CHECK(policy = 1),
    commit_oid BLOB NOT NULL CHECK(length(commit_oid) = 21 AND substr(commit_oid,1,1) = X'01'),
    PRIMARY KEY(revision, algorithm, policy)
) STRICT;
CREATE TABLE operations (
    request_key TEXT PRIMARY KEY CHECK(length(CAST(request_key AS BLOB)) BETWEEN 1 AND 1024),
    kind TEXT NOT NULL CHECK(kind IN ('source', 'capture', 'commit', 'commit-worktree', 'commit-hunks', 'merge-commit', 'amend', 'rebase', 'revert-source', 'restack', 'import-history', 'import-git', 'undo', 'select', 'branch-new', 'branch-attach', 'branch-detach', 'branch-switch', 'branch-advance', 'branch-merge', 'branch-pick', 'branch-revert', 'merge-prepare', 'merge-cancel', 'pick-prepare', 'revert-prepare', 'shelf-prepare', 'pick-cancel', 'revert-cancel', 'shelf-cancel', 'git-advance-here', 'git-merge-here', 'git-rebase-here', 'git-rebase-prepare', 'restack-prepare', 'git-rebase-cancel', 'restack-cancel', 'restack-here', 'shelf-save', 'shelf-apply', 'git-update-arrive', 'git-update-depart', 'tag-create', 'import-git-tag', 'ref-set', 'ref-retire', 'ref-reopen', 'receive-history', 'sync-history', 'fetch-git', 'track-git', 'refresh-git', 'push-git')),
    before_root BLOB REFERENCES objects(id),
    before_generation INTEGER CHECK(before_generation >= 0),
    before_revision BLOB REFERENCES objects(id),
    after_root BLOB REFERENCES objects(id),
    after_generation INTEGER CHECK(after_generation = before_generation + 1),
    after_revision BLOB REFERENCES objects(id),
    undo_target TEXT REFERENCES operations(request_key),
    target_revision BLOB REFERENCES objects(id),
    git_commit BLOB CHECK(length(git_commit) = 21 AND substr(git_commit,1,1) = X'01'),
    git_remote TEXT CHECK(length(CAST(git_remote AS BLOB)) BETWEEN 1 AND 4096),
    git_branch TEXT CHECK(length(CAST(git_branch AS BLOB)) BETWEEN 12 AND 1024 AND substr(git_branch, 1, 11) = 'refs/heads/'),
    capture_scope BLOB CHECK(capture_scope IS NULL OR length(capture_scope) BETWEEN 1 AND 131072),
    import_origins BLOB CHECK(import_origins IS NULL OR length(import_origins) BETWEEN 44 AND 8600044),
    ref_name TEXT COLLATE BINARY,
    before_ref_generation INTEGER CHECK(before_ref_generation BETWEEN 1 AND 9223372036854775806),
    after_ref_generation INTEGER CHECK(after_ref_generation > 0 AND after_ref_generation = coalesce(before_ref_generation, 0) + 1),
    after_ref_revision BLOB REFERENCES objects(id) CHECK(length(after_ref_revision) = 33 AND substr(after_ref_revision, 1, 1) = X'05'),
    merge_parent BLOB REFERENCES objects(id) CHECK(merge_parent IS NULL OR (length(merge_parent) = 33 AND substr(merge_parent, 1, 1) = X'05')),
    restack_scope BLOB CHECK(restack_scope IS NULL OR length(restack_scope) BETWEEN 176 AND 6600110),
    push_name TEXT COLLATE BINARY,
    push_generation INTEGER CHECK(push_generation > 0),
    push_revision BLOB REFERENCES objects(id) CHECK(length(push_revision) = 33 AND substr(push_revision, 1, 1) = X'05'),
    push_oid BLOB CHECK(length(push_oid) = 21 AND substr(push_oid, 1, 1) = X'01'),
    push_create_branch TEXT COLLATE BINARY CHECK(push_create_branch IS NULL OR
        (kind = 'push-git' AND substr(push_create_branch, 1, 11) = 'refs/heads/' AND
         length(CAST(push_create_branch AS BLOB)) BETWEEN 12 AND 1024)),
    worktree INTEGER REFERENCES worktrees(worktree),
    branch_name TEXT COLLATE BINARY CHECK(length(CAST(branch_name AS BLOB)) BETWEEN 1 AND 1024),
    shelf_donor TEXT REFERENCES branch_switches(request_key) CHECK((kind = 'shelf-prepare') = (shelf_donor IS NOT NULL)),
    CHECK((kind IN ('branch-new', 'branch-attach', 'branch-detach', 'branch-switch', 'branch-advance', 'branch-merge', 'branch-pick', 'branch-revert', 'merge-prepare', 'pick-prepare', 'revert-prepare', 'shelf-prepare', 'git-rebase-prepare', 'restack-prepare', 'git-advance-here', 'git-merge-here', 'git-rebase-here', 'restack-here', 'shelf-save', 'shelf-apply', 'git-update-arrive', 'git-update-depart')) = (branch_name IS NOT NULL)),
    UNIQUE(worktree, request_key),
    FOREIGN KEY(worktree, undo_target) REFERENCES operations(worktree, request_key),
    CHECK((worktree IS NOT NULL) = (after_generation IS NOT NULL)),
    CHECK(kind NOT IN ('import-history', 'import-git') OR worktree = 1),
    FOREIGN KEY(ref_name, before_ref_generation) REFERENCES operations(ref_name, after_ref_generation),
    FOREIGN KEY(push_name, push_generation) REFERENCES operations(ref_name, after_ref_generation),
    CHECK((kind NOT IN ('tag-create', 'import-git-tag', 'ref-set', 'ref-retire', 'ref-reopen', 'receive-history', 'sync-history', 'fetch-git', 'track-git', 'refresh-git', 'push-git') AND before_root IS NOT NULL AND before_generation IS NOT NULL AND after_root IS NOT NULL AND after_generation IS NOT NULL AND ref_name IS NULL AND before_ref_generation IS NULL AND after_ref_generation IS NULL AND after_ref_revision IS NULL) OR
          (kind IN ('tag-create', 'import-git-tag', 'ref-set', 'ref-retire', 'ref-reopen', 'receive-history', 'sync-history', 'fetch-git', 'track-git', 'refresh-git') AND before_root IS NULL AND before_generation IS NULL AND before_revision IS NULL AND after_root IS NULL AND after_generation IS NULL AND after_revision IS NULL AND ref_name IS NOT NULL AND after_ref_generation IS NOT NULL AND after_ref_revision IS NOT NULL) OR
          (kind = 'push-git' AND before_root IS NULL AND before_generation IS NULL AND before_revision IS NULL AND after_root IS NULL AND after_generation IS NULL AND after_revision IS NULL AND ref_name IS NULL AND before_ref_generation IS NULL AND after_ref_generation IS NULL AND after_ref_revision IS NULL)),
    CHECK(CASE WHEN substr(ref_name, 1, 5) = 'tags/' THEN
              length(ref_name) > 5 AND before_ref_generation IS NULL AND kind IN ('tag-create', 'import-git-tag', 'sync-history')
          ELSE kind NOT IN ('tag-create', 'import-git-tag') END),
    CHECK((kind = 'push-git' AND push_name IS NOT NULL AND push_generation IS NOT NULL AND push_revision IS NOT NULL AND push_oid IS NOT NULL) OR
          (kind != 'push-git' AND push_name IS NULL AND push_generation IS NULL AND push_revision IS NULL AND push_oid IS NULL)),
    CHECK((kind = 'track-git' AND before_ref_generation IS NULL AND git_remote IS NOT NULL AND git_branch IS NOT NULL) OR
          (kind != 'track-git' AND git_remote IS NULL AND git_branch IS NULL)),
    CHECK(kind != 'refresh-git' OR before_ref_generation IS NOT NULL),
    CHECK((kind = 'restack' AND restack_scope IS NOT NULL) OR (kind != 'restack' AND restack_scope IS NULL)),
    CHECK((kind IN ('merge-commit', 'merge-prepare')) = (merge_parent IS NOT NULL)),
    CHECK((kind = 'import-history' AND import_origins IS NOT NULL) OR (kind != 'import-history' AND import_origins IS NULL)),
    CHECK((kind IN ('capture', 'commit-worktree')) = (capture_scope IS NOT NULL)),
    CHECK((kind IN ('import-git', 'import-git-tag', 'fetch-git', 'track-git', 'refresh-git') AND git_commit IS NOT NULL) OR (kind NOT IN ('import-git', 'import-git-tag', 'fetch-git', 'track-git', 'refresh-git') AND git_commit IS NULL)),
    CHECK((kind IN ('rebase', 'revert-source', 'merge-prepare', 'pick-prepare', 'revert-prepare')) = (target_revision IS NOT NULL)),
    CHECK((kind IN ('undo', 'merge-cancel', 'pick-cancel', 'revert-cancel', 'shelf-cancel', 'git-rebase-cancel', 'restack-cancel')) = (undo_target IS NOT NULL)),
    CHECK((kind IN ('source', 'capture') AND before_revision IS after_revision) OR
          (kind = 'commit' AND before_root = after_root AND after_revision IS NOT NULL AND before_revision IS NOT after_revision) OR
          (kind = 'commit-worktree' AND before_root != after_root AND after_revision IS NOT NULL AND before_revision IS NOT after_revision) OR
          (kind = 'commit-hunks' AND before_revision IS NOT NULL AND after_revision IS NOT NULL AND before_revision IS NOT after_revision) OR
          (kind = 'merge-commit' AND before_root = after_root AND before_revision IS NOT NULL AND after_revision IS NOT NULL AND before_revision IS NOT after_revision AND merge_parent IS NOT before_revision) OR
          (kind = 'amend' AND before_root = after_root AND before_revision IS NOT NULL AND after_revision IS NOT NULL AND before_revision IS NOT after_revision) OR
          (kind = 'import-history' AND before_generation = 0 AND before_revision IS NULL) OR
          (kind = 'import-git' AND before_generation = 0 AND before_revision IS NULL AND after_revision IS NOT NULL) OR
          (kind IN ('rebase', 'restack') AND before_revision IS NOT NULL AND after_revision IS NOT NULL) OR
          (kind = 'revert-source' AND before_root != after_root AND before_revision IS NOT NULL AND before_revision IS after_revision) OR
          (kind = 'select' AND after_revision IS NOT NULL) OR
          (kind IN ('branch-switch', 'branch-advance', 'branch-merge', 'branch-pick', 'branch-revert', 'git-advance-here', 'git-merge-here', 'git-rebase-here', 'restack-here') AND before_revision IS NOT NULL AND after_revision IS NOT NULL) OR
          (kind IN ('shelf-save', 'shelf-apply') AND before_revision IS NOT NULL AND before_revision IS after_revision AND (kind = 'shelf-apply' OR before_root = after_root)) OR
          (kind IN ('merge-prepare', 'merge-cancel', 'pick-prepare', 'revert-prepare', 'shelf-prepare', 'git-rebase-prepare', 'restack-prepare', 'git-rebase-cancel', 'restack-cancel', 'pick-cancel', 'revert-cancel', 'shelf-cancel') AND before_revision IS NOT NULL AND before_revision IS after_revision) OR
          (branch_name IS NOT NULL AND kind NOT IN ('branch-switch', 'branch-advance', 'branch-merge', 'branch-pick', 'branch-revert', 'merge-prepare', 'pick-prepare', 'revert-prepare', 'shelf-prepare', 'git-rebase-prepare', 'restack-prepare', 'git-advance-here', 'git-merge-here', 'git-rebase-here', 'restack-here', 'shelf-save', 'shelf-apply') AND before_root = after_root AND before_revision IS NOT NULL AND before_revision IS after_revision) OR
          kind IN ('undo', 'tag-create', 'import-git-tag', 'ref-set', 'ref-retire', 'ref-reopen', 'receive-history', 'sync-history', 'fetch-git', 'track-git', 'refresh-git', 'push-git'))
) STRICT;
CREATE TABLE replay_drafts (
    request_key TEXT PRIMARY KEY REFERENCES operations(request_key) DEFERRABLE INITIALLY DEFERRED,
    upstream TEXT COLLATE BINARY,
    generation INTEGER CHECK(generation > 0),
    observed BLOB REFERENCES objects(id) CHECK(length(observed) = 33 AND substr(observed, 1, 1) = X'05'),
    git_base BLOB CHECK(git_base IS NULL OR git_base = X'02' OR (length(git_base) = 21 AND substr(git_base, 1, 1) = X'01')),
    base BLOB NOT NULL REFERENCES objects(id) CHECK(length(base) = 33 AND substr(base, 1, 1) = X'05'),
    onto BLOB NOT NULL REFERENCES objects(id) CHECK(length(onto) = 33 AND substr(onto, 1, 1) = X'05' AND onto != base),
    prefix BLOB NOT NULL CHECK(length(prefix) <= 4158 AND length(prefix) % 66 = 0),
    blocked BLOB NOT NULL REFERENCES objects(id) CHECK(length(blocked) = 33 AND substr(blocked, 1, 1) = X'05'),
    previous TEXT REFERENCES replay_drafts(request_key) CHECK(previous != request_key),
    FOREIGN KEY(upstream, generation) REFERENCES operations(ref_name, after_ref_generation),
    CHECK((upstream IS NULL AND generation IS NULL AND observed IS NULL AND git_base IS NULL) OR
          (upstream IS NOT NULL AND generation IS NOT NULL AND observed IS NOT NULL AND (git_base IS NULL) = (onto = observed)))
) STRICT;
CREATE TRIGGER replay_drafts_no_update BEFORE UPDATE ON replay_drafts
BEGIN SELECT RAISE(ABORT, 'immutable replay preparation'); END;
CREATE TRIGGER replay_drafts_no_delete BEFORE DELETE ON replay_drafts
BEGIN SELECT RAISE(ABORT, 'retained replay preparation'); END;
CREATE TRIGGER replay_draft_kind BEFORE INSERT ON operations
WHEN (NEW.kind IN ('git-rebase-prepare', 'restack-prepare')) != EXISTS (
    SELECT 1 FROM replay_drafts WHERE request_key = NEW.request_key
) OR (NEW.kind IN ('git-rebase-prepare', 'restack-prepare') AND NOT EXISTS (
    SELECT 1 FROM replay_drafts WHERE request_key = NEW.request_key AND (upstream IS NOT NULL) = (NEW.kind = 'git-rebase-prepare')
)) BEGIN SELECT RAISE(ABORT, 'replay preparation requires its typed inputs'); END;
CREATE TRIGGER integration_prepare_scope BEFORE INSERT ON operations
WHEN NEW.kind IN ('merge-prepare', 'pick-prepare', 'revert-prepare', 'shelf-prepare', 'git-rebase-prepare', 'restack-prepare') AND NOT EXISTS (
    SELECT 1 FROM integration_drafts m JOIN branches b ON b.worktree = m.worktree
    WHERE m.worktree = NEW.worktree AND m.preparation = NEW.request_key AND b.name = NEW.branch_name
) BEGIN SELECT RAISE(ABORT, 'integration preparation requires its active worktree'); END;
CREATE TRIGGER switch_request_scope BEFORE INSERT ON operations
WHEN (NEW.kind IN ('branch-switch', 'branch-advance', 'branch-merge', 'branch-pick', 'branch-revert', 'git-advance-here', 'git-merge-here', 'git-rebase-here', 'restack-here', 'shelf-save', 'shelf-apply')) != EXISTS(
    SELECT 1 FROM branch_switches WHERE request_key = NEW.request_key
)
OR (NEW.kind IN ('branch-switch', 'branch-advance', 'branch-merge', 'branch-pick', 'branch-revert', 'git-advance-here', 'git-merge-here', 'git-rebase-here', 'restack-here', 'shelf-save', 'shelf-apply') AND NOT EXISTS (
    SELECT 1 FROM branch_switches WHERE request_key = NEW.request_key AND state = 1
        AND worktree = NEW.worktree AND generation = NEW.before_generation AND target = NEW.branch_name
        AND before_root = NEW.before_root AND before_revision = NEW.before_revision AND after_revision = NEW.after_revision
        AND (shelf_root IS NULL OR ((preparation IS NULL) = (NEW.before_root = NEW.after_root)))
        AND NEW.kind = CASE WHEN shelf_source IS NOT NULL THEN 'shelf-apply'
                            WHEN shelf_root IS NOT NULL THEN 'shelf-save'
                            WHEN replay_scope IS NOT NULL AND upstream IS NULL THEN 'restack-here'
                            WHEN replay_scope IS NOT NULL THEN 'git-rebase-here'
                            WHEN upstream IS NOT NULL AND merge_parent IS NOT NULL THEN 'git-merge-here'
                            WHEN upstream IS NOT NULL THEN 'git-advance-here'
                            WHEN merge_parent IS NOT NULL THEN 'branch-merge'
                            WHEN change_inverse = 1 THEN 'branch-revert'
                            WHEN change_revision IS NOT NULL THEN 'branch-pick'
                            WHEN previous IS target THEN 'branch-advance'
                            ELSE 'branch-switch' END
)) BEGIN SELECT RAISE(ABORT, 'workspace move request/receipt mismatch'); END;
CREATE TRIGGER file_restore_keys BEFORE INSERT ON file_restores
WHEN NEW.state NOT IN (0, 3)
    OR EXISTS(SELECT 1 FROM operations WHERE request_key = NEW.request_key)
    OR EXISTS(SELECT 1 FROM branch_switches WHERE request_key = NEW.request_key OR (worktree = NEW.worktree AND state = 0))
    OR NOT EXISTS(SELECT 1 FROM selection WHERE worktree = NEW.worktree AND generation = NEW.generation AND root = NEW.root)
BEGIN SELECT RAISE(ABORT, 'file restore requires its exact selection and unused request key'); END;
CREATE TRIGGER file_restore_operation_keys BEFORE INSERT ON operations
WHEN EXISTS(SELECT 1 FROM file_restores WHERE request_key = NEW.request_key)
BEGIN SELECT RAISE(ABORT, 'request key belongs to a file restore'); END;
CREATE TRIGGER file_restore_switch_keys BEFORE INSERT ON branch_switches
WHEN EXISTS(SELECT 1 FROM file_restores WHERE request_key = NEW.request_key OR (worktree = NEW.worktree AND state = 0))
BEGIN SELECT RAISE(ABORT, 'file restore owns the request key or worktree'); END;
CREATE TRIGGER switch_upstream_lease BEFORE INSERT ON operations
WHEN NEW.kind = 'refresh-git' AND EXISTS(
    SELECT 1 FROM branch_switches WHERE upstream = NEW.ref_name AND state = 0
)
BEGIN SELECT RAISE(ABORT, 'upstream reserved by a pending workspace update; resume or abort it first'); END;
CREATE TABLE git_push_acks (
    request_key TEXT PRIMARY KEY REFERENCES operations(request_key)
) STRICT;
CREATE TRIGGER git_push_target BEFORE INSERT ON operations
WHEN NEW.kind = 'push-git' AND NOT EXISTS (
    SELECT 1 FROM operations observed JOIN operations binding ON binding.ref_name = observed.ref_name
        AND binding.kind = 'track-git' AND binding.after_ref_generation = 1
    WHERE observed.ref_name = NEW.push_name AND observed.after_ref_generation = NEW.push_generation
        AND observed.kind IN ('track-git', 'refresh-git')
        AND CASE WHEN NEW.push_create_branch IS NULL THEN observed.git_commit != NEW.push_oid
                 ELSE NEW.push_create_branch != binding.git_branch END
) BEGIN SELECT RAISE(ABORT, 'Git push requires a tracked observation and a distinct candidate or destination'); END;
CREATE TRIGGER git_push_ack_scope BEFORE INSERT ON git_push_acks
WHEN NOT EXISTS (SELECT 1 FROM operations WHERE request_key = NEW.request_key AND kind = 'push-git')
BEGIN SELECT RAISE(ABORT, 'Git push acknowledgement has no intent'); END;
CREATE TRIGGER git_push_acks_no_update BEFORE UPDATE ON git_push_acks BEGIN SELECT RAISE(ABORT, 'immutable Git push acknowledgement'); END;
CREATE TRIGGER git_push_acks_no_delete BEFORE DELETE ON git_push_acks BEGIN SELECT RAISE(ABORT, 'retained Git push acknowledgement'); END;
CREATE TABLE hunk_commits (
    request_key TEXT PRIMARY KEY REFERENCES operations(request_key) DEFERRABLE INITIALLY DEFERRED,
    capture_key TEXT NOT NULL REFERENCES operations(request_key),
    path BLOB NOT NULL CHECK(length(path) BETWEEN 1 AND 4096),
    numbers BLOB NOT NULL CHECK(length(numbers) BETWEEN 4 AND 4096 AND length(numbers) % 4 = 0)
) STRICT;
CREATE TRIGGER hunk_receipt_metadata BEFORE INSERT ON operations
WHEN (NEW.kind = 'commit-hunks') != EXISTS(SELECT 1 FROM hunk_commits WHERE request_key = NEW.request_key)
    OR (NEW.kind = 'commit-hunks' AND NOT EXISTS (
        SELECT 1 FROM hunk_commits h JOIN operations capture ON capture.request_key = h.capture_key
        WHERE h.request_key = NEW.request_key AND capture.kind = 'capture'
            AND capture.worktree = NEW.worktree AND capture.after_generation = NEW.before_generation
            AND capture.after_root = NEW.before_root AND capture.after_revision = NEW.before_revision
    ))
BEGIN SELECT RAISE(ABORT, 'hunk commit receipt does not match its capture'); END;
CREATE TRIGGER hunk_metadata_scope BEFORE INSERT ON hunk_commits
WHEN EXISTS(SELECT 1 FROM operations WHERE request_key = NEW.request_key)
BEGIN SELECT RAISE(ABORT, 'hunk metadata must precede its receipt'); END;
CREATE TRIGGER hunk_commits_no_update BEFORE UPDATE ON hunk_commits BEGIN SELECT RAISE(ABORT, 'immutable hunk scope'); END;
CREATE TRIGGER hunk_commits_no_delete BEFORE DELETE ON hunk_commits BEGIN SELECT RAISE(ABORT, 'retained hunk scope'); END;
CREATE TABLE capture_observations (
    request_key TEXT PRIMARY KEY REFERENCES operations(request_key) DEFERRABLE INITIALLY DEFERRED,
    witnesses BLOB NOT NULL CHECK(length(witnesses) BETWEEN 1 AND 16773120),
    checksum BLOB NOT NULL CHECK(length(checksum) = 32)
) STRICT;
CREATE TRIGGER capture_receipt_metadata BEFORE INSERT ON operations
WHEN (NEW.kind IN ('capture', 'commit-worktree')) != EXISTS(SELECT 1 FROM capture_observations WHERE request_key = NEW.request_key)
BEGIN SELECT RAISE(ABORT, 'capture observation/receipt mismatch'); END;
CREATE TRIGGER capture_observations_no_update BEFORE UPDATE ON capture_observations BEGIN SELECT RAISE(ABORT, 'immutable capture observation'); END;
CREATE TRIGGER capture_observations_no_delete BEFORE DELETE ON capture_observations BEGIN SELECT RAISE(ABORT, 'retained capture observation'); END;
CREATE TABLE git_branch_updates (
    departure TEXT PRIMARY KEY REFERENCES operations(request_key),
    arrival TEXT NOT NULL UNIQUE REFERENCES operations(request_key),
    upstream TEXT NOT NULL,
    generation INTEGER NOT NULL,
    destination_argument BLOB NOT NULL CHECK(length(destination_argument) BETWEEN 1 AND 65536),
    replay_scope BLOB CHECK(replay_scope IS NULL OR length(replay_scope) BETWEEN 176 AND 4334),
    merged INTEGER NOT NULL CHECK(merged IN (0, 1)),
    CHECK(departure != arrival),
    FOREIGN KEY(upstream, generation) REFERENCES operations(ref_name, after_ref_generation)
) STRICT;
CREATE TRIGGER git_branch_updates_no_update BEFORE UPDATE ON git_branch_updates BEGIN SELECT RAISE(ABORT, 'immutable Git branch update'); END;
CREATE TRIGGER git_branch_updates_no_delete BEFORE DELETE ON git_branch_updates BEGIN SELECT RAISE(ABORT, 'immutable Git branch update'); END;
CREATE UNIQUE INDEX operations_selection_generation ON operations(worktree, after_generation) WHERE worktree IS NOT NULL;
CREATE INDEX operations_capture_list ON operations(worktree, request_key) WHERE kind = 'capture';
CREATE UNIQUE INDEX operations_ref_generation ON operations(ref_name, after_ref_generation);
CREATE UNIQUE INDEX operations_ref_birth ON operations(ref_name) WHERE ref_name IS NOT NULL AND before_ref_generation IS NULL;
CREATE TRIGGER reference_lifecycle BEFORE INSERT ON operations
WHEN new.ref_name IS NOT NULL AND CASE
    WHEN new.kind IN ('ref-retire', 'ref-reopen') THEN NOT EXISTS (
        SELECT 1 FROM operations AS prev
        WHERE prev.ref_name = new.ref_name AND prev.after_ref_generation = new.before_ref_generation
        AND prev.after_ref_revision = new.after_ref_revision
        AND ((new.kind = 'ref-retire' AND prev.kind NOT IN ('ref-retire', 'track-git', 'refresh-git'))
             OR (new.kind = 'ref-reopen' AND prev.kind = 'ref-retire'))
    )
    ELSE EXISTS (
        SELECT 1 FROM operations AS prev
        WHERE prev.ref_name = new.ref_name AND prev.after_ref_generation = new.before_ref_generation
        AND prev.kind = 'ref-retire'
    )
END
BEGIN SELECT RAISE(ABORT, 'invalid reference retirement transition'); END;
CREATE INDEX operations_git_anchor ON operations(after_revision) WHERE kind = 'import-git';
CREATE INDEX operations_fetched_git_anchor ON operations(after_ref_revision) WHERE ref_name IS NOT NULL AND git_commit IS NOT NULL;
CREATE TRIGGER git_tracking_chain BEFORE INSERT ON operations
WHEN NEW.before_ref_generation IS NOT NULL AND (NEW.kind = 'refresh-git') != EXISTS (
    SELECT 1 FROM operations WHERE ref_name = NEW.ref_name AND after_ref_generation = NEW.before_ref_generation
        AND kind IN ('track-git', 'refresh-git')
) BEGIN SELECT RAISE(ABORT, 'Git tracking reference scope mismatch'); END;
CREATE TRIGGER git_receipt_origin BEFORE INSERT ON operations
WHEN NEW.git_commit IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM git_origins WHERE revision = coalesce(NEW.after_revision, NEW.after_ref_revision) AND commit_oid = NEW.git_commit
) BEGIN SELECT RAISE(ABORT, 'Git receipt/origin mismatch'); END;
CREATE UNIQUE INDEX operations_history_import ON operations(kind) WHERE kind = 'import-history';
CREATE TRIGGER git_origins_no_update BEFORE UPDATE ON git_origins BEGIN SELECT RAISE(ABORT, 'immutable Git origin'); END;
CREATE TRIGGER git_origins_no_delete BEFORE DELETE ON git_origins BEGIN SELECT RAISE(ABORT, 'retained Git origin'); END;
CREATE TRIGGER git_exports_no_update BEFORE UPDATE ON git_exports BEGIN SELECT RAISE(ABORT, 'immutable Git mapping'); END;
CREATE TRIGGER git_exports_no_delete BEFORE DELETE ON git_exports BEGIN SELECT RAISE(ABORT, 'retained Git mapping'); END;
CREATE TRIGGER objects_no_update BEFORE UPDATE ON objects BEGIN SELECT RAISE(ABORT, 'immutable object'); END;
CREATE TRIGGER objects_no_delete BEFORE DELETE ON objects BEGIN SELECT RAISE(ABORT, 'retained object'); END;
CREATE TRIGGER operations_no_update BEFORE UPDATE ON operations BEGIN SELECT RAISE(ABORT, 'immutable receipt'); END;
CREATE TRIGGER operations_no_delete BEFORE DELETE ON operations BEGIN SELECT RAISE(ABORT, 'retained receipt'); END;
CREATE TABLE git_branch_upstream (
    local_branch TEXT PRIMARY KEY COLLATE BINARY REFERENCES branches(name) ON UPDATE CASCADE ON DELETE CASCADE,
    binding TEXT NOT NULL REFERENCES operations(request_key)
) STRICT;
CREATE TRIGGER git_branch_upstream_insert BEFORE INSERT ON git_branch_upstream
WHEN NOT EXISTS (SELECT 1 FROM operations WHERE request_key = NEW.binding AND kind = 'track-git')
BEGIN SELECT RAISE(ABORT, 'Git branch default requires an upstream binding'); END;
CREATE TRIGGER git_branch_upstream_update BEFORE UPDATE OF binding ON git_branch_upstream
WHEN NOT EXISTS (SELECT 1 FROM operations WHERE request_key = NEW.binding AND kind = 'track-git')
BEGIN SELECT RAISE(ABORT, 'Git branch default requires an upstream binding'); END;
CREATE TABLE native_peer (
    local_branch TEXT PRIMARY KEY COLLATE BINARY REFERENCES branches(name) ON UPDATE CASCADE ON DELETE CASCADE,
    endpoint TEXT NOT NULL CHECK(length(endpoint) BETWEEN 1 AND 1024),
    config TEXT NOT NULL CHECK(length(config) BETWEEN 1 AND 4096),
    store TEXT NOT NULL CHECK(length(store) = 32 AND store NOT GLOB '*[^0123456789abcdef]*'),
    reference TEXT NOT NULL CHECK(length(CAST(reference AS BLOB)) BETWEEN 1 AND 1024)
) STRICT;
CREATE TABLE native_publications (
    principal BLOB NOT NULL CHECK(length(principal) = 32),
    client_key TEXT NOT NULL CHECK(length(CAST(client_key AS BLOB)) BETWEEN 1 AND 1024),
    intent BLOB NOT NULL CHECK(length(intent) = 32),
    name TEXT NOT NULL,
    accepted_key TEXT UNIQUE REFERENCES operations(request_key),
    stale_revision BLOB REFERENCES objects(id),
    stale_generation INTEGER CHECK(stale_generation > 0),
    stale_retired INTEGER NOT NULL DEFAULT 0 CHECK(stale_retired IN (0, 1)),
    PRIMARY KEY(principal, client_key),
    CHECK((stale_revision IS NULL) = (stale_generation IS NULL)),
    CHECK(stale_retired = 0 OR stale_revision IS NOT NULL),
    CHECK(accepted_key IS NULL OR stale_revision IS NULL)
) STRICT;
CREATE TRIGGER native_publication_scope BEFORE INSERT ON native_publications
WHEN new.accepted_key IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM operations WHERE request_key = new.accepted_key AND kind = 'sync-history' AND ref_name = new.name
) BEGIN SELECT RAISE(ABORT, 'invalid native publication receipt'); END;
CREATE TRIGGER native_publications_no_update BEFORE UPDATE ON native_publications
BEGIN SELECT RAISE(ABORT, 'immutable native publication result'); END;
CREATE TRIGGER native_publications_no_delete BEFORE DELETE ON native_publications
BEGIN SELECT RAISE(ABORT, 'retained native publication result'); END;
CREATE TABLE native_ref_lifecycle (
    principal BLOB NOT NULL CHECK(length(principal) = 32),
    client_key TEXT NOT NULL CHECK(length(CAST(client_key AS BLOB)) BETWEEN 1 AND 1024),
    accepted_key TEXT NOT NULL UNIQUE REFERENCES operations(request_key),
    PRIMARY KEY(principal, client_key)
) STRICT;
CREATE TRIGGER native_ref_lifecycle_scope BEFORE INSERT ON native_ref_lifecycle
WHEN NOT EXISTS (
    SELECT 1 FROM operations WHERE request_key = new.accepted_key AND kind IN ('ref-retire', 'ref-reopen')
) BEGIN SELECT RAISE(ABORT, 'invalid native ref lifecycle receipt'); END;
CREATE TRIGGER native_ref_lifecycle_no_update BEFORE UPDATE ON native_ref_lifecycle
BEGIN SELECT RAISE(ABORT, 'immutable native ref lifecycle result'); END;
CREATE TRIGGER native_ref_lifecycle_no_delete BEFORE DELETE ON native_ref_lifecycle
BEGIN SELECT RAISE(ABORT, 'retained native ref lifecycle result'); END;
";

fn check_request_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > MAX_REQUEST_BYTES {
        return Err(Error::Limit("request key must be 1..=1024 bytes"));
    }
    Ok(())
}
fn sync_repository_installation(directory: &Path, project: &Path) -> Result<()> {
    sync_directory(directory)?;
    sync_directory(project)
}

fn durability_fence(connection: &Connection) -> Result<()> {
    if !connection.is_autocommit() {
        return Err(Error::RecoveryRequired);
    }
    // SQLite owns all database/WAL descriptors. Opening and closing a separate
    // main-DB descriptor here would release its POSIX locks behind its back.
    // FULL syncs recovered WAL commits before backfill, then syncs the database.
    let (busy, log, checkpointed): (i64, i64, i64) =
        connection.query_row("PRAGMA main.wal_checkpoint(FULL)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if busy != 0 || log != checkpointed {
        return Err(Error::DurabilityPending);
    }
    if log < -1 {
        return Err(invalid("checkpoint frame counts"));
    }
    Ok(())
}

fn open_existing(project: &Path, flags: OpenFlags) -> Result<Connection> {
    let directory = project.join(".avc");
    require_directory(&directory)?;
    let database = directory.join("store.sqlite");
    require_file(&database)?;
    Ok(Connection::open_with_flags(database, flags)?)
}

fn require_live_format(connection: &Connection) -> Result<()> {
    require_database_format(connection, APPLICATION_ID, "unknown database format")?;
    require_wal(connection)?;
    require_repository_instance(connection)
}

fn require_database_format(
    connection: &Connection,
    application: i64,
    description: &str,
) -> Result<()> {
    let app: i64 = connection.pragma_query_value(None, "application_id", |r| r.get(0))?;
    if app != application {
        return Err(invalid(description));
    }
    let version: i64 = connection.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != SCHEMA_VERSION {
        return Err(Error::Invalid(format!(
            "unsupported physical schema {version}; expected {SCHEMA_VERSION}; automatic migration is not supported"
        )));
    }
    Ok(())
}

fn require_repository_instance(connection: &Connection) -> Result<()> {
    let valid: bool = connection.query_row(
        "SELECT length(instance) = 16 FROM repository WHERE singleton = 1",
        [],
        |r| r.get(0),
    )?;
    if !valid {
        return Err(invalid("repository instance"));
    }
    Ok(())
}

fn configure_bounds(connection: &Connection) -> Result<()> {
    connection.busy_timeout(Duration::from_secs(5))?;
    // SQLite materializes result rows before Rust can inspect their declared
    // lengths. Bound that allocation too; allow record-header/ID overhead.
    let row_limit =
        i32::try_from(MAX_BLOB_BYTES + 1024).map_err(|_| Error::Limit("SQLite row bytes"))?;
    connection.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH, row_limit)?;
    if connection.limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH)? != row_limit {
        return Err(invalid("SQLite row limit unavailable"));
    }
    Ok(())
}

fn require_wal(connection: &Connection) -> Result<()> {
    let mode: String = connection.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(invalid("SQLite WAL unavailable"));
    }
    Ok(())
}

fn configure(connection: &Connection, initialize: bool) -> Result<()> {
    configure_bounds(connection)?;
    if initialize {
        connection.pragma_update(None, "journal_mode", "WAL")?;
    }
    require_wal(connection)?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    connection.pragma_update(None, "foreign_keys", true)?;
    #[cfg(target_os = "macos")]
    {
        connection.pragma_update(None, "fullfsync", true)?;
        connection.pragma_update(None, "checkpoint_fullfsync", true)?;
        let full: bool = connection.pragma_query_value(None, "fullfsync", |r| r.get(0))?;
        let checkpoint: bool =
            connection.pragma_query_value(None, "checkpoint_fullfsync", |r| r.get(0))?;
        if !full || !checkpoint {
            return Err(invalid("SQLite fullfsync unavailable"));
        }
    }
    let sync: i64 = connection.pragma_query_value(None, "synchronous", |r| r.get(0))?;
    let foreign: bool = connection.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
    if sync != 2 || !foreign {
        return Err(invalid("SQLite FULL/foreign_keys unavailable"));
    }
    Ok(())
}

fn require_source_root(root: Id) -> Result<()> {
    if !matches!(
        root.kind,
        crate::MAP_LEAF_KIND | crate::MAP_BRANCH_KIND | crate::CONFLICT_KIND
    ) {
        return Err(invalid(
            "requires a source Map or root Conflict, not a Revision or Blob",
        ));
    }
    Ok(())
}

type StoredSelection = (Vec<u8>, i64, Option<Vec<u8>>);

fn decode_selection((root, generation, revision): StoredSelection) -> Result<Selection> {
    let root = Id::from_bytes(&root)?;
    if !matches!(
        root.kind,
        crate::MAP_LEAF_KIND | crate::MAP_BRANCH_KIND | crate::CONFLICT_KIND
    ) {
        return Err(invalid("selection requires a source root"));
    }
    let revision = revision.map(|id| Id::from_bytes(&id)).transpose()?;
    if revision.is_some_and(|id| id.kind != crate::REVISION_KIND) {
        return Err(invalid("selection revision kind"));
    }
    Ok(Selection {
        root,
        revision,
        generation: generation
            .try_into()
            .map_err(|_| invalid("negative generation"))?,
    })
}
fn selection(connection: &Connection, worktree: i64) -> Result<Selection> {
    decode_selection(connection.query_row(
        "SELECT root, generation, revision FROM selection WHERE worktree = ?1",
        [worktree],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?)
}
// `None` permits only global (ref/push) receipts. A foreign key still
// collides with this request, but never supplies a selection or its evidence.
fn receipt(connection: &Connection, key: &str, worktree: Option<i64>) -> Result<Option<Receipt>> {
    let mut statement = connection.prepare(
        "SELECT kind, before_root, before_generation, before_revision, after_root, after_generation, after_revision, undo_target, target_revision, git_commit, capture_scope, import_origins, ref_name, before_ref_generation, after_ref_generation, after_ref_revision, merge_parent, restack_scope, git_remote, git_branch, worktree, branch_name, shelf_donor FROM operations WHERE request_key = ?1",
    )?;
    let mut rows = statement.query([key])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let kind: String = row.get(0)?;
    let owner: Option<i64> = row.get(20)?;
    let global = matches!(
        kind.as_str(),
        "tag-create"
            | "import-git-tag"
            | "ref-set"
            | "ref-retire"
            | "ref-reopen"
            | "receive-history"
            | "sync-history"
            | "fetch-git"
            | "track-git"
            | "refresh-git"
            | "push-git"
    );
    if owner.is_none() != global {
        return Err(invalid("receipt worktree ownership"));
    }
    if !global && owner != worktree {
        return Err(Error::RequestKeyReuse(key.to_owned()));
    }
    let branch_action = BranchAction::from_journal(&kind);
    let git_update = matches!(kind.as_str(), "git-update-arrive" | "git-update-depart");
    let branch_name: Option<String> = row.get(21)?;
    let shelf_donor: Option<String> = row.get(22)?;
    if (kind == "shelf-prepare") != shelf_donor.is_some() {
        return Err(invalid("receipt shelf preparation source"));
    }
    let workspace_move = matches!(
        kind.as_str(),
        "branch-switch"
            | "branch-advance"
            | "branch-merge"
            | "branch-pick"
            | "branch-revert"
            | "git-advance-here"
            | "git-merge-here"
            | "git-rebase-here"
            | "restack-here"
            | "shelf-save"
            | "shelf-apply"
    );
    if (branch_action.is_some()
        || git_update
        || workspace_move
        || matches!(
            kind.as_str(),
            "merge-prepare"
                | "pick-prepare"
                | "revert-prepare"
                | "shelf-prepare"
                | "git-rebase-prepare"
                | "restack-prepare"
        ))
        != branch_name.is_some()
    {
        return Err(invalid("receipt branch attachment name"));
    }
    if kind == "push-git" {
        return Ok(Some(Receipt::GitPush(git_push::read_receipt(
            connection, key,
        )?)));
    }
    let git_commit: Option<Vec<u8>> = row.get(9)?;
    let endpoint: Option<String> = row.get(18)?;
    let branch: Option<String> = row.get(19)?;
    if matches!(
        kind.as_str(),
        "tag-create"
            | "ref-set"
            | "ref-retire"
            | "ref-reopen"
            | "receive-history"
            | "sync-history"
            | "fetch-git"
            | "track-git"
            | "refresh-git"
            | "import-git-tag"
    ) {
        for column in [1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 16, 17] {
            if !matches!(row.get_ref(column)?, rusqlite::types::ValueRef::Null) {
                return Err(invalid("reference receipt has selection-only metadata"));
            }
        }
        let upstream = match (endpoint, branch) {
            (Some(endpoint), Some(branch)) => {
                Some(crate::git::GitUpstream::new(&endpoint, &branch)?)
            }
            (None, None) => None,
            _ => return Err(invalid("incomplete Git upstream binding")),
        };
        let commit = git_commit
            .as_deref()
            .map(crate::git::GitOid::from_bytes)
            .transpose()?;
        return Ok(Some(Receipt::Ref(references::decode_receipt(
            connection,
            key,
            (row.get(12)?, row.get(13)?, row.get(14)?, row.get(15)?),
            &kind,
            commit,
            upstream,
        )?)));
    }
    if endpoint.is_some() || branch.is_some() {
        return Err(invalid("selection receipt has Git upstream metadata"));
    }
    let before = decode_selection((row.get(1)?, row.get(2)?, row.get(3)?))?;
    let after = decode_selection((row.get(4)?, row.get(5)?, row.get(6)?))?;
    let target: Option<String> = row.get(7)?;
    let revision_target: Option<Vec<u8>> = row.get(8)?;
    let capture_scope: Option<Vec<u8>> = row.get(10)?;
    let import_origins: Option<Vec<u8>> = row.get(11)?;
    let merge_parent: Option<Vec<u8>> = row.get(16)?;
    let restack_scope: Option<Vec<u8>> = row.get(17)?;
    if before.generation.checked_add(1) != Some(after.generation) {
        return Err(invalid("receipt generation step"));
    }
    if matches!(
        kind.as_str(),
        "undo" | "merge-cancel" | "pick-cancel" | "revert-cancel" | "shelf-cancel"
    ) != target.is_some()
    {
        return Err(invalid("receipt selection operation target"));
    }
    if matches!(kind.as_str(), "merge-commit" | "merge-prepare") != merge_parent.is_some() {
        return Err(invalid("receipt merge parent"));
    }
    if (kind == "restack") != restack_scope.is_some() {
        return Err(invalid("receipt restack scope"));
    }
    if matches!(
        kind.as_str(),
        "rebase" | "revert-source" | "merge-prepare" | "pick-prepare" | "revert-prepare"
    ) != revision_target.is_some()
    {
        return Err(invalid("receipt target revision"));
    }
    if (kind == "import-git") != git_commit.is_some() {
        return Err(invalid("receipt Git commit"));
    }
    if matches!(kind.as_str(), "capture" | "commit-worktree") != capture_scope.is_some() {
        return Err(invalid("receipt capture scope"));
    }
    if (kind == "import-history") != import_origins.is_some() {
        return Err(invalid("receipt history origin scope"));
    }
    if let Some(bytes) = import_origins {
        OriginScope::decode(bytes)?;
    }
    if workspace_move {
        let name = branch_name
            .ok_or_else(|| invalid("workspace move receipt has no branch"))?
            .parse()?;
        let operation = branch_switch::read_receipt(connection, key, owner, &name, before, after)?;
        if operation.as_str() != kind {
            return Err(invalid("workspace move receipt kind"));
        }
        return Ok(Some(Receipt::Selection(SelectionReceipt {
            request_key: key.to_owned(),
            operation,
            before,
            after,
        })));
    }
    if matches!(kind.as_str(), "git-rebase-prepare" | "restack-prepare") {
        let name = branch_name
            .ok_or_else(|| invalid("missing replay preparation branch"))?
            .parse()?;
        let draft = ReplayDraft::read(connection, key)?;
        draft.verify(connection, before)?;
        if (kind == "git-rebase-prepare") != draft.git.is_some()
            || before.revision != after.revision
            || before.root == after.root
        {
            return Err(invalid("invalid replay preparation receipt"));
        }
        if let Some(previous) = &draft.previous {
            let generation: i64 = connection.query_row(
                "SELECT after_generation FROM operations WHERE request_key = ?1 AND worktree = ?2 AND before_revision = ?3 AND branch_name = ?4 AND kind = ?5",
                params![previous, owner, before.revision.map(Id::to_bytes).transpose()?.as_ref().map(|id| id.as_slice()), BranchName::as_str(&name), kind],
                |row| row.get(0),
            )?;
            if generation <= 0 || generation as u64 >= before.generation {
                return Err(invalid("replay continuation predates resolution"));
            }
            draft.verify_successor(
                &ReplayDraft::read(connection, previous)?,
                connection,
                before.root,
            )?;
        } else {
            history::require_clean_selection(connection, before)?;
        }
        return Ok(Some(Receipt::Selection(SelectionReceipt {
            request_key: key.to_owned(),
            operation: Operation::ReplayPrepare {
                name,
                draft: Box::new(draft),
            },
            before,
            after,
        })));
    }
    if let Some(source) = shelf_donor {
        let name = branch_name
            .ok_or_else(|| invalid("missing shelf preparation branch"))?
            .parse()?;
        branch_switch::require_shelf_descendant(connection, &source, before)?;
        if before.revision != after.revision
            || before.root == after.root
            || before.root != history::authored_root(connection, before.revision)?
        {
            return Err(invalid("invalid shelf preparation receipt"));
        }
        return Ok(Some(Receipt::Selection(SelectionReceipt {
            request_key: key.to_owned(),
            operation: Operation::ShelfPrepare { name, source },
            before,
            after,
        })));
    }
    if matches!(kind.as_str(), "pick-prepare" | "revert-prepare") {
        let name = branch_name
            .ok_or_else(|| invalid("missing integration branch"))?
            .parse()?;
        let head = before
            .revision
            .ok_or_else(|| invalid("missing integration head"))?;
        let target = Id::from_bytes(
            &revision_target.ok_or_else(|| invalid("missing integration revision"))?,
        )?;
        let edit = if kind == "revert-prepare" {
            branch_switch::ChangeEdit::Revert(target)
        } else {
            branch_switch::ChangeEdit::Pick(target)
        };
        edit.endpoints(connection, head)?;
        if before.revision != after.revision
            || before.root == after.root
            || before.root != history::authored_root(connection, before.revision)?
        {
            return Err(invalid("invalid single-change preparation receipt"));
        }
        return Ok(Some(Receipt::Selection(SelectionReceipt {
            request_key: key.to_owned(),
            operation: edit.preparation(name),
            before,
            after,
        })));
    }
    if kind == "merge-prepare" {
        let name = branch_name
            .ok_or_else(|| invalid("missing merge branch"))?
            .parse()?;
        let parent = Id::from_bytes(&merge_parent.ok_or_else(|| invalid("missing merge parent"))?)?;
        let base = Id::from_bytes(&revision_target.ok_or_else(|| invalid("missing merge base"))?)?;
        if before.revision.is_none()
            || before.revision != after.revision
            || Some(parent) == before.revision
            || Some(base) == before.revision
            || base == parent
            || [base, parent]
                .iter()
                .any(|id| id.kind != crate::REVISION_KIND)
            || before.root != history::authored_root(connection, before.revision)?
        {
            return Err(invalid("invalid merge preparation receipt"));
        }
        return Ok(Some(Receipt::Selection(SelectionReceipt {
            request_key: key.to_owned(),
            operation: Operation::MergePrepare { name, base, parent },
            before,
            after,
        })));
    }
    let update_branch = branch_name
        .as_deref()
        .filter(|_| git_update)
        .map(str::to_owned);
    let operation = match (kind.as_str(), branch_action.zip(branch_name)) {
        (_, None)
            if git_update
                && before.root == after.root
                && before.revision.is_some()
                && before.revision == after.revision =>
        {
            Operation::GitBranchUpdate(git_update::read_update(
                connection,
                key,
                kind == "git-update-arrive",
                &update_branch.expect("validated update branch"),
            )?)
        }
        (_, Some((action, name)))
            if before.root == after.root
                && before.revision.is_some()
                && before.revision == after.revision =>
        {
            Operation::Branch {
                action,
                name: name.parse()?,
            }
        }
        ("capture", None) if before.revision == after.revision => Operation::Capture {
            scope: CaptureScope::decode(
                &capture_scope.ok_or_else(|| invalid("receipt capture scope"))?,
            )?,
        },
        ("source", None) if before.revision == after.revision => Operation::Source,
        ("commit", None)
            if before.root == after.root
                && after.revision.is_some()
                && before.revision != after.revision =>
        {
            Operation::Commit
        }
        ("commit-worktree", None)
            if before.root != after.root
                && after.revision.is_some()
                && before.revision != after.revision =>
        {
            Operation::CommitWorktree {
                scope: CaptureScope::decode(
                    &capture_scope.ok_or_else(|| invalid("receipt worktree commit scope"))?,
                )?,
            }
        }
        ("commit-hunks", None)
            if before.revision.is_some() && before.revision != after.revision =>
        {
            let authored = history::read_revision(
                connection,
                after
                    .revision
                    .ok_or_else(|| invalid("hunk commit receipt has no revision"))?,
            )?;
            if authored.root != after.root
                || authored.parents.as_slice() != before.revision.as_slice()
            {
                return Err(invalid(
                    "hunk commit receipt does not describe its authored revision",
                ));
            }
            Operation::CommitHunks {
                scope: hunk_commit::read_scope(connection, key)?,
            }
        }
        ("merge-commit", None)
            if before.root == after.root
                && before.revision.is_some()
                && after.revision.is_some()
                && before.revision != after.revision =>
        {
            let parent =
                Id::from_bytes(&merge_parent.ok_or_else(|| invalid("receipt merge parent"))?)?;
            if parent.kind != crate::REVISION_KIND || Some(parent) == before.revision {
                return Err(invalid("receipt merge parent kind or duplicate"));
            }
            Operation::MergeCommit { parent }
        }
        ("amend", None)
            if before.root == after.root
                && before.revision.is_some()
                && after.revision.is_some()
                && before.revision != after.revision =>
        {
            Operation::Amend
        }
        ("revert-source", None)
            if before.revision.is_some()
                && before.revision == after.revision
                && before.root != after.root =>
        {
            let target = Id::from_bytes(
                &revision_target.ok_or_else(|| invalid("receipt reverted revision"))?,
            )?;
            if history::read_revision(connection, target)?.parents.len() != 1 {
                return Err(invalid(
                    "receipt reverted revision must have one native parent",
                ));
            }
            Operation::RevertSource { target }
        }
        ("rebase", None) if before.revision.is_some() && after.revision.is_some() => {
            let onto =
                Id::from_bytes(&revision_target.ok_or_else(|| invalid("receipt rebase target"))?)?;
            if onto.kind != crate::REVISION_KIND {
                return Err(invalid("receipt rebase target kind"));
            }
            Operation::Rebase { onto }
        }
        ("restack", None) => {
            let scope = RestackScope::decode(
                restack_scope.ok_or_else(|| invalid("receipt restack scope"))?,
            )?;
            scope.check_endpoints(before, after)?;
            scope.operation()
        }
        ("select", None) => {
            let revision = after
                .revision
                .ok_or_else(|| invalid("selection receipt has no target revision"))?;
            Operation::Select { revision }
        }
        (
            "merge-cancel" | "pick-cancel" | "revert-cancel" | "shelf-cancel" | "git-rebase-cancel"
            | "restack-cancel",
            None,
        ) if before.revision.is_some() && before.revision == after.revision => {
            let preparation =
                target.ok_or_else(|| invalid("missing cancelled integration preparation"))?;
            let draft = branch_switch::read_preparation(
                connection,
                owner.expect("selection receipt"),
                &preparation,
            )?;
            let expected = match kind.as_str() {
                "merge-cancel" => branch_switch::DraftKind::Merge,
                "pick-cancel" => branch_switch::DraftKind::Pick,
                "revert-cancel" => branch_switch::DraftKind::Revert,
                "git-rebase-cancel" => branch_switch::DraftKind::GitRebase,
                "restack-cancel" => branch_switch::DraftKind::Restack,
                _ => branch_switch::DraftKind::Shelf,
            };
            if branch_switch::DraftKind::of(&draft.operation) != Some(expected)
                || branch_switch::draft_basis(connection, &draft)? != after.root
                || draft.before.revision != after.revision
                || draft.after.generation > before.generation
            {
                return Err(invalid("cancellation receipt mismatches its preparation"));
            }
            expected.cancellation(&preparation)
        }
        ("undo", None) => {
            let target = target.ok_or_else(|| invalid("receipt undo target"))?;
            check_request_key(&target)?;
            Operation::Undo { target }
        }
        ("import-history", None) if before.generation == 0 && before.revision.is_none() => {
            Operation::ImportHistory
        }
        ("import-git", None)
            if before.generation == 0 && before.revision.is_none() && after.revision.is_some() =>
        {
            Operation::ImportGit {
                commit: crate::git::GitOid::from_bytes(
                    &git_commit.ok_or_else(|| invalid("receipt Git commit"))?,
                )?,
            }
        }
        _ => return Err(invalid("receipt operation")),
    };
    Ok(Some(Receipt::Selection(SelectionReceipt {
        request_key: key.to_owned(),
        operation,
        before,
        after,
    })))
}

fn selection_receipt_value(prior: Option<Receipt>, key: &str) -> Result<Option<SelectionReceipt>> {
    match prior {
        Some(Receipt::Selection(prior)) => Ok(Some(prior)),
        Some(Receipt::Ref(_) | Receipt::GitPush(_)) => Err(Error::RequestKeyReuse(key.to_owned())),
        None => Ok(None),
    }
}

fn selection_receipt(
    connection: &Connection,
    key: &str,
    worktree: i64,
) -> Result<Option<SelectionReceipt>> {
    selection_receipt_value(receipt(connection, key, Some(worktree))?, key)
}

fn insert_objects(
    connection: &Connection,
    records: impl IntoIterator<Item = (Id, Vec<u8>)>,
) -> Result<()> {
    for (id, payload) in records {
        // Do not accept corrupt dedup winners or overwrite immutable objects.
        if let Some(stored) = read_object_optional(connection, id)? {
            if stored != payload {
                return Err(invalid("object collision"));
            }
        } else {
            connection.execute(
                "INSERT INTO objects VALUES (?1, ?2, ?3)",
                params![id.to_bytes()?.as_slice(), payload.len() as i64, payload],
            )?;
        }
    }
    Ok(())
}

fn encode_bounded(object: &Object) -> Result<Vec<u8>> {
    if let Object::Blob(bytes) = object {
        bounded_object_length(crate::BLOB_KIND, bytes.len() as u64)?;
        return Ok(bytes.clone());
    }
    let payload = object.encode()?;
    bounded_length(payload.len() as u64)?;
    Ok(payload)
}
fn bounded_length(length: u64) -> Result<usize> {
    check_object_length(length, MAX_OBJECT_BYTES)
}
pub(crate) const fn object_byte_limit(kind: u8) -> usize {
    if kind == crate::BLOB_KIND {
        MAX_BLOB_BYTES
    } else {
        MAX_OBJECT_BYTES
    }
}
fn bounded_object_length(kind: u8, length: u64) -> Result<usize> {
    check_object_length(length, object_byte_limit(kind))
}
fn check_object_length(length: u64, maximum: usize) -> Result<usize> {
    if length > maximum as u64 {
        return Err(Error::Limit("object bytes"));
    }
    Ok(length as usize)
}
fn budget(total: &mut usize, length: usize) -> Result<()> {
    *total = total
        .checked_add(length)
        .ok_or(Error::Limit("closure bytes"))?;
    if *total > MAX_CLOSURE_BYTES {
        return Err(Error::Limit("closure bytes"));
    }
    Ok(())
}

/// Walk only owning references, never Engine::objects() (which includes orphans).
fn collect_closure(
    roots: impl IntoIterator<Item = Id>,
    fetch: impl FnMut(Id) -> Result<Vec<u8>>,
) -> Result<BTreeMap<Id, Vec<u8>>> {
    let mut fetch = fetch;
    gather_closure(
        roots,
        |id| fetch(id).map(|payload| (payload.len(), payload)),
        |id, payload| Ok(owning_refs(&Object::decode(id, payload)?)),
    )
}

/// Collect each owning record exactly once, within the materialization bounds.
fn gather_closure<T>(
    roots: impl IntoIterator<Item = Id>,
    mut fetch: impl FnMut(Id) -> Result<(usize, T)>,
    mut references: impl FnMut(Id, &T) -> Result<Vec<Id>>,
) -> Result<BTreeMap<Id, T>> {
    let mut records = BTreeMap::new();
    walk_closure(roots, MAX_CLOSURE_BYTES, |id| {
        let (length, record) = fetch(id)?;
        let refs = references(id, &record)?;
        records.insert(id, record);
        Ok((length, refs))
    })?;
    Ok(records)
}

fn walk_closure(
    roots: impl IntoIterator<Item = Id>,
    mut remaining_bytes: usize,
    mut visit: impl FnMut(Id) -> Result<(usize, Vec<Id>)>,
) -> Result<()> {
    let mut discovered: BTreeSet<_> = roots.into_iter().collect();
    if discovered.len() > MAX_OBJECTS {
        return Err(Error::Limit("closure objects"));
    }
    let mut pending: Vec<_> = discovered.iter().copied().collect();
    while let Some(id) = pending.pop() {
        let (length, children) = visit(id)?;
        remaining_bytes = remaining_bytes
            .checked_sub(bounded_object_length(id.kind, length as u64)?)
            .ok_or(Error::Limit("closure bytes"))?;
        for child in children {
            if discovered.insert(child) {
                if discovered.len() > MAX_OBJECTS {
                    return Err(Error::Limit("closure objects"));
                }
                pending.push(child);
            }
        }
    }
    Ok(())
}

fn entry_ref(entry: &Entry) -> Option<Id> {
    match entry {
        Entry::File { blob, .. } | Entry::Symlink(blob) => Some(*blob),
        Entry::Directory(id) | Entry::Conflict(id) => Some(*id),
        Entry::Absent => None,
    }
}
fn owning_refs(object: &Object) -> Vec<Id> {
    match object {
        Object::Blob(_) => Vec::new(),
        Object::Map(Node::Leaf(entries)) => {
            entries.iter().filter_map(|(_, e)| entry_ref(e)).collect()
        }
        Object::Map(Node::Branch {
            terminal, children, ..
        }) => terminal
            .iter()
            .filter_map(entry_ref)
            .chain(children.values().copied())
            .collect(),
        Object::Conflict(c) => c
            .positive
            .iter()
            .chain(&c.negative)
            .filter_map(|(e, _)| entry_ref(e))
            .collect(),
        Object::Revision(r) => std::iter::once(r.root)
            .chain(r.parents.iter().copied())
            .collect(),
    }
}

fn read_object_optional(connection: &Connection, id: Id) -> Result<Option<Vec<u8>>> {
    with_verified_object_payload(connection, id, |payload| Ok(payload.to_vec()))
}

/// Read a retained row without allocating an owned payload just to compare it
/// against a candidate. A framed blob has no grammar beyond its typed hash.
fn with_verified_object_payload<T>(
    connection: &Connection,
    id: Id,
    use_payload: impl FnOnce(&[u8]) -> Result<T>,
) -> Result<Option<T>> {
    with_object_payload(connection, id, |payload| {
        if id.kind == crate::BLOB_KIND {
            Object::verify_blob(id, payload)?;
        } else {
            check_object_dependencies(connection, &Object::decode(id, payload)?)?;
        }
        use_payload(payload)
    })
}

fn check_object_dependencies(connection: &Connection, object: &Object) -> Result<()> {
    // A caller reading a single object must still check each direct dependency
    // exists. Never treat damage as a missing admission slot.
    for reference in owning_refs(object) {
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM objects WHERE id = ?1)",
            [reference.to_bytes()?.as_slice()],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(Error::MissingObject(reference));
        }
    }
    Ok(())
}

/// Check the row framing before using its borrowed payload. Callers must
/// validate object identity and dependency presence before trusting the result.
fn with_object_payload<T>(
    connection: &Connection,
    id: Id,
    use_payload: impl FnOnce(&[u8]) -> Result<T>,
) -> Result<Option<T>> {
    let mut statement = connection.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
    query_payload(&mut statement, id, use_payload)
}

/// Authenticate a stored object for graph walks that only need metadata.
/// Blob facts bind identity and length without keeping payloads in the view.
fn read_graph_record(
    statement: &mut rusqlite::Statement<'_>,
    id: Id,
) -> Result<crate::engine::GraphRecord<Object>> {
    query_payload(statement, id, |raw| decode_graph_record(id, raw))?
        .ok_or(Error::MissingObject(id))
}

fn decode_graph_record(id: Id, raw: &[u8]) -> Result<crate::engine::GraphRecord<Object>> {
    use crate::engine::{DecodedObject, GraphRecord};
    if id.kind == crate::BLOB_KIND {
        Ok(GraphRecord::blob(id, raw)?)
    } else {
        Ok(DecodedObject::decode(id, raw)?.into())
    }
}

fn query_payload<T>(
    statement: &mut rusqlite::Statement<'_>,
    id: Id,
    use_payload: impl FnOnce(&[u8]) -> Result<T>,
) -> Result<Option<T>> {
    let mut rows = statement.query([id.to_bytes()?.as_slice()])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some(use_payload(checked_payload(id, row, 0, 1)?)?))
}
fn checked_payload<'a>(
    id: Id,
    row: &'a rusqlite::Row<'_>,
    length: usize,
    payload: usize,
) -> Result<&'a [u8]> {
    let length: i64 = row.get(length)?;
    let length = bounded_object_length(
        id.kind,
        u64::try_from(length).map_err(|_| invalid("object length"))?,
    )?;
    let rusqlite::types::ValueRef::Blob(payload) = row.get_ref(payload)? else {
        return Err(invalid("object payload storage type"));
    };
    if payload.len() != length {
        return Err(invalid("object payload length"));
    }
    Ok(payload)
}
fn require_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(Error::AlreadyExists(path.to_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}
fn require_file(path: &Path) -> Result<()> {
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(invalid("expected regular file, not symlink"));
    }
    Ok(())
}
fn require_directory(path: &Path) -> Result<()> {
    if !fs::symlink_metadata(path)?.file_type().is_dir() {
        return Err(invalid("expected directory, not symlink"));
    }
    Ok(())
}
fn files_error(path: &Path, error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        Error::AlreadyExists(path.to_owned())
    } else {
        error.into()
    }
}

fn install_standalone(staged: tempfile::TempPath, output: &Path) -> Result<()> {
    sync_standalone_file(&staged)?;
    staged
        .persist_noclobber(output)
        .map_err(|e| files_error(output, e.error))?;
    sync_directory(parent(output))?;
    sync_standalone_file(output)
}

fn sync_standalone_file(path: &Path) -> Result<()> {
    sync_file(&fs::OpenOptions::new().write(true).open(path)?)
}

fn sync_file(file: &File) -> Result<()> {
    file.sync_all()?;
    #[cfg(target_os = "macos")]
    rustix::fs::fcntl_fullfsync(file).map_err(std::io::Error::from)?;
    Ok(())
}
fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod fault_tests;
#[cfg(test)]
mod restack_tests;

#[cfg(test)]
mod crash_tests {
    use super::*;
    use crate::engine::Edit;
    use std::process::Command;

    fn candidate() -> (Engine, Id) {
        let mut engine = Engine::new();
        let empty = engine.empty().unwrap();
        // Fixed fixture payload (matches fault_tests): identical bytes in every
        // storage variant, so only physical placement may differ.
        let blob = engine.blob(vec![7; 8192]).unwrap();
        let root = engine
            .edit(
                empty,
                &[Edit {
                    path: vec![b"payload".to_vec()],
                    expected: Entry::Absent,
                    value: Entry::File {
                        blob,
                        executable: false,
                    },
                }],
            )
            .unwrap();
        (engine, root)
    }

    #[test]
    fn request_preparation_keeps_one_snapshot_during_identical_commit() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::mpsc;
        let project = tempfile::tempdir().unwrap();
        let repo = Repository::init(project.path()).unwrap();
        let before = repo.status().unwrap();
        let mut writer = Repository::open(project.path()).unwrap();
        let (engine, root) = candidate();
        let (start, waiting) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            waiting.recv().unwrap();
            let receipt = writer.commit_source(&engine, root, 0, "same").unwrap();
            finished.send(receipt.clone()).unwrap();
            receipt
        });
        let mut fired = false;
        repo.connection
            .authorizer(Some(move |context: AuthContext<'_>| {
                if !fired
                    && matches!(
                        context.action,
                        AuthAction::Read {
                            table_name: "selection",
                            ..
                        }
                    )
                {
                    fired = true;
                    start.send(()).unwrap();
                    done.recv().unwrap();
                }
                Authorization::Allow
            }))
            .unwrap();
        // Receipt absence is read first; authorizer pauses just before reading
        // selection, while the identical request commits on another connection.
        let selected = repo.preparation_base(0, "same").unwrap();
        assert_eq!(selected, before);
        let committed = worker.join().unwrap();
        assert_eq!(
            repo.receipt("same").unwrap().unwrap(),
            Receipt::Selection(committed)
        );
        assert_eq!(repo.preparation_base(0, "same").unwrap(), before);
    }

    // The only fault hooks are SQLite hooks on this test's private connection.
    // process::exit bypasses Connection destructors and SQLite close.
    #[test]
    fn crash_child() {
        let Some(path) = std::env::var_os("AVC_TEST_CRASH_PROJECT") else {
            return;
        };
        let phase = std::env::var("AVC_TEST_CRASH_PHASE").unwrap();
        let mut repo = Repository::open(Path::new(&path)).unwrap();
        if phase == "before" {
            repo.connection
                .commit_hook(Some(|| -> bool { std::process::exit(86) }))
                .unwrap();
        } else {
            repo.connection
                .wal_hook(Some(|_, _| std::process::exit(87)));
        }
        let (engine, root) = candidate();
        repo.commit_source(&engine, root, 0, "crash-request")
            .unwrap();
        panic!("fault hook did not terminate child");
    }

    #[test]
    fn process_crash_before_and_after_commit() {
        for (phase, code, generation) in [("before", 86, 0), ("after", 87, 1)] {
            let project = tempfile::tempdir().unwrap();
            let initial = Repository::init(project.path()).unwrap().status().unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "repository::crash_tests::crash_child",
                    "--nocapture",
                ])
                .env("AVC_TEST_CRASH_PROJECT", project.path())
                .env("AVC_TEST_CRASH_PHASE", phase)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(code));
            let mut repo = Repository::open(project.path()).unwrap();
            let (selected, restored) = repo.load().unwrap();
            assert_eq!(selected.generation, generation);
            let (engine, root) = candidate();
            if generation == 0 {
                assert_eq!(selected, initial);
                assert!(repo.receipt("crash-request").unwrap().is_none());
                let count: i64 = repo
                    .connection
                    .query_row("SELECT count(*) FROM objects", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(count, 1);
            } else {
                assert_eq!(selected.root, root);
                assert!(restored.read(root, &[b"payload".to_vec()]).is_ok());
                let Receipt::Selection(prior) = repo.receipt("crash-request").unwrap().unwrap()
                else {
                    panic!("expected selection receipt");
                };
                assert_eq!(
                    repo.commit_source(&Engine::new(), root, 0, "crash-request")
                        .unwrap(),
                    prior
                );
            }
            // Pre-commit payload inserts roll back; post-commit retry does not
            // advance the generation or repeat the effect.
            assert_eq!(
                repo.commit_source(&engine, root, 0, "crash-request")
                    .unwrap()
                    .after
                    .generation,
                1
            );
        }
    }
}
