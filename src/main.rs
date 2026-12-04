//! Thin experimental CLI; source selection and authored history are explicit.
use avc::engine::{Difference, Edit, Engine};
use avc::git::{
    ForeignChange, ForeignCommitMetadata, ForeignView, GitBinding, GitHttpsOptions, GitUpstream,
    push_foreign,
};
use avc::repository::BranchAdvanceBasis;
use avc::repository::{
    BranchAction, BranchLocation, BranchName, BranchNameChange, BranchNameReceipt, CaptureScope,
    GitPushObservation, GitPushReceipt, GitPushRequest, GitPushResult, GitUpdateMode,
    HunkSelection, InspectedSource, LiveComparison, RefName, RefOperation, RefReceipt, RefState,
    RefValue, Repository, RetainedReview, ReviewSource, ScopedLiveReview, Selection,
    SelectionReceipt, SourceAt, SourceEdit, SourceInputKind, SourceResolution, StatusInspection,
    WorkspacePathState,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use avc::repository::{NativeFetchTarget, NativePublication, TlsPeer, serve_native};
use avc::{Entry, Id, Object};
use std::{
    borrow::Cow,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use usage_rs::{Args, Cli, Subcommands};

mod project;
use project::Project;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

// Command output is fallible: a closed pipe must not panic after an operation
// committed, or interrupt the reporting of an already recovered receipt.
macro_rules! outln {
    ($($arg:tt)*) => { writeln!(std::io::stdout(), $($arg)*) };
}
macro_rules! errln {
    ($($arg:tt)*) => { writeln!(std::io::stderr(), $($arg)*) };
}

/// Experimental native version control. Unreleased format; keep independent backups.
#[derive(Cli)]
#[usage(bin = "avc", version)]
struct CommandLine {
    /// Exact project directory; otherwise use the nearest enclosing .avc.
    #[usage(long, global)]
    repository: Option<PathBuf>,
    /// Explicitly opt into experimental repository mutations.
    #[usage(long, global)]
    experimental: bool,
    #[usage(subcommand)]
    command: Command,
}
#[derive(Subcommands)]
enum Command {
    Init(InitArgs),
    Clone(NativeClone),
    Fetch(NativeFetch),
    Pull(NativePull),
    Push(NativePush),
    Peer(NativePeerCommands),
    PushStatus(NativePushStatus),
    Serve(NativeServe),
    Status(StatusArgs),
    Show(Show),
    Diff(Diff),
    Verify(Verify),
    Export(Export),
    Import(Import),
    Backup(Backups),
    Restore(Restore),
    Shelf(Shelves),
    Recover(Recover),
    Receipt(ReceiptArgs),
    Ref(References),
    Source(Source),
    Commit(Commit),
    Capture(Capture),
    /// Amend the current commit from saved source, not working files.
    Amend(Amend),
    Merge(NativeMerge),
    /// Apply one exact native change as a new commit in this editor folder.
    CherryPick(SingleChange),
    /// Reverse one exact authored ancestor as a new commit in this editor folder.
    Revert(SingleChange),
    Rebase(Rebase),
    Restack(Restack),
    Git(Git),
    History(History),
    Worktree(Worktrees),
    Branch(Branches),
    Log(Log),
    Blame(Blame),
}
/// Initialize without reading or changing existing project files.
#[derive(Args)]
struct InitArgs;
/// Clone one complete native reference from a local project or authenticated peer.
#[derive(Args)]
struct NativeClone {
    peer: PathBuf,
    destination: PathBuf,
    /// Source reference to clone.
    #[usage(long, name = "ref", default = "main")]
    name: RefName,
    /// Require the source reference to point to this exact revision.
    #[usage(long)]
    revision: Option<Id>,
    /// Client certificate, key and CA config for an avc+https:// peer.
    #[usage(long)]
    tls_config: Option<PathBuf>,
    /// Require this exact TLS peer store ID, as printed by ref list --peer.
    #[usage(long, requires("--tls-config"))]
    store: Option<String>,
    /// Clone a separate published checkpoint, then require a delta to the requested tip.
    #[usage(long, requires("--tls-config"))]
    base_ref: Option<RefName>,
    /// Use this exact ancestor as a checkpoint, or require it at --base-ref.
    #[usage(long, requires("--tls-config"))]
    base_revision: Option<Id>,
    /// Let the TLS peer choose a checkpoint if the full archive is too large.
    #[usage(
        long,
        requires("--tls-config"),
        conflicts("--base-ref", "--base-revision")
    )]
    auto_checkpoint: bool,
}
/// Fetch a native reference without touching working files.
#[derive(Args)]
struct NativeFetch {
    /// Explicit peer path or endpoint. Omit to use the configured peer.
    peer: Option<PathBuf>,
    #[usage(long, name = "ref")]
    name: Option<RefName>,
    /// Local reference to create or fast-forward (required with an explicit peer).
    #[usage(long)]
    into: Option<RefName>,
    #[usage(flatten)]
    pin: NativeSyncPin,
    /// Client certificate, key and CA config for an avc+https:// peer.
    #[usage(long)]
    tls_config: Option<PathBuf>,
}
/// Fetch and fast-forward the branch you're working on, or integrate explicitly.
#[derive(Args)]
struct NativePull {
    /// Explicit peer path or endpoint. Omit to use the configured peer.
    peer: Option<PathBuf>,
    #[usage(long, name = "ref")]
    name: Option<RefName>,
    /// Local incoming ref for an explicit peer (default: incoming/<ref>).
    #[usage(long)]
    into: Option<RefName>,
    /// Client certificate, key and CA config for an avc+https:// peer.
    #[usage(long)]
    tls_config: Option<PathBuf>,
    /// Merge divergent history instead of stopping after fetch.
    #[usage(long, requires("--message"))]
    merge: bool,
    /// With --merge or --rebase, save conflicts without changing live files or the branch tip.
    #[usage(long)]
    prepare: bool,
    /// Replay your unpublished linear commits on the fetched tip if histories diverged.
    #[usage(long, conflicts("--merge"))]
    rebase: bool,
    /// Message to use if a merge revision is needed.
    #[usage(short, long, requires("--merge"))]
    message: Option<String>,
    /// Merge author, supplied explicitly or through AVC_AUTHOR.
    #[usage(long, requires("--merge"))]
    author: Option<String>,
}
/// Serve one native repository with explicit certificate grants for reading and publishing.
#[derive(Args)]
struct NativeServe {
    /// Listener address, TLS identity, trusted client CA and reader allowlist.
    #[usage(long)]
    tls_config: PathBuf,
}
/// Push an authored revision to an independent local project or authenticated peer.
#[derive(Args)]
struct NativePush {
    /// Explicit peer path or endpoint. Omit to use the configured peer.
    peer: Option<PathBuf>,
    /// Peer reference to create or fast-forward. The peer's working files are unchanged.
    #[usage(long, name = "ref")]
    name: Option<RefName>,
    #[usage(flatten)]
    pin: NativeSyncPin,
    /// Client certificate, key and CA config for an avc+https:// peer.
    #[usage(long)]
    tls_config: Option<PathBuf>,
    /// Exact remote store ID. Required when replaying a TLS publication with --request-key.
    #[usage(long)]
    store: Option<String>,
    /// Replay a network push that printed --delta. Requires the original exact lease.
    #[usage(long)]
    delta: bool,
}
/// Configure the native TLS peer for the branch you're working on.
#[derive(Args)]
struct NativePeerCommands {
    #[usage(subcommand)]
    command: NativePeerCommand,
}
#[derive(Subcommands)]
enum NativePeerCommand {
    Add(NativePeerAdd),
    /// Show this branch's configured peer without contacting it.
    Show,
    /// Forget this branch's peer, preserving all refs and history.
    Remove,
}
/// Authenticate an endpoint and remember its exact store and ref.
#[derive(Args)]
struct NativePeerAdd {
    endpoint: String,
    /// Remote ref (defaults to the current local branch name).
    #[usage(long, name = "ref")]
    name: Option<RefName>,
    #[usage(long)]
    tls_config: PathBuf,
}
/// Look up a network push result using the original certificate and request key.
#[derive(Args)]
struct NativePushStatus {
    peer: PathBuf,
    #[usage(long)]
    tls_config: PathBuf,
    #[usage(long)]
    store: String,
    #[usage(long)]
    request_key: String,
}
#[derive(Args)]
struct NativeSyncPin {
    /// Exact candidate revision. Required with --expect or --request-key.
    #[usage(long)]
    revision: Option<Id>,
    /// Exact destination lease: 'absent' or GENERATION:REVISION. For an explicit request, use all three pin flags.
    #[usage(long)]
    expect: Option<String>,
    /// Retry exactly the same operation on the same store.
    #[usage(long)]
    request_key: Option<String>,
}
/// Manage working directories that share native storage.
#[derive(Args)]
struct Worktrees {
    #[usage(subcommand)]
    command: WorktreeCommand,
}
#[derive(Subcommands)]
enum WorktreeCommand {
    Add(WorktreeAdd),
}
/// Open a new working directory without changing this one.
#[derive(Args)]
struct WorktreeAdd {
    /// New directory; its parent must already exist outside an AVC project.
    path: PathBuf,
    /// Exact starting revision (default: the current authored revision, not saved edits).
    #[usage(long)]
    revision: Option<Id>,
    /// Start at a detached local branch and attach it in the new directory.
    #[usage(long, conflicts("--revision"))]
    branch: Option<BranchName>,
}
/// Manage local branch tips and their worktree attachments.
#[derive(Args)]
struct Branches {
    #[usage(subcommand)]
    command: BranchCommand,
}
#[derive(Subcommands)]
enum BranchCommand {
    /// Create and attach a branch at the current authored revision.
    New(BranchTarget),
    Create(BranchCreate),
    /// Attach an available branch at this worktree's authored revision.
    Attach(BranchTarget),
    /// Freeze the current branch at its tip without changing files.
    Detach(BranchDetach),
    /// Free a branch held by a lost linked directory. Run in the primary project.
    Release(BranchTarget),
    Rename(BranchRename),
    Delete(BranchDelete),
    /// Show a recorded branch creation, rename or deletion.
    Receipt(ReceiptArgs),
    /// Switch branches in this directory without discarding local edits.
    Switch(BranchTarget),
    /// Fast-forward the branch you're working on to an exact native revision.
    Advance(BranchAdvance),
    /// Finish an interrupted switch if files still match its recorded states.
    Resume(BranchDetach),
    /// Keep the old branch selected without changing any live or escrow files.
    Abort(BranchDetach),
    List(BranchList),
    Path(BranchPath),
}
#[derive(Args)]
struct BranchTarget {
    name: BranchName,
}
/// Create a detached branch at an exact revision without changing files.
#[derive(Args)]
struct BranchCreate {
    name: BranchName,
    revision: Id,
    /// Retry a previous creation using its printed request key.
    #[usage(long)]
    request_key: Option<String>,
}
/// Rename a detached branch without changing the tip or files.
#[derive(Args)]
struct BranchRename {
    name: BranchName,
    to: BranchName,
    /// Retry a previous rename using its printed request key.
    #[usage(long)]
    request_key: Option<String>,
}
/// Delete a detached branch whose tip is in the current branch's history.
#[derive(Args)]
struct BranchDelete {
    name: BranchName,
    /// Retry a previous deletion using its printed request key.
    #[usage(long)]
    request_key: Option<String>,
}
#[derive(Args)]
struct BranchDetach;
#[derive(Args)]
struct BranchAdvance {
    revision: Id,
    /// Retry a previous advance using its printed request key.
    #[usage(long)]
    request_key: Option<String>,
}
/// Print the verified directory of an attached branch.
#[derive(Args)]
struct BranchPath {
    name: BranchName,
    /// Print exact path bytes followed by a NUL, for scripts.
    #[usage(long)]
    print0: bool,
}
/// List local branches and where they are attached.
#[derive(Args)]
struct BranchList {
    /// Start after this name (exclusive).
    #[usage(long)]
    after: Option<BranchName>,
    /// Maximum number of branches to print (1–1,000).
    #[usage(long, default = "100")]
    limit: usize,
}
/// Show the current branch, saved changes, edits on disk, and untracked paths.
#[derive(Args)]
struct StatusArgs {
    /// Show exact source and revision IDs, selection generation, and scan details.
    #[usage(long)]
    verbose: bool,
    /// Inspect explicit paths, including new files (default scope: the whole directory).
    #[usage(long)]
    worktree: bool,
    /// Inspect tracked paths only, even with --worktree. Takes no paths.
    #[usage(long, conflicts("--no-worktree"))]
    tracked: bool,
    /// Show saved changes without reading live files.
    #[usage(long, conflicts("--worktree", "--from"))]
    no_worktree: bool,
    /// Directory to scan (default: the repository project directory).
    #[usage(long)]
    from: Option<PathBuf>,
    /// Relative files or directory scopes, recursive, without ignore rules (default: .).
    #[usage(requires("--worktree"), conflicts("--tracked"))]
    paths: Vec<PathBuf>,
}
/// Inspect exact source without a checkout. Omit path to list the root.
#[derive(Args)]
struct Show {
    /// Read an exact source root instead of the current saved source.
    #[usage(long, conflicts("--revision"))]
    root: Option<Id>,
    /// Read the source of an exact authored revision.
    #[usage(long)]
    revision: Option<Id>,
    /// Read the exact bytes of a file or symlink term listed by this conflict.
    #[usage(long, conflicts("--path-only"))]
    variant: Option<Id>,
    /// Read one file or symlink; verify its map route and bytes, not the rest of the source.
    #[usage(long)]
    path_only: bool,
    path: Option<String>,
}
impl Show {
    fn at(&self) -> SourceAt {
        if let Some(revision) = self.revision {
            SourceAt::Revision(revision)
        } else if let Some(root) = self.root {
            SourceAt::Root(root)
        } else {
            SourceAt::Saved
        }
    }
}
/// Review disk edits, saved changes, a commit, or two exact sources.
#[derive(Args)]
struct Diff {
    #[usage(conflicts("--capture", "--saved", "--shelf", "--commit"))]
    left: Option<Id>,
    #[usage(conflicts("--capture", "--saved", "--shelf", "--commit"))]
    right: Option<Id>,
    /// Review a commit against its first parent (default: the current commit).
    #[usage(
        long,
        value_name = "REVISION",
        conflicts("--capture", "--saved", "--shelf")
    )]
    commit: Option<Option<Id>>,
    /// Compare this capture to its authored parent (or empty source if unborn).
    #[usage(long, conflicts("--saved", "--shelf"))]
    capture: Option<String>,
    /// Compare saved source to the last commit without scanning live files.
    #[usage(long, conflicts("--shelf"))]
    saved: bool,
    /// Compare this retained shelf to its original authored source.
    #[usage(long)]
    shelf: Option<String>,
    /// Include changed lines when using --capture, --shelf, or explicit roots.
    #[usage(long)]
    text: bool,
    /// Number exact text hunks in a captured file for commit --hunk.
    #[usage(long, requires("--capture", "--path"))]
    hunks: bool,
    /// Limit the comparison to one source path or subtree.
    #[usage(long)]
    path: Option<PathBuf>,
}
/// Verify the selected source or an explicit source/revision owning closure.
#[derive(Args)]
struct Verify {
    #[usage(long)]
    root: Option<Id>,
    /// Check SQLite and all retained native object rows, without making a backup.
    #[usage(long, conflicts("--root"))]
    storage: bool,
}
/// Export exact source, or selected native history with --history.
#[derive(Args)]
struct Export {
    /// Include selected source, authored head and its complete native ancestry.
    #[usage(long, conflicts("--root"))]
    history: bool,
    /// Write AVCHIS04 with blobs up to 32 MiB; requires the experimental large-blob build.
    #[usage(long, requires("--history"))]
    large_blobs: bool,
    /// Use the exact after-selection of a committed capture, rather than the current selection.
    #[usage(long, requires("--history"))]
    capture: Option<String>,
    #[usage(long)]
    root: Option<Id>,
    #[usage(long)]
    output: PathBuf,
}
/// Restore source (or --history) into an untouched initialized store.
#[derive(Args)]
struct Import {
    /// Require selected-history framing; never infer history from source-only input.
    #[usage(long)]
    history: bool,
    /// Read only AVCHIS04; requires the experimental large-blob build.
    #[usage(long, requires("--history"))]
    large_blobs: bool,
    #[usage(long)]
    input: PathBuf,
    #[usage(long)]
    request_key: String,
}
/// Back up and restore the complete local database, not working files.
#[derive(Args)]
struct Backups {
    #[usage(subcommand)]
    command: BackupCommand,
}
#[derive(Subcommands)]
enum BackupCommand {
    Create(BackupCreate),
    Restore(BackupRestore),
}
/// Save a checked same-schema database snapshot to a new standalone file.
#[derive(Args)]
struct BackupCreate {
    #[usage(long)]
    output: PathBuf,
}
/// Restore a trusted local backup into an exclusively new project directory.
#[derive(Args)]
struct BackupRestore {
    #[usage(long)]
    input: PathBuf,
    #[usage(long)]
    to: PathBuf,
}
/// Materialize source in a new directory, or restore one file in this worktree.
#[derive(Args)]
struct Restore {
    /// Exact source root. Defaults to selected source unless --revision is given.
    #[usage(long)]
    root: Option<Id>,
    /// Use this exact authored revision as the source, without selecting it.
    #[usage(long, conflicts("--root"))]
    revision: Option<Id>,
    #[usage(long)]
    to: Option<PathBuf>,
    /// Restore one regular file relative to the project root; defaults to saved source.
    #[usage(long, conflicts("--to", "--root", "--resume", "--abort"))]
    here: Option<PathBuf>,
    /// Finish an interrupted in-place restore in its original worktree.
    #[usage(long, conflicts("--to", "--root", "--revision", "--abort"))]
    resume: bool,
    /// Release an interrupted restore without undoing any live effects.
    #[usage(long, conflicts("--to", "--root", "--revision"))]
    abort: bool,
    /// Replay an exact completed in-place restore without writing any files.
    #[usage(long, requires("--here"))]
    request_key: Option<String>,
}
/// Put unfinished work aside without authoring a revision.
#[derive(Args)]
struct Shelves {
    #[usage(subcommand)]
    command: ShelfCommand,
}
#[derive(Subcommands)]
enum ShelfCommand {
    /// Put unfinished edits aside; with no paths, save tracked changes only.
    Save(ShelfSave),
    /// Reapply a shelf at its original revision or a descendant. The shelf is retained.
    Apply(ShelfApply),
    /// Write a resolved shelf into this folder without authoring a commit.
    Finish(ShelfPreparation),
    /// Cancel a shelf resolution without touching live files or dropping the shelf.
    Cancel(ShelfPreparation),
    /// List recoverable shelves and their original authored revisions.
    List(ShelfList),
}
#[derive(Args)]
struct ShelfSave {
    /// Recover a completed save with the same scope without writing any files.
    #[usage(long)]
    request_key: Option<String>,
    /// Also save non-ignored new paths throughout the project.
    #[usage(long)]
    include_untracked: bool,
    /// Save only these paths, including new entries under named directories.
    paths: Vec<PathBuf>,
}
#[derive(Args)]
struct ShelfApply {
    /// Shelf key printed by save or list.
    source: String,
    /// Save a conflicting application for resolution without changing live files.
    #[usage(long)]
    prepare: bool,
    /// Recover a completed request without writing any files.
    #[usage(long)]
    request_key: Option<String>,
}
#[derive(Args)]
struct ShelfPreparation {
    /// Exact preparation key printed by apply --prepare or status.
    preparation: String,
    /// Recover a completed request without writing any files.
    #[usage(long)]
    request_key: Option<String>,
}
#[derive(Args)]
struct ShelfList;

/// Discover and recover retained work, without switching workspaces.
#[derive(Args)]
struct Recover {
    #[usage(subcommand)]
    command: RecoverCommand,
}
#[derive(Subcommands)]
enum RecoverCommand {
    /// List recorded capture snapshots; does not verify their source payloads.
    List(RecoveryList),
    /// Restore a committed capture's exact after-source into a fresh directory.
    Capture(RecoverCapture),
    /// Write the original bytes recorded by a file restore to stdout.
    BeforeRestore(ReceiptArgs),
    /// Show already applied, ready, and blocked paths of the pending workspace move.
    Workspace(RecoveryWorkspace),
    /// Copy one file displaced by a workspace move into a fresh directory.
    Displaced(RecoverDisplaced),
}

#[derive(Args)]
struct RecoveryWorkspace;

#[derive(Args)]
struct RecoverDisplaced {
    /// Exact request key from the workspace move.
    request_key: String,
    /// Original project-root-relative path of one regular file.
    path: PathBuf,
    /// New directory that will contain the file under its original basename.
    #[usage(long)]
    to: PathBuf,
}

#[derive(Args)]
struct RecoveryList {
    /// Exclusive request-key cursor in byte order.
    #[usage(long)]
    after: Option<String>,
    /// Maximum records in this page (0..=1000).
    #[usage(long, default = "20")]
    limit: usize,
    /// List only linked worktree captures, from the primary worktree.
    #[usage(long)]
    linked: bool,
}
#[derive(Args)]
struct RecoverCapture {
    /// Exact request key from a committed capture.
    request_key: String,
    /// Destination must not exist; parent directories must not be symlinks.
    #[usage(long)]
    to: PathBuf,
    /// Recover a linked worktree capture, from the primary worktree.
    #[usage(long)]
    linked: bool,
}
/// Inspect an immutable request outcome after a lost response.
#[derive(Args)]
struct ReceiptArgs {
    request_key: String,
}
/// Named revision aliases; no checkout, automatic advancement or Git publication.
#[derive(Args)]
struct References {
    #[usage(subcommand)]
    command: RefCommand,
}
#[derive(Subcommands)]
enum RefCommand {
    /// Inspect one name's current target and independent generation.
    Show(RefShow),
    /// Count native revisions ahead of and behind a locally recorded reference.
    Compare(RefCompare),
    /// List published names locally or on an authenticated peer, one metadata page at a time.
    List(RefList),
    /// Create or move one mutable name without changing selected source/head.
    Set(RefSet),
    /// Create an immutable tags/NAME label for a verified authored revision.
    Tag(RefTag),
    /// Withdraw a mutable native name, retaining its exact revision.
    Retire(RefLifecycle),
    /// Restore a retired native name at its retained revision.
    Reopen(RefLifecycle),
}
// Validate names after argument parsing: usage-rs echoes failed typed values
// verbatim, including controls rejected by RefName.
#[derive(Args)]
struct RefShow {
    name: String,
    /// Inspect an authenticated peer at avc+https://HOST:PORT with a maintainer grant.
    #[usage(long, requires("--tls-config"))]
    peer: Option<String>,
    /// Client certificate, key and CA config.
    #[usage(long, requires("--peer"))]
    tls_config: Option<PathBuf>,
    /// Require this exact peer store ID.
    #[usage(long, requires("--peer"))]
    store: Option<String>,
}
#[derive(Args)]
struct RefCompare {
    name: String,
}
#[derive(Args)]
struct RefList {
    /// Exclusive name cursor; it need not exist.
    #[usage(long)]
    after: Option<String>,
    /// Maximum number of rows (1..=32 for a TLS peer).
    #[usage(long, default = "20")]
    limit: usize,
    /// List a peer at avc+https://HOST:PORT instead of a local store.
    #[usage(long, requires("--tls-config"))]
    peer: Option<String>,
    /// Client certificate, key and CA config.
    #[usage(long, requires("--peer"))]
    tls_config: Option<PathBuf>,
    /// Require this exact peer store ID; use the same ID on subsequent pages.
    #[usage(long, requires("--peer"))]
    store: Option<String>,
}
#[derive(Args)]
struct RefLifecycle {
    name: String,
    /// Exact live (retire) or retired (reopen) GENERATION:REVISION.
    #[usage(long)]
    expect: String,
    /// Stable request identity for exact retry.
    #[usage(long)]
    request_key: String,
    /// Change a peer ref instead of a local ref; requires a maintainer grant.
    #[usage(long, requires("--tls-config", "--store"))]
    peer: Option<String>,
    /// Client certificate, key and CA config.
    #[usage(long, requires("--peer"))]
    tls_config: Option<PathBuf>,
    /// Exact peer store ID from an authenticated ref show.
    #[usage(long, requires("--peer"))]
    store: Option<String>,
}
#[derive(Args)]
struct RefSet {
    name: String,
    #[usage(long)]
    revision: Id,
    /// This name's generation, or zero to create it (not the source generation).
    #[usage(long)]
    expected_generation: u64,
    #[usage(long)]
    request_key: String,
}
#[derive(Args)]
struct RefTag {
    /// Tag name without the tags/ prefix.
    name: String,
    /// The exact authored revision to label, not the current saved source.
    #[usage(long)]
    revision: Id,
    /// Recover this exact tag creation after a lost acknowledgement.
    #[usage(long)]
    request_key: Option<String>,
}
/// Commit tracked edits, named live paths, or an explicitly saved selection.
#[derive(Args)]
struct Commit {
    #[usage(flatten)]
    authoring: AuthorArgs,
    /// Author this exact selection generation without scanning live files.
    #[usage(long, conflicts("--capture", "--saved"))]
    expected_generation: Option<u64>,
    /// Author this saved capture only if its selection is still current.
    #[usage(long, conflicts("--saved"))]
    capture: Option<String>,
    /// Commit the current saved source without reading live files.
    #[usage(long)]
    saved: bool,
    /// Also commit non-ignored new files and directories throughout the project.
    #[usage(
        long,
        conflicts(
            "--saved",
            "--capture",
            "--expected-generation",
            "--request-key",
            "--merge-parent"
        )
    )]
    include_untracked: bool,
    /// Exact retry key for use with --capture or --expected-generation.
    #[usage(long)]
    request_key: Option<String>,
    /// Record this exact second parent for an explicitly selected source; does not compute a merge.
    #[usage(long)]
    merge_parent: Option<String>,
    /// Pick a numbered hunk from diff --hunks. Repeat for the one specified captured file.
    #[usage(long, requires("--capture"), conflicts("--merge-parent"))]
    hunk: Vec<u32>,
    /// Commit these live paths. Name directory-to-file or directory-to-link replacements directly.
    /// With --hunk, specify one captured file instead.
    paths: Vec<PathBuf>,
}
#[derive(Args)]
struct AuthorArgs {
    /// Author identity, supplied explicitly or through AVC_AUTHOR.
    #[usage(long, env = "AVC_AUTHOR")]
    author: String,
    #[usage(long, short = 'm')]
    message: String,
}
#[derive(Args)]
struct Amend {
    /// Replace the author; otherwise retain it. Pinned form accepts AVC_AUTHOR.
    #[usage(long)]
    author: Option<String>,
    /// Replace the message; otherwise retain it.
    #[usage(long, short = 'm')]
    message: Option<String>,
    /// Expected selection generation for a pinned amend.
    #[usage(long)]
    expected_generation: Option<u64>,
    /// Retry key for a pinned amend.
    #[usage(long)]
    request_key: Option<String>,
}
/// Pin tracked changes or explicit source paths for review; never author or write live files.
#[derive(Args)]
struct Capture {
    /// Source directory; defaults to the project directory.
    #[usage(long)]
    from: Option<PathBuf>,
    /// Include complete directory descendants ('.' selects the root). No ignore rules.
    #[usage(long)]
    recursive: bool,
    /// Remove proven missing bindings and allow a directly named directory to become a file or link.
    #[usage(long, requires("--recursive"))]
    remove_missing: bool,
    /// Capture all selected bindings, including proven deletions; do not read new paths.
    #[usage(
        long,
        conflicts("--recursive", "--remove-missing", "--include-untracked")
    )]
    tracked: bool,
    /// Capture tracked edits and non-ignored new paths throughout the source directory.
    #[usage(long, conflicts("--recursive", "--remove-missing"))]
    include_untracked: bool,
    /// Expected selection generation for a pinned capture.
    #[usage(long)]
    expected_generation: Option<u64>,
    /// Retry key for a pinned capture.
    #[usage(long)]
    request_key: Option<String>,
    /// Relative scopes; missing tracked paths need --remove-missing and an existing parent.
    #[usage(
        required_unless("--tracked", "--include-untracked"),
        conflicts("--tracked", "--include-untracked")
    )]
    paths: Vec<PathBuf>,
}
/// Merge a divergent native revision into the branch and editor folder you're using.
#[derive(Args)]
struct NativeMerge {
    /// Exact native revision to integrate.
    revision: Option<Id>,
    /// Save a conflicting merge for explicit resolution without writing working files.
    #[usage(long, conflicts("--finish", "--cancel", "--message", "--author"))]
    prepare: bool,
    /// Author the resolved saved source and update this folder (takes the preparation key).
    #[usage(long, conflicts("--cancel"), value_name = "PREPARATION")]
    finish: Option<String>,
    /// End a preparation and leave live files alone (takes the preparation key).
    #[usage(long, conflicts("--message", "--author"), value_name = "PREPARATION")]
    cancel: Option<String>,
    /// Describe the merge revision (required for a clean merge or --finish).
    #[usage(short, long)]
    message: Option<String>,
    /// Author identity, supplied explicitly or through AVC_AUTHOR.
    #[usage(long)]
    author: Option<String>,
    /// Retry an operation using its printed request key and original arguments.
    #[usage(long)]
    request_key: Option<String>,
}
#[derive(Args)]
struct SingleChange {
    /// Exact native single-parent revision. Revert requires an ancestor.
    revision: Option<Id>,
    /// Save a conflicting candidate for resolution without writing working files.
    #[usage(long, conflicts("--finish", "--cancel", "--message", "--author"))]
    prepare: bool,
    /// Author the resolved saved source and update this folder.
    #[usage(long, conflicts("--cancel"), value_name = "PREPARATION")]
    finish: Option<String>,
    /// Discard the saved candidate without writing working files.
    #[usage(long, conflicts("--message", "--author"), value_name = "PREPARATION")]
    cancel: Option<String>,
    /// Commit message for the new revision (required unless preparing or cancelling).
    #[usage(short, long)]
    message: Option<String>,
    /// Author identity, supplied explicitly or through AVC_AUTHOR.
    #[usage(long)]
    author: Option<String>,
    /// Retry with the printed key and the same revision, author and message.
    #[usage(long)]
    request_key: Option<String>,
}
/// Replay one selected change onto an exact native revision without changing files.
#[derive(Args)]
struct Rebase {
    #[usage(long)]
    onto: Id,
    /// Expected selection generation for a pinned rebase.
    #[usage(long)]
    expected_generation: Option<u64>,
    /// Retry key for a pinned rebase.
    #[usage(long)]
    request_key: Option<String>,
}
/// Replay an explicit linear range onto a new parent.
#[derive(Args)]
struct Restack {
    /// Also move the attached branch and update affected live paths in this folder.
    #[usage(long)]
    here: bool,
    /// Exact revision boundary, excluded from the nonempty linear range.
    #[usage(long, conflicts("--continue", "--cancel"))]
    base: Option<String>,
    /// Exact replacement parent for the oldest included revision.
    #[usage(long, conflicts("--continue", "--cancel"))]
    onto: Option<String>,
    /// Save the first unresolved step without changing the branch or its files.
    #[usage(long, requires("--here", "--base", "--onto"))]
    prepare: bool,
    /// Accept the saved resolution of the exact active restack preparation.
    #[usage(
        long,
        requires("--here"),
        conflicts("--cancel", "--expected-generation"),
        value_name = "PREPARATION"
    )]
    r#continue: Option<String>,
    /// End a saved restack preparation without changing live files.
    #[usage(
        long,
        requires("--here"),
        conflicts("--expected-generation"),
        value_name = "PREPARATION"
    )]
    cancel: Option<String>,
    /// Expected selection generation for a pinned restack.
    #[usage(long)]
    expected_generation: Option<u64>,
    /// Retry key for a pinned restack.
    #[usage(long)]
    request_key: Option<String>,
}
/// Git translation, pinned fetch and guarded bare or HTTPS publication.
#[derive(Args)]
struct Git {
    /// Use AVC_GIT_USERNAME and AVC_GIT_TOKEN over HTTPS for this invocation.
    #[usage(long, global)]
    https_auth: bool,
    /// Explicit HTTPS CA bundle; verification remains enabled.
    #[usage(long, global)]
    https_ca_file: Option<PathBuf>,
    #[usage(subcommand)]
    command: GitCommand,
}

impl Git {
    fn https_options(&self) -> Result<GitHttpsOptions> {
        if (self.https_auth || self.https_ca_file.is_some())
            && !matches!(
                &self.command,
                GitCommand::Clone(_)
                    | GitCommand::Fetch(GitFetch { git_dir: None, .. })
                    | GitCommand::Pull(_)
                    | GitCommand::Contains(_)
                    | GitCommand::Update(_)
                    | GitCommand::Upstream(UpstreamCommands {
                        command: UpstreamCommand::Add(_)
                    })
                    | GitCommand::Push(_)
            )
        {
            return Err(
                "HTTPS options require git clone, fetch, pull, contains, update, upstream add, or push over HTTPS"
                    .into(),
            );
        }
        let mut opts = if self.https_auth {
            let user = std::env::var("AVC_GIT_USERNAME")
                .map_err(|_| "--https-auth requires AVC_GIT_USERNAME")?;
            let token = std::env::var("AVC_GIT_TOKEN")
                .map_err(|_| "--https-auth requires AVC_GIT_TOKEN")?;
            GitHttpsOptions::basic(&user, &token)?
        } else {
            GitHttpsOptions::default()
        };
        if let Some(path) = &self.https_ca_file {
            opts = opts.with_ca_file(path.clone());
        }
        Ok(opts)
    }
}
#[derive(Subcommands)]
enum GitCommand {
    Clone(GitClone),
    /// Import an exact local Git commit into an untouched native store.
    Import(GitImport),
    /// Import a pinned lightweight tag from a local bare SHA-1 Git repository.
    ImportTag(GitImportTag),
    /// Create a lightweight tag in a local bare SHA-1 Git repository; never replace one.
    ExportTag(GitTag),
    /// Record a Git branch observation without changing your working files.
    Fetch(GitFetch),
    Pull(GitPull),
    Contains(GitContains),
    Update(GitUpdate),
    /// Bind and inspect named upstream snapshots.
    Upstream(UpstreamCommands),
    /// Export an authored snapshot as candidate objects, not a Git ref.
    Export(GitExport),
    /// Fast-forward the exact branch of a bound local bare or HTTPS upstream.
    Push(GitPush),
    /// Inspect retained foreign boundaries; does not contact Git.
    Origins(GitOrigins),
    /// Read, edit or publish an exact Git commit without checkout or a native store.
    Foreign(GitForeign),
}
/// Open a fresh native project at one Git branch's current snapshot.
#[derive(Args)]
struct GitClone {
    /// HTTPS URL or absolute path to a trusted bare Git repository.
    remote: String,
    /// Unused directory for the new native project.
    path: PathBuf,
    /// Git branch name, short or fully qualified as refs/heads/NAME.
    #[usage(long)]
    branch: String,
    /// Require the fetched branch to match this exact SHA-1 commit.
    #[usage(long)]
    commit: Option<avc::git::GitOid>,
}
#[derive(Args)]
struct GitImport {
    /// Explicit Git administration directory (for example a bare clone).
    #[usage(long)]
    git_dir: PathBuf,
    /// Exact SHA-1 commit, optionally prefixed sha1:. Ref names are not accepted.
    #[usage(long)]
    commit: avc::git::GitOid,
    #[usage(long)]
    request_key: String,
}
#[derive(Args)]
struct GitFetch {
    /// Read objects from an explicit local Git administration directory.
    #[usage(long, conflicts("--remote", "--branch"))]
    git_dir: Option<PathBuf>,
    /// Fetch over HTTPS or from an absolute path to a trusted bare Git repo.
    #[usage(long, requires("--branch"))]
    remote: Option<String>,
    /// Full remote branch name (refs/heads/NAME); the fetched tip must match --commit.
    #[usage(long, requires("--remote"))]
    branch: Option<String>,
    /// Exact SHA-1 commit for a pinned fetch, optionally prefixed sha1:.
    #[usage(long)]
    commit: Option<avc::git::GitOid>,
    /// Unbound native name to create or move with --git-dir or --remote.
    #[usage(long)]
    into: Option<RefName>,
    /// Refresh this configured upstream using its retained endpoint and branch.
    #[usage(long, conflicts("--into", "--git-dir", "--remote", "--branch"))]
    upstream: Option<RefName>,
    /// Expected native name generation for a pinned fetch; 0 creates an unbound name.
    #[usage(long)]
    expected_generation: Option<u64>,
    /// Retry key for a pinned fetch.
    #[usage(long)]
    request_key: Option<String>,
}
/// Fetch a bound upstream and advance in the current editor folder.
#[derive(Args)]
struct GitPull {
    /// Override the attached branch's configured Git upstream.
    #[usage(long)]
    upstream: Option<RefName>,
    /// Replay unpublished linear commits. With --merge, keep a shared native prefix.
    #[usage(long)]
    rebase: bool,
    /// Save a replay conflict without changing live files or the branch tip.
    #[usage(long, requires("--rebase"))]
    prepare: bool,
    /// Integrate a Git advance that contains your exact head (or prefix with --rebase).
    #[usage(long)]
    merge: bool,
    /// Merge author (Name <email>); defaults to AVC_AUTHOR.
    #[usage(long, requires("--merge"))]
    author: Option<String>,
    /// Merge commit message; defaults to "Merge UPSTREAM".
    #[usage(long, short = 'm', requires("--merge"))]
    message: Option<String>,
}

/// Check if an exact revision's Git commit is reachable from a bound upstream tip.
#[derive(Args)]
struct GitContains {
    /// Exact authored AVC revision, for example from branch list.
    revision: Id,
    /// Use this bound upstream's last fetched observation.
    #[usage(long)]
    upstream: RefName,
}

/// Update the attached branch here, or into a new linked worktree with --to.
#[derive(Args)]
struct GitUpdate {
    /// Use the last fetched snapshot of this bound upstream.
    #[usage(long, conflicts("--continue", "--cancel"))]
    upstream: Option<RefName>,
    /// Put the updated branch in this unused directory, leaving current files alone.
    #[usage(long)]
    to: Option<PathBuf>,
    /// Replay unpublished linear commits here (or in the new worktree with --to).
    #[usage(long)]
    rebase: bool,
    /// Save the first unresolved step of a same-directory rebase.
    #[usage(
        long,
        requires("--rebase", "--upstream"),
        conflicts("--to", "--continue", "--cancel")
    )]
    prepare: bool,
    /// Accept the saved resolution for this exact replay preparation.
    #[usage(
        long,
        value_name = "PREPARATION",
        conflicts("--cancel", "--rebase", "--to", "--merge")
    )]
    r#continue: Option<String>,
    /// Cancel this exact replay preparation without changing live files.
    #[usage(
        long,
        value_name = "PREPARATION",
        conflicts("--rebase", "--to", "--merge")
    )]
    cancel: Option<String>,
    /// Keep shared native history in a new merge commit, without rewriting it.
    #[usage(long)]
    merge: bool,
    /// Merge author (Name <email>); defaults to AVC_AUTHOR.
    #[usage(long, requires("--merge"))]
    author: Option<String>,
    /// Merge commit message; defaults to "Merge UPSTREAM".
    #[usage(long, short = 'm', requires("--merge"))]
    message: Option<String>,
    /// Retry a committed update with the same options and merge metadata.
    #[usage(long)]
    request_key: Option<String>,
}
#[derive(Args)]
struct UpstreamCommands {
    #[usage(subcommand)]
    command: UpstreamCommand,
}
#[derive(Subcommands)]
enum UpstreamCommand {
    /// Bind a new name by fetching an exact first tip (generation 1).
    Add(AddUpstream),
    /// Show the last accepted snapshot without contacting Git.
    Show(ShowUpstream),
    /// Use an existing named upstream by default on the branch you're working on.
    Use(ShowUpstream),
    /// Show this branch's default and last observation without contacting Git.
    Current,
    /// Clear this branch's default without removing any upstream observation.
    Clear,
}
#[derive(Args)]
struct AddUpstream {
    name: RefName,
    /// HTTPS URL or absolute path to a trusted bare Git repository.
    #[usage(long)]
    remote: String,
    /// Full remote branch name (refs/heads/NAME).
    #[usage(long)]
    branch: String,
    /// Exact expected Git tip; the staged branch must match this SHA-1 OID.
    #[usage(long)]
    commit: avc::git::GitOid,
    #[usage(long)]
    request_key: String,
}
#[derive(Args)]
struct ShowUpstream {
    name: RefName,
}
#[derive(Args)]
struct GitTag {
    /// Tag name without the refs/tags/ or tags/ prefix.
    name: String,
    /// Explicit path to a trusted bare Git repository.
    #[usage(long)]
    git_dir: PathBuf,
}
#[derive(Args)]
struct GitImportTag {
    #[usage(flatten)]
    tag: GitTag,
    /// Exact SHA-1 commit directly named by this lightweight tag, not a peeled target.
    #[usage(long)]
    commit: avc::git::GitOid,
    /// Recover the exact import without reading Git again.
    #[usage(long)]
    request_key: Option<String>,
}
#[derive(Args)]
struct GitExport {
    #[usage(long)]
    git_dir: PathBuf,
    /// Exact authored revision; default requires clean selected source/head.
    #[usage(long)]
    revision: Option<Id>,
    /// Refuse missing prior Git history in a standalone, non-shallow bare target.
    #[usage(long)]
    require_connected: bool,
}
#[derive(Args)]
struct GitPush {
    /// Override the branch's configured upstream; the base for --create.
    #[usage(long)]
    upstream: Option<RefName>,
    /// Publish to this exact new refs/heads/NAME on the same endpoint, if absent.
    #[usage(long)]
    create: Option<String>,
    /// Exact native revision for a pinned push; otherwise use the current commit.
    #[usage(long)]
    revision: Option<Id>,
    /// Generation of the accepted upstream snapshot for a pinned push.
    #[usage(long)]
    expected_generation: Option<u64>,
    /// Exact old SHA-1 Git OID for a pinned push.
    #[usage(long)]
    expected_commit: Option<avc::git::GitOid>,
    /// Retry key for a pinned push.
    #[usage(long)]
    request_key: Option<String>,
    /// Check a previous push by request key, without sending another write.
    #[usage(
        long,
        conflicts(
            "--upstream",
            "--create",
            "--revision",
            "--expected-generation",
            "--expected-commit",
            "--request-key"
        )
    )]
    resume: Option<String>,
}
#[derive(Args)]
struct GitOrigins {
    #[usage(long)]
    revision: Option<Id>,
}
#[derive(Args)]
struct GitForeign {
    /// Explicit Git administration directory, such as a blobless clone's .git.
    #[usage(long, global)]
    git_dir: PathBuf,
    /// Exact SHA-1 commit; no implicit ref resolution or hydration.
    #[usage(long, global)]
    commit: avc::git::GitOid,
    #[usage(subcommand)]
    command: GitForeignCommand,
}
#[derive(Subcommands)]
enum GitForeignCommand {
    /// Verify the commit and display its foreign identity and root tree OID.
    Status(GitForeignStatus),
    /// List one directory's exact names, modes and Git OIDs; does not load blobs.
    List(GitForeignList),
    /// Read an already available file or symlink target as raw bytes.
    Show(GitForeignShow),
    /// Conditionally edit one leaf and write an unreferenced Git commit.
    Edit(GitForeignEdit),
    /// Publish one leaf change to an existing branch in a separate local bare SHA-1 repository.
    Push(GitForeignPush),
}
#[derive(Args)]
struct GitForeignStatus {}
#[derive(Args)]
struct GitForeignList {
    /// Literal path relative to the commit root; default is the root.
    path: Option<PathBuf>,
}
#[derive(Args)]
struct GitForeignShow {
    /// Literal file or symlink path relative to the commit root.
    path: PathBuf,
}
#[derive(Args)]
struct GitForeignEdit {
    /// Literal leaf path under existing Git directories.
    path: PathBuf,
    /// Exact existing Git mode:OID, or absent to add a name.
    #[usage(long)]
    expect: GitBinding,
    /// Regular file supplying exact new bytes.
    #[usage(long, requires("--mode"))]
    file: Option<PathBuf>,
    /// Explicit mode of the new file.
    #[usage(long, choices("100644", "100755"), requires("--file"))]
    mode: Option<String>,
    /// Remove the witnessed leaf instead of writing a file.
    #[usage(long, conflicts("--file", "--mode"))]
    remove: bool,
    /// Explicit Git author and committer identity: Name <email>.
    #[usage(long)]
    author: String,
    /// Explicit UTC timestamp in Unix seconds; retain this value on retry.
    #[usage(long)]
    time_seconds: u64,
    #[usage(long, short = 'm')]
    message: String,
}
#[derive(Args)]
struct GitForeignPush {
    /// Absolute path to a separate trusted local bare Git repository.
    #[usage(long)]
    to: String,
    /// Exact existing branch name (refs/heads/NAME).
    #[usage(long)]
    branch: String,
    /// Exact old branch tip and sole parent of the candidate.
    #[usage(long)]
    expected_commit: avc::git::GitOid,
}
/// Inspect history, update local selections or names, or open an independent project.
#[derive(Args)]
struct History {
    #[usage(subcommand)]
    command: HistoryCommand,
}
#[derive(Subcommands)]
enum HistoryCommand {
    /// Select a stored revision's source/head; clean selected source required, no checkout.
    Select(SelectRevision),
    /// List before and after selections for local operations, newest first.
    Operations(Operations),
    /// Undo the latest local selection change, without changing live files.
    Undo(Undo),
    /// Admit a pinned clean native history bundle into a name, without selecting it.
    Receive(ReceiveHistory),
    /// Open an exact revision or capture in a fresh independent writable project.
    Fork(ForkHistory),
    /// Find the unique best common ancestor and pinned source roots; does not merge.
    MergeBase(MergeBaseArgs),
}
#[derive(Args)]
struct ForkHistory {
    /// Exact stored authored revision, not a ref name.
    #[usage(long, conflicts("--capture"))]
    revision: Option<Id>,
    /// Request key of a committed capture (can include uncommitted source).
    #[usage(long)]
    capture: Option<String>,
    /// New directory under an existing local parent; never replace a path.
    #[usage(long)]
    to: PathBuf,
}
#[derive(Args)]
struct ReceiveHistory {
    /// Explicit local history bundle with shared native ancestry.
    #[usage(long)]
    input: PathBuf,
    /// Read only AVCHIS04; requires the experimental large-blob build.
    #[usage(long)]
    large_blobs: bool,
    /// Exact authored revision expected in the bundle.
    #[usage(long)]
    revision: Id,
    /// Native name to update independently of selected source. Not a Git upstream.
    #[usage(long)]
    into: String,
    /// Generation of the native name (zero if absent).
    #[usage(long)]
    expected_generation: u64,
    #[usage(long)]
    request_key: String,
}
#[derive(Args)]
struct MergeBaseArgs {
    /// Exact left revision ID, not a ref name.
    left: String,
    /// Exact right revision ID, not a ref name.
    right: String,
}
#[derive(Args)]
struct SelectRevision {
    /// Exact stored native revision, not a floating ref name.
    // Validate after parsing so rejected values cannot inject parser diagnostics.
    #[usage(long)]
    revision: String,
    #[usage(long)]
    expected_generation: u64,
    #[usage(long)]
    request_key: String,
}
#[derive(Args)]
struct Operations {
    /// Continue below this generation, excluding the operation at the cursor.
    #[usage(long)]
    before: Option<u64>,
    /// Number of operations to show (1–100).
    #[usage(long, default = "20")]
    limit: usize,
}
#[derive(Args)]
struct Undo {
    /// Exact operation key for automation; omit to undo the latest operation.
    operation: Option<String>,
    #[usage(long)]
    expected_generation: Option<u64>,
    #[usage(long)]
    request_key: Option<String>,
}
/// Show authored history. By default, follow first parents from the selected head.
#[derive(Args)]
struct Log {
    /// Start at an exact revision ID.
    #[usage(long, conflicts("--branch", "--ref"))]
    revision: Option<Id>,
    /// Start at a local branch's authored tip, even when open elsewhere.
    #[usage(long, conflicts("--ref"))]
    branch: Option<BranchName>,
    /// Start at a named native ref, such as incoming/main.
    #[usage(long, name = "ref")]
    name: Option<RefName>,
    /// Follow both native parents; show descendants before ancestors.
    #[usage(long)]
    all_parents: bool,
    /// Omit this exact revision and its native ancestors; implies --all-parents.
    #[usage(long)]
    exclude: Option<Id>,
    /// Show changes to this exact project-relative path compared with the first parent.
    #[usage(long)]
    path: Option<String>,
    /// Maximum number of revisions to display.
    #[usage(long, default = "20")]
    limit: usize,
}
/// Attribute lines of an authored file using first-parent history.
#[derive(Args)]
struct Blame {
    /// Exact project-relative file path, with no rename following.
    path: String,
    /// Use this exact authored revision instead of the selected head.
    #[usage(long)]
    revision: Option<Id>,
}
/// Checkout-free conditional source operations. These do not author revisions.
#[derive(Args)]
struct Source {
    #[usage(subcommand)]
    command: SourceCommand,
}
#[derive(Subcommands)]
enum SourceCommand {
    Put(Put),
    /// Create an exact empty source directory without changing live files.
    Mkdir(Remove),
    Remove(Remove),
    Move(Move),
    Copy(Move),
    Merge(Merge),
    Revert(RevertSource),
    Resolve(Resolve),
}
/// Save the inverse of an earlier native revision without changing working files.
#[derive(Args)]
struct RevertSource {
    revision: Id,
    #[usage(long)]
    expected_generation: Option<u64>,
    #[usage(long)]
    request_key: Option<String>,
}
/// Replace one entry using explicit file bytes and an exact selected generation.
#[derive(Args)]
struct Put {
    path: String,
    #[usage(long)]
    file: PathBuf,
    #[usage(long)]
    executable: bool,
    /// Interpret the supplied bytes as a source symlink target; never follow it.
    #[usage(long, conflicts("--executable"))]
    symlink: bool,
    #[usage(long)]
    base: Option<Id>,
    #[usage(long)]
    expected_generation: u64,
    #[usage(long)]
    request_key: String,
}
/// Delete exactly one entry/subtree, not a live filesystem path.
#[derive(Args)]
struct Remove {
    path: String,
    #[usage(long)]
    base: Option<Id>,
    #[usage(long)]
    expected_generation: u64,
    #[usage(long)]
    request_key: String,
}
/// Relocate an immutable subtree; live filesystem files remain untouched.
#[derive(Args)]
struct Move {
    source: String,
    destination: String,
    #[usage(long)]
    overwrite: bool,
    #[usage(long)]
    base: Option<Id>,
    #[usage(long)]
    expected_generation: u64,
    #[usage(long)]
    request_key: String,
}
/// Resolve one witnessed conflict by taking a listed term or supplying an edited file.
#[derive(Args)]
struct Resolve {
    /// Exact source path. Omit for a whole-source conflict.
    path: Option<String>,
    /// Exact ConflictId at the path.
    #[usage(long)]
    expect: Id,
    /// One-based number from the conflict's take=N lines.
    #[usage(long, required_unless("--file"), conflicts("--file"))]
    take: Option<usize>,
    /// Read the resolution from this regular file, without changing working files.
    #[usage(long)]
    file: Option<PathBuf>,
    /// Give the resolved file executable mode (default: non-executable).
    #[usage(long, requires("--file"))]
    executable: bool,
    /// Expected selection generation for a pinned resolution.
    #[usage(long)]
    expected_generation: Option<u64>,
    /// Retry key for a pinned resolution.
    #[usage(long)]
    request_key: Option<String>,
}
/// Compose three source roots with an explicit comparison base (not ancestry).
#[derive(Args)]
struct Merge {
    base: Id,
    left: Id,
    right: Id,
    #[usage(long)]
    expected_generation: u64,
    #[usage(long)]
    request_key: String,
}
fn source_path(path: Option<&str>) -> Result<Vec<Vec<u8>>> {
    let components = match path {
        None | Some("") => Vec::new(),
        Some(path) => path.split('/').map(|s| s.as_bytes().to_vec()).collect(),
    };
    avc::validate_path(&components)?;
    Ok(components)
}
fn selected(repo: &Repository, root: Option<Id>) -> Result<Id> {
    Ok(root.unwrap_or(repo.status()?.root))
}
fn materialize_source(repo: &Repository, root: Id, to: &Path) -> Result<()> {
    match repo.restore_source(root, to) {
        Ok(()) => Ok(()),
        Err(avc::repository::Error::Materialize(error)) => Err(format!(
            "{error}; source remains retained; destination may be incomplete—use a different fresh directory"
        )
        .into()),
        Err(error) => Err(error.into()),
    }
}
fn entry_text(entry: &Entry) -> String {
    match entry {
        Entry::Absent => "absent".into(),
        Entry::File { blob, executable } => {
            format!("file{} {blob}", if *executable { "+x" } else { "" })
        }
        Entry::Symlink(id) => format!("symlink {id}"),
        Entry::Directory(id) => format!("directory {id}"),
        Entry::Conflict(id) => format!("conflict {id}"),
    }
}
trait DiffTree {
    fn file_len(&self, id: Id) -> Result<usize>;
    fn file_bytes(&self, id: Id) -> Result<Cow<'_, [u8]>>;
    fn directory(&self, id: Id, limit: usize) -> avc::Result<Vec<(Vec<u8>, Entry)>>;
}

impl DiffTree for RetainedReview {
    fn file_len(&self, id: Id) -> Result<usize> {
        Ok(self.file_len(id)?)
    }

    fn file_bytes(&self, id: Id) -> Result<Cow<'_, [u8]>> {
        Ok(Cow::Owned(self.file_bytes(id)?))
    }

    fn directory(&self, id: Id, limit: usize) -> avc::Result<Vec<(Vec<u8>, Entry)>> {
        self.list_directory_with_limit(id, limit)
    }
}

impl DiffTree for ScopedLiveReview {
    fn file_len(&self, id: Id) -> Result<usize> {
        Ok(self.file_len(id)?)
    }

    fn file_bytes(&self, id: Id) -> Result<Cow<'_, [u8]>> {
        Ok(self.file_bytes(id)?)
    }

    fn directory(&self, id: Id, limit: usize) -> avc::Result<Vec<(Vec<u8>, Entry)>> {
        self.list_directory_with_limit(id, limit)
    }
}

fn print_text_review(
    tree: &impl DiffTree,
    review: &mut avc::text::Review,
    before: &Entry,
    after: &Entry,
) -> Result<()> {
    match (before, after) {
        (Entry::File { blob: a, .. }, Entry::File { blob: b, .. }) if a == b => return Ok(()),
        (Entry::File { .. } | Entry::Absent, Entry::File { .. } | Entry::Absent) => {}
        _ => {
            outln!("  No text review for this entry type.")?;
            return Ok(());
        }
    }
    let file = |entry: &Entry| -> Result<(usize, Option<Id>)> {
        match entry {
            Entry::Absent => Ok((0, None)),
            Entry::File { blob, .. } => Ok((tree.file_len(*blob)?, Some(*blob))),
            _ => unreachable!("checked file types"),
        }
    };
    let read = |blob| match blob {
        None => Ok(Cow::Borrowed(&[][..])),
        Some(blob) => tree.file_bytes(blob),
    };
    let (left, old) = file(before)?;
    let (right, new) = file(after)?;
    match review.compare_lazy((left, || read(old)), (right, || read(new)))? {
        Ok(rendered) => std::io::stdout().write_all(rendered.as_bytes())?,
        Err(reason) => outln!("  Text review omitted: {reason}.")?,
    }
    Ok(())
}

fn display_path(path: &[Vec<u8>]) -> String {
    path.iter()
        .map(|s| s.escape_ascii().to_string())
        .collect::<Vec<_>>()
        .join("/")
}

fn print_status(selected: Selection, filesystem: &str) -> Result<()> {
    let Selection {
        root,
        generation,
        revision,
    } = selected;
    let revision = revision.map_or_else(|| "unborn".to_owned(), |id| id.to_string());
    outln!(
        "Experimental native repository\nRoot: {root}\nRevision: {revision}\nGeneration: {generation}\nFilesystem: {filesystem}\nGit ancestry: not inspected (use git origins)"
    )?;
    Ok(())
}

fn print_status_changes(changes: &[Difference], verbose: bool) -> Result<()> {
    for change in changes {
        let label = match (&change.before, &change.after) {
            (Entry::Absent, _) => "Added",
            (_, Entry::Absent) => "Removed",
            _ => "Modified",
        };
        let path = if change.path.is_empty() {
            ".".to_owned()
        } else {
            display_path(&change.path)
        };
        if verbose {
            outln!(
                "{label}: {path}\t{} -> {}",
                entry_text(&change.before),
                entry_text(&change.after)
            )?;
        } else {
            outln!("{label}: {path}")?;
        }
    }
    Ok(())
}

fn diff(location: &Project, args: Diff) -> Result<()> {
    let path = args
        .path
        .map(|path| {
            location
                .scope_paths(None, vec![path])
                .map(|mut paths| paths.remove(0))
        })
        .transpose()?;
    let project = &location.root;
    if args.hunks {
        let capture = args
            .capture
            .as_deref()
            .ok_or("--hunks requires --capture")?;
        let path = path.as_deref().ok_or("--hunks requires --path")?;
        let review = Repository::open(project)?.review_captured_hunks(capture, path)?;
        outln!("{}", display_path(path))?;
        std::io::stdout().write_all(review.as_bytes())?;
        return Ok(());
    }
    let selection = (
        args.left,
        args.right,
        args.capture.as_deref(),
        args.saved,
        args.shelf.as_deref(),
        args.commit,
    );
    let (source, text) = match selection {
        (None, None, None, false, None, Some(revision)) => (ReviewSource::Commit(revision), true),
        (None, None, None, false, Some(shelf), None) => (ReviewSource::Shelf(shelf), args.text),
        (None, None, None, false, None, None) => {
            let (review, changes) = match path.as_deref() {
                Some(path) => ScopedLiveReview::open(project, path)?,
                None => ScopedLiveReview::tracked(project)?,
            };
            let basis = if review.compares_preparation_base() {
                "Pre-operation source"
            } else {
                "Saved source"
            };
            let scope = if path.is_some() {
                ""
            } else {
                " (tracked paths only)"
            };
            outln!("{basis} -> disk{scope}")?;
            return print_everyday_diff(&review, changes);
        }
        (None, None, None, true, None, None) => (ReviewSource::Saved, true),
        (Some(left), Some(right), None, false, None, None) => {
            (ReviewSource::Roots(left, right), args.text)
        }
        (None, None, Some(capture), false, None, None) => {
            (ReviewSource::Capture(capture), args.text)
        }
        _ => {
            return Err(
                "use both exact roots, --commit [REVISION], --capture KEY, --shelf KEY, --saved, or no selector"
                    .into(),
            );
        }
    };
    let retained = RetainedReview::open(project, source)?;
    let changes = retained.changes(path.as_deref().unwrap_or_default())?;
    if let Some((first_parent, revision)) = retained.commit_range() {
        match first_parent {
            Some(parent) => outln!("First parent {parent} -> commit {revision}")?,
            None => outln!("Empty source -> initial commit {revision}")?,
        }
        print_everyday_diff(&retained, changes)
    } else if args.saved {
        outln!("Committed source -> saved source")?;
        print_everyday_diff(&retained, changes)
    } else {
        print_diff(&retained, changes, text)
    }
}

fn print_everyday_diff(tree: &impl DiffTree, changes: Vec<Difference>) -> Result<()> {
    if changes.is_empty() {
        outln!("No differences in the comparison.")?;
        Ok(())
    } else {
        print_diff(tree, changes, true)
    }
}

fn print_diff(tree: &impl DiffTree, changes: Vec<Difference>, text: bool) -> Result<()> {
    const EXPANDED_BINDINGS: usize = 4096;
    let mut remaining = EXPANDED_BINDINGS;
    let mut review = avc::text::Review::default();
    let mut pending = Vec::new();
    for change in changes {
        pending.push(change);
        while let Some(Difference {
            path,
            before,
            after,
        }) = pending.pop()
        {
            outln!(
                "{}\t{} -> {}",
                display_path(&path),
                entry_text(&before),
                entry_text(&after)
            )?;
            if !text {
                continue;
            }
            // The typed diff owns the binding change. Expand only its directory
            // side for review; an opposing leaf is a separate line addition or
            // removal, and opaque conflict alternatives are never traversed.
            let (directory, added) = match (&before, &after) {
                (Entry::Directory(id), other) => {
                    if *other != Entry::Absent {
                        print_text_review(tree, &mut review, &Entry::Absent, other)?;
                    }
                    (*id, false)
                }
                (other, Entry::Directory(id)) => {
                    if *other != Entry::Absent {
                        print_text_review(tree, &mut review, other, &Entry::Absent)?;
                    }
                    (*id, true)
                }
                _ => {
                    print_text_review(tree, &mut review, &before, &after)?;
                    continue;
                }
            };
            let children = match tree.directory(directory, remaining) {
                Ok(children) => children,
                Err(avc::Error::Limit("directory bindings")) => {
                    outln!(
                        "  Directory review omitted: {EXPANDED_BINDINGS}-binding expansion limit; narrow the review with --path."
                    )?;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            remaining -= children.len();
            pending.extend(children.into_iter().rev().map(|(name, value)| {
                let mut path = path.clone();
                path.push(name);
                let (before, after) = if added {
                    (Entry::Absent, value)
                } else {
                    (value, Entry::Absent)
                };
                Difference {
                    path,
                    before,
                    after,
                }
            }));
        }
    }
    Ok(())
}

fn status(location: &Project, args: StatusArgs) -> Result<()> {
    let project = &location.root;
    let inspection = StatusInspection::open(project)?;
    let workspace_pending =
        inspection.pending_switch().is_some() || inspection.pending_file_restore().is_some();
    if let Some((target, key)) = inspection.pending_switch() {
        outln!(
            "Workspace changes for branch {} are incomplete. Some files may already have changed.",
            target.as_str().escape_debug()
        )?;
        outln!("First run `avc recover workspace` to check the affected paths.")?;
        outln!("Stopping with `avc --experimental branch abort` does not undo file changes.")?;
        outln!("File slot map: .avc/switch-{key}/paths.txt\n")?;
    }
    if let Some(key) = inspection.pending_file_restore() {
        outln!("File restore {key} is incomplete; the file may already have changed.")?;
        outln!(
            "Use `avc --experimental restore --resume` to retry. `avc --experimental restore --abort` stops the restore without undoing file changes."
        )?;
        outln!("Recover any original bytes: `avc recover before-restore {key}`\n")?;
    }
    let directory = args.from.as_deref().unwrap_or(project);
    let tracked = args.tracked || !args.worktree;
    let discover = !args.no_worktree && !args.tracked && !args.worktree;
    let (scope, description) = if args.no_worktree {
        (None, "not scanned")
    } else if tracked {
        (
            Some(CaptureScope::tracked(directory)?),
            if discover {
                "compared selected bindings and discovered new paths (not an atomic snapshot)"
            } else {
                "compared selected bindings (untracked paths omitted; not an atomic snapshot)"
            },
        )
    } else {
        let paths = if args.paths.is_empty() {
            vec![vec![]]
        } else {
            location.scope_paths(args.from.as_deref(), args.paths)?
        };
        (
            Some(CaptureScope::recursive_removing_missing(directory, paths)?),
            "compared requested scopes (not an atomic snapshot)",
        )
    };
    let report = if discover {
        inspection.project_report(directory)?
    } else {
        inspection.report(scope.as_ref())?
    };
    let unborn = report.selected.revision.is_none();
    if let Some(name) = report.branch {
        outln!("Branch: {}", name.as_str().escape_debug())?;
    } else if !unborn {
        outln!("No branch attached (detached).")?;
    }
    if unborn {
        outln!("No commits yet.")?;
    }
    let prepared_operation = if let Some(draft) = &report.preparation {
        use avc::repository::Operation;
        let (title, command, subject) = match &draft.operation {
            Operation::MergePrepare { parent, .. } => ("Merge", "merge", parent.to_string()),
            Operation::PickPrepare { picked, .. } => {
                ("Cherry-pick", "cherry-pick", picked.to_string())
            }
            Operation::RevertPrepare { reverted, .. } => ("Revert", "revert", reverted.to_string()),
            Operation::ShelfPrepare { source, .. } => {
                ("Shelf application", "shelf", format!("shelf {source}"))
            }
            Operation::ReplayPrepare { draft, .. } => {
                let (title, command) = if draft.git.is_some() {
                    ("Git replay", "Git replay")
                } else {
                    ("Restack", "restack")
                };
                (title, command, draft.checkpoint.blocked.to_string())
            }
            _ => return Err("invalid active integration receipt".into()),
        };
        let key = &draft.request_key;
        outln!("{title} prepared for review.")?;
        if args.verbose {
            outln!("Prepared: {subject} ({key}).")?;
        }
        let next = if report.saved_has_conflicts {
            "Resolve the saved conflicts, then run"
        } else {
            "Run"
        };
        if !workspace_pending {
            let (finish, cancel) = match command {
                "Git replay" => (
                    format!("git update --continue {key}"),
                    format!("git update --cancel {key}"),
                ),
                "restack" => (
                    format!("restack --here --continue {key}"),
                    format!("restack --here --cancel {key}"),
                ),
                "shelf" => (format!("shelf finish {key}"), format!("shelf cancel {key}")),
                _ => (
                    format!("{command} --finish {key} -m MESSAGE"),
                    format!("{command} --cancel {key}"),
                ),
            };
            outln!(
                "{next} `avc --experimental {finish}`. To cancel the preparation: `avc --experimental {cancel}`."
            )?;
        }
        Some(command)
    } else {
        None
    };
    let comparison;
    let description = match (&report.live, prepared_operation) {
        (LiveComparison::Failed(_), _) => "scan failed (no live comparison)",
        (LiveComparison::Compared(_), Some(command)) => {
            comparison =
                format!("compared live files with pre-{command} source (not an atomic snapshot)");
            comparison.as_str()
        }
        _ => description,
    };
    if args.verbose {
        print_status(report.selected, description)?;
    }
    if report.authored_has_conflicts {
        outln!("Authored revision: unresolved source conflicts.")?;
    }
    if report.saved_has_conflicts {
        outln!(
            "Saved source: unresolved conflicts. Inspect with `avc show PATH` (omit PATH for a whole-source conflict)."
        )?;
    }
    let committed = if unborn {
        "empty source"
    } else {
        "last commit"
    };
    outln!("\nSaved changes ({committed} -> saved):")?;
    if report.saved.is_empty() {
        outln!("None.")?;
    } else {
        print_status_changes(&report.saved, false)?;
        outln!("Review: avc diff --saved")?;
    }
    match report.live {
        LiveComparison::NotRequested => outln!("\nDisk not checked (--no-worktree).")?,
        LiveComparison::Failed(error) => {
            outln!("\nDisk comparison unavailable.")?;
            return Err(error.into());
        }
        LiveComparison::Compared(live) => {
            if let Some(command) = prepared_operation {
                outln!("\nChanges on disk (relative to the pre-{command} source):")?;
            } else {
                outln!("\nChanges on disk (saved -> disk):")?;
            }
            if args.tracked {
                outln!("Tracked paths only; untracked paths were not checked.")?;
            }
            if args.worktree || args.from.is_some() {
                let scope = scope.as_ref().expect("live report requires a scope");
                outln!(
                    "From: {}",
                    scope
                        .directory()
                        .as_os_str()
                        .as_encoded_bytes()
                        .escape_ascii()
                )?;
                for path in scope.paths() {
                    outln!(
                        "Scope: {}",
                        if path.is_empty() {
                            ".".to_owned()
                        } else {
                            display_path(path)
                        }
                    )?;
                }
                outln!(
                    "Observed: files={} symlinks={} directories={}",
                    live.observed.files,
                    live.observed.symlinks,
                    live.observed.directories
                )?;
            }
            if args.verbose || args.worktree {
                for path in live.observed.excluded {
                    outln!("Unobserved: {} (not read)", display_path(&path))?;
                }
            }
            if live.differences.is_empty() {
                outln!("No differences in observed scopes.")?;
            } else {
                print_status_changes(&live.differences, args.worktree)?;
                if discover && args.from.is_none() {
                    outln!("Review: avc diff")?;
                }
            }
            if let Some(paths) = live.untracked.filter(|paths| !paths.is_empty()) {
                outln!("\nUntracked (name only; include explicitly to commit):")?;
                for path in paths {
                    outln!(
                        "{}{}",
                        display_path(&path.path),
                        if path.directory { "/" } else { "" }
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn print_reference(name: &RefName, value: RefValue) -> Result<()> {
    outln!(
        "ref={} revision={} generation={}",
        name.as_str().escape_debug(),
        value.revision,
        value.generation
    )?;
    Ok(())
}
fn print_retired_reference(name: &RefName, value: RefValue) -> Result<()> {
    outln!(
        "ref={} revision={} generation={} state=retired",
        name.as_str().escape_debug(),
        value.revision,
        value.generation
    )?;
    Ok(())
}
fn remote_ref_list(endpoint: &str, args: &RefList) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let config = args
            .tls_config
            .as_deref()
            .ok_or("ref list --peer requires --tls-config")?;
        let after = args.after.as_deref().map(str::parse).transpose()?;
        let peer = TlsPeer::new(endpoint, config)?;
        let peer = if let Some(store) = &args.store {
            peer.bind_store(store)?
        } else {
            peer
        };
        let page = peer.references(after.as_ref(), args.limit)?;
        outln!(
            "store={} more={}",
            page.store,
            if page.more { "yes" } else { "no" }
        )?;
        for named in page.refs {
            print_reference(&named.name, named.value)?;
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (endpoint, args);
        Err("native TLS exchange requires Linux or macOS".into())
    }
}
fn remote_ref_show(endpoint: &str, args: &RefShow) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let name: RefName = args.name.parse()?;
        let config = args
            .tls_config
            .as_deref()
            .ok_or("ref show --peer requires --tls-config")?;
        let peer = TlsPeer::new(endpoint, config)?;
        let peer = if let Some(store) = &args.store {
            peer.bind_store(store)?
        } else {
            peer
        };
        let (store, state) = peer.reference_state(&name)?;
        outln!("store={store}")?;
        match state {
            RefState::Absent => outln!("ref={} state=absent", name.as_str().escape_debug())?,
            RefState::Live(value) => print_reference(&name, value)?,
            RefState::Retired(value) => print_retired_reference(&name, value)?,
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (endpoint, args);
        Err("native TLS exchange requires Linux or macOS".into())
    }
}
fn remote_ref_change(endpoint: &str, args: &RefLifecycle, reopen: bool) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let name = args.name.parse()?;
        let expected = parse_ref_lease(&args.expect)?;
        let config = args
            .tls_config
            .as_deref()
            .ok_or("remote ref changes require --tls-config")?;
        let store = args
            .store
            .as_deref()
            .ok_or("remote ref changes require --store")?;
        let peer = TlsPeer::new(endpoint, config)?.bind_store(store)?;
        let receipt = if reopen {
            peer.reopen_reference(&name, expected, &args.request_key)?
        } else {
            peer.retire_reference(&name, expected, &args.request_key)?
        };
        print_ref_receipt(&receipt)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (endpoint, args, reopen);
        Err("native TLS exchange requires Linux or macOS".into())
    }
}
fn print_ref_receipt(receipt: &RefReceipt) -> Result<()> {
    let details = match &receipt.operation {
        RefOperation::Set { .. } => String::new(),
        RefOperation::Retire { .. } => " operation=ref-retire state=retired".to_owned(),
        RefOperation::Reopen { .. } => " operation=ref-reopen state=live".to_owned(),
        RefOperation::CreateTag { .. } => " operation=tag-create".to_owned(),
        RefOperation::ImportGitTag { commit } => {
            format!(" operation=import-git-tag foreign={commit} ancestry=foreign")
        }
        RefOperation::ReceiveHistory { .. } => " operation=receive-history".to_owned(),
        RefOperation::SyncHistory { .. } => " operation=sync-history".to_owned(),
        RefOperation::FetchGit { commit } => format!(" foreign={commit} ancestry=foreign"),
        RefOperation::TrackGit { commit, upstream } => format!(
            " foreign={commit} ancestry=foreign remote={:?} branch={:?}",
            upstream.remote(),
            upstream.branch()
        ),
        RefOperation::RefreshGit { commit } => {
            format!(" foreign={commit} ancestry=foreign upstream=bound")
        }
    };
    outln!(
        "ref={} revision={} generation={} request={}{details}",
        receipt.name.as_str().escape_debug(),
        receipt.after.revision,
        receipt.after.generation,
        receipt.request_key.escape_debug()
    )?;
    Ok(())
}
fn parse_ref_lease(expect: &str) -> Result<RefValue> {
    let (generation, revision) = expect
        .split_once(':')
        .ok_or("expected GENERATION:REVISION")?;
    let generation = generation.parse()?;
    let revision: Id = revision.parse()?;
    if generation == 0 || generation > i64::MAX as u64 || revision.kind != avc::REVISION_KIND {
        return Err("invalid reference generation or revision".into());
    }
    Ok(RefValue {
        generation,
        revision,
    })
}

fn native_sync_scope(
    pin: &NativeSyncPin,
    candidate: impl FnOnce() -> Result<Id>,
    lease: impl FnOnce() -> Result<Option<RefValue>>,
    target: &Path,
    reference: &RefName,
) -> Result<(Id, Option<RefValue>, String)> {
    let (revision, expected, key) = match (&pin.revision, &pin.expect, &pin.request_key) {
        (None, None, None) => (candidate()?, lease()?, new_request_key()?),
        (Some(revision), Some(expect), Some(key)) => {
            let expected = if expect == "absent" {
                None
            } else {
                Some(parse_ref_lease(expect)?)
            };
            (*revision, expected, key.clone())
        }
        _ => return Err("use --revision, --expect and --request-key together".into()),
    };
    let lease = expected.map_or_else(
        || "absent".to_owned(),
        |value| format!("{}:{}", value.generation, value.revision),
    );
    errln!(
        "Native exchange to {:?} ref {}: --revision {revision} --expect {lease} --request-key {:?}",
        target,
        reference.as_str().escape_debug(),
        key
    )?;
    Ok((revision, expected, key))
}

fn tls_endpoint(peer: &Path) -> bool {
    peer.as_os_str()
        .as_encoded_bytes()
        .starts_with(b"avc+https://")
}

fn check_tls_peer(peer: &Path, config: Option<&Path>) -> Result<()> {
    if tls_endpoint(peer) != config.is_some() {
        return Err("avc+https:// peers require --tls-config; local paths do not accept it".into());
    }
    Ok(())
}

impl NativeSyncPin {
    fn is_explicit(&self) -> bool {
        self.revision.is_some() || self.expect.is_some() || self.request_key.is_some()
    }
}

struct NativeRoute {
    peer: PathBuf,
    name: RefName,
    bound: Option<(RefName, Id)>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    tls: Option<(NativeFetchTarget, TlsPeer)>,
}

impl NativeRoute {
    fn resolve(
        project: &Path,
        peer: Option<&Path>,
        name: Option<&RefName>,
        config: Option<&Path>,
        explicit: bool,
        pull: Option<&BranchAdvanceBasis>,
    ) -> Result<Self> {
        if let Some(peer) = peer {
            check_tls_peer(peer, config)?;
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            if config.is_some() {
                return Err("native TLS exchange requires Linux or macOS".into());
            }
            return Ok(Self {
                peer: peer.into(),
                name: name.cloned().unwrap_or("main".parse()?),
                bound: None,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                tls: if let Some(config) = config {
                    Some((
                        NativeFetchTarget::pin(project)?,
                        TlsPeer::new(
                            peer.to_str().ok_or("native endpoint must be UTF-8")?,
                            config,
                        )?,
                    ))
                } else {
                    None
                },
            });
        }
        if name.is_some() || config.is_some() || explicit {
            return Err("peer overrides and pinned requests require an explicit PEER".into());
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let target = NativeFetchTarget::pin(project)?;
            let (from, binding) = target.configured_peer(pull)?.ok_or(
                "no native peer configured for this branch; run `avc peer --help` or pass PEER",
            )?;
            let remote = binding.connect()?;
            Ok(Self {
                bound: Some((
                    binding.incoming(),
                    from.revision
                        .ok_or("configured branch has no authored revision")?,
                )),
                peer: binding.endpoint.into(),
                name: binding.reference,
                tls: Some((target, remote)),
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, pull);
            Err("configured peers require Linux or macOS".into())
        }
    }

    fn incoming(&self) -> Option<RefName> {
        self.bound.as_ref().map(|(incoming, _)| incoming.clone())
    }
}

fn native_peer(project: &Path, command: &NativePeerCommand) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let target = NativeFetchTarget::pin(project)?;
        let binding = match command {
            NativePeerCommand::Add(args) => {
                target.add_peer(&args.endpoint, &args.tls_config, args.name.as_ref())?
            }
            NativePeerCommand::Show => target
                .peer_binding()?
                .ok_or("no native peer configured for this branch")?,
            NativePeerCommand::Remove => {
                if !target.remove_peer()? {
                    return Err("no native peer configured for this branch".into());
                }
                outln!("Removed this branch's native peer. History and references are unchanged.")?;
                return Ok(());
            }
        };
        outln!(
            "branch={:?} peer={:?} store={} ref={:?} incoming={:?} tls-config={:?}",
            binding.branch.as_str(),
            binding.endpoint,
            binding.store,
            binding.reference.as_str(),
            binding.incoming().as_str(),
            binding.config
        )?;
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (project, command);
        Err("configured peers require Linux or macOS".into())
    }
}

fn native_fetch(
    project: &Path,
    route: NativeRoute,
    into: &RefName,
    pin: &NativeSyncPin,
    pull: Option<&BranchAdvanceBasis>,
) -> Result<RefReceipt> {
    let (peer, name) = (&route.peer, &route.name);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some((target, remote)) = route.tls {
        let lease = target.reference(into)?;
        if let Some(base) = pull.and_then(|basis| {
            lease
                .map(|tip| tip.revision)
                .or_else(|| basis.authored_revision())
        }) {
            let history = remote.download_for_pull(name, base)?;
            let (_, expected, key) = native_sync_scope(
                pin,
                || Ok(history.pin().revision),
                || Ok(lease),
                project,
                into,
            )?;
            return Ok(target.receive_pull(history, into, expected, &key)?);
        }
        let history = remote.download_for_fetch(name, pin.revision)?;
        let (_, expected, key) = native_sync_scope(
            pin,
            || Ok(history.pin().revision),
            || Ok(lease),
            project,
            into,
        )?;
        return Ok(target.receive_pull(history, into, expected, &key)?);
    }
    let source = Repository::observe_native_ref(peer, name)?
        .ok_or("no such native reference on the peer")?;
    if pin
        .revision
        .is_some_and(|expected| expected != source.revision)
    {
        return Err("peer reference does not match the pinned revision".into());
    }
    let (_, expected, key) = native_sync_scope(
        pin,
        || Ok(source.revision),
        || Ok(Repository::observe_native_ref(project, into)?),
        project,
        into,
    )?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let authored_basis = pull.and_then(BranchAdvanceBasis::authored_revision);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let authored_basis = {
        let _ = pull;
        None
    };
    Ok(Repository::fetch_native_with_basis(
        project,
        peer,
        (name, source),
        into,
        expected,
        authored_basis,
        &key,
    )?)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn print_publication(result: NativePublication) -> Result<()> {
    match result {
        NativePublication::Published(receipt) => print_ref_receipt(&receipt),
        NativePublication::Stale { name, observed } => {
            if let Some(observed) = observed {
                print_reference(&name, observed)?;
            } else {
                outln!("ref={} absent", name.as_str().escape_debug())?;
            }
            Err("native push was rejected: stale reference lease (recorded result)".into())
        }
        NativePublication::Retired { name, observed } => {
            print_retired_reference(&name, observed)?;
            Err("native push was rejected: reference retired (recorded result)".into())
        }
        NativePublication::NotRecorded => {
            outln!(
                "No publication result recorded for this certificate and request key. A push may still be in flight."
            )?;
            Ok(())
        }
    }
}

fn native_push(project: &Path, args: &NativePush) -> Result<()> {
    let route = NativeRoute::resolve(
        project,
        args.peer.as_deref(),
        args.name.as_ref(),
        args.tls_config.as_deref(),
        args.delta || args.store.is_some() || args.pin.is_explicit(),
        None,
    )?;
    let (destination, name) = (&route.peer, &route.name);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some((ref target, ref peer)) = route.tls {
        let authored = if let Some((_, head)) = &route.bound {
            Some(*head)
        } else if args.pin.revision.is_some() {
            None
        } else if name.is_tag() {
            Some(
                target
                    .reference(name)?
                    .ok_or("create the local tag before pushing it")?
                    .revision,
            )
        } else {
            target.branch_context()?.0.revision
        };
        if args.delta && args.pin.request_key.is_none() {
            return Err("--delta is only for replaying an exact network push".into());
        }
        let (store, observed, supports_delta) = if args.pin.request_key.is_some() {
            (
                args.store
                    .clone()
                    .ok_or("network push replay requires --store from its original request")?,
                None,
                false,
            )
        } else {
            let (store, observed, supports_delta) = peer.observe_for_push(name)?;
            if args.store.as_ref().is_some_and(|id| *id != store) {
                return Err("native peer store does not match --store".into());
            }
            (store, observed, supports_delta)
        };
        let (revision, expected, key) = native_sync_scope(
            &args.pin,
            || authored.ok_or_else(|| "commit before pushing".into()),
            || Ok(observed),
            destination,
            name,
        )?;
        if name.is_tag() && expected.is_some() {
            return Err("tag already exists and cannot move".into());
        }
        let delta =
            args.delta || supports_delta && expected.is_some_and(|v| v.revision != revision);
        let result = if delta {
            let base = expected
                .filter(|v| v.revision != revision)
                .ok_or("--delta requires the original strict leased base")?;
            errln!("Remote store and upload: --store {store} --delta")?;
            peer.push_delta_from(target, &store, name, revision, base, &key)
        } else {
            errln!("Remote store: --store {store}")?;
            peer.push_from(target, &store, name, revision, expected, &key)
        };
        return match result {
            Ok(outcome) => print_publication(outcome),
            Err(error) => {
                errln!(
                    "Push not acknowledged. Check `avc push-status PEER --tls-config CONFIG --store {store} --request-key KEY` using the original certificate and printed request key."
                )?;
                Err(error.into())
            }
        };
    }
    if args.store.is_some() || args.delta {
        return Err("--store and --delta require a native TLS endpoint".into());
    }
    let (revision, expected, key) = native_sync_scope(
        &args.pin,
        || {
            let repo = Repository::open(project)?;
            if name.is_tag() {
                return Ok(repo
                    .reference(name)?
                    .ok_or("create the local tag before pushing it")?
                    .revision);
            }
            Ok(repo.status()?.revision.ok_or("commit before pushing")?)
        },
        || Ok(Repository::observe_native_ref(destination, name)?),
        destination,
        name,
    )?;
    print_ref_receipt(&Repository::push_native(
        project,
        destination,
        name,
        revision,
        expected,
        &key,
    )?)
}

fn native_push_status(args: &NativePushStatus) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let peer = TlsPeer::new(
            args.peer.to_str().ok_or("native endpoint must be UTF-8")?,
            &args.tls_config,
        )?;
        print_publication(peer.publication(&args.store, &args.request_key)?)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = args;
        Err("native TLS exchange requires Linux or macOS".into())
    }
}

fn native_pull(project: &Path, args: &NativePull) -> Result<()> {
    if args.prepare && !args.merge && !args.rebase {
        return Err("pull --prepare requires --merge or --rebase".into());
    }
    let merge = if args.merge {
        let message = args
            .message
            .as_deref()
            .ok_or("pull --merge requires -m MESSAGE")?;
        let author = args
            .author
            .clone()
            .or_else(|| std::env::var("AVC_AUTHOR").ok())
            .ok_or("pull --merge requires --author or AVC_AUTHOR")?;
        Some((author, message))
    } else {
        None
    };
    let basis = Repository::pin_branch_advance(project)?;
    let route = NativeRoute::resolve(
        project,
        args.peer.as_deref(),
        args.name.as_ref(),
        args.tls_config.as_deref(),
        args.into.is_some(),
        Some(&basis),
    )?;
    let into = match args.into.clone().or_else(|| route.incoming()) {
        Some(name) => name,
        None => format!("incoming/{}", route.name.as_str()).parse()?,
    };
    let fetched = native_fetch(
        project,
        route,
        &into,
        &NativeSyncPin {
            revision: None,
            expect: None,
            request_key: None,
        },
        Some(&basis),
    )?;
    print_ref_receipt(&fetched)?;

    let key = new_request_key()?;
    errln!("Pull workspace request: {key}")?;
    let revision = fetched.after.revision;
    let moved = if let Some((author, message)) = &merge {
        if args.prepare {
            Repository::merge_or_prepare_pinned_branch(
                project, revision, author, message, &key, &basis,
            )
        } else {
            Repository::merge_pinned_branch(project, revision, author, message, &key, &basis)
        }
    } else if args.rebase {
        if args.prepare {
            Repository::replay_or_prepare_pinned_branch(project, revision, &key, &basis)
        } else {
            Repository::replay_pinned_branch(project, revision, &key, &basis)
        }
    } else {
        Repository::advance_pinned_branch(project, revision, &key, &basis)
    };
    match moved {
        Ok(Some(receipt))
            if matches!(
                receipt.operation,
                avc::repository::Operation::MergePrepare { .. }
            ) =>
        {
            print_merge_preparation(&receipt)
        }
        Ok(Some(receipt)) => print_replay_progress(&receipt),
        Ok(None) => {
            outln!(
                "The current branch already contains {}.",
                fetched.after.revision
            )?;
            Ok(())
        }
        Err(error) => {
            if matches!(Repository::pending_switch(project), Ok(Some(_))) {
                errln!("A workspace operation is pending. Run `avc status` for recovery steps.")?;
            } else {
                errln!(
                    "Fetch is recorded in {}. Check status before retrying.",
                    into.as_str().escape_debug()
                )?;
                if matches!(error, avc::repository::Error::NotFastForward) {
                    errln!(
                        "Review with `avc log {revision}`. To integrate this exact tip, use `avc --experimental merge {revision} -m MESSAGE`."
                    )?;
                }
            }
            Err(error.into())
        }
    }
}

fn publish_branch_name(
    repo: &mut Repository,
    name: &BranchName,
    action: BranchNameChange,
    key: Option<String>,
) -> Result<()> {
    let key = key.map_or_else(new_request_key, Ok)?;
    errln!("Branch name request: --request-key {key}")?;
    print_branch_name_receipt(&repo.change_detached_branch_name(name, action, &key)?)
}

fn print_branch_name_receipt(receipt: &BranchNameReceipt) -> Result<()> {
    match &receipt.change {
        BranchNameChange::Create(_) => {
            outln!("Created detached branch {:?}.", receipt.name.as_str())?
        }
        BranchNameChange::Rename(target) => outln!(
            "Renamed branch {:?} to {:?}.",
            receipt.name.as_str(),
            target.as_str()
        )?,
        BranchNameChange::DeleteMerged => {
            outln!("Deleted merged branch {:?}.", receipt.name.as_str())?
        }
    }
    outln!(
        "Retained tip: {}. Request: {}. Files unchanged.",
        receipt.tip,
        receipt.key.escape_debug()
    )?;
    if let Some(merged_into) = receipt.merged_into {
        outln!("Tip was contained in {merged_into}.")?;
    }
    Ok(())
}

fn print_git_push(receipt: &GitPushReceipt) -> Result<()> {
    let target = if let Some(branch) = &receipt.new_branch {
        format!(
            "branch={:?} generation={} expected=absent base-branch={:?} base-oid={}",
            branch.branch(),
            receipt.generation,
            receipt.upstream.branch(),
            receipt.expected
        )
    } else {
        format!(
            "branch={:?} generation={} expected={}",
            receipt.upstream.branch(),
            receipt.generation,
            receipt.expected
        )
    };
    outln!(
        "upstream={} remote={:?} {target} candidate={} revision={} request={} publication={}",
        receipt.name.as_str().escape_debug(),
        receipt.upstream.remote(),
        receipt.candidate,
        receipt.revision,
        receipt.request_key.escape_debug(),
        if receipt.acknowledged {
            "acknowledged"
        } else {
            "pending"
        }
    )?;
    Ok(())
}

fn push_git(repo: &mut Repository, args: GitPush, https: &GitHttpsOptions) -> Result<()> {
    let result = if let Some(key) = args.resume {
        repo.resume_git_push(&key, https)?
    } else {
        let (name, revision, generation, commit, key) = match (
            args.revision,
            args.expected_generation,
            args.expected_commit,
            args.request_key,
        ) {
            (None, None, None, None) => {
                let (name, selection, tracked) = if let Some(name) = args.upstream {
                    let tracked = repo.git_upstream(&name)?.ok_or_else(|| {
                        avc::repository::Error::NotGitUpstream(name.clone())
                    })?;
                    (name, repo.status()?, tracked)
                } else {
                    let route = repo.default_git_upstream()?.ok_or(NO_GIT_DEFAULT)?;
                    (route.name, route.selection, route.tracked)
                };
                let revision = selection.revision.ok_or("no commit to push")?;
                let key = new_request_key()?;
                // Print before the attempt: the process may not survive to print its receipt.
                errln!("Push request {key}; check with: avc --experimental git push --resume {key}")?;
                (name, revision, tracked.tip.generation, tracked.commit, key)
            }
            (Some(revision), Some(generation), Some(commit), Some(key)) => {
                let name = args.upstream.ok_or("a pinned push requires an explicit --upstream")?;
                (name, revision, generation, commit, key)
            }
            _ => return Err("a pinned push requires --revision, --expected-generation, --expected-commit and --request-key together".into()),
        };
        repo.publish_git(
            GitPushRequest {
                key: &key,
                name: &name,
                generation,
                expected: commit,
                revision,
                create: args.create.as_deref(),
            },
            https,
        )?
    };
    match result {
        GitPushResult::Acknowledged(receipt) => print_git_push(&receipt)?,
        GitPushResult::Pending {
            receipt,
            observation,
            issue,
        } => {
            print_git_push(&receipt)?;
            if let Some(issue) = issue {
                errln!("Git publication or acknowledgement failed: {issue}")?;
            }
            let observed = match observation {
                GitPushObservation::Candidate => {
                    format!("{} (candidate observed, writer unknown)", receipt.candidate)
                }
                GitPushObservation::Other(oid) => oid.to_string(),
                GitPushObservation::Missing => "branch missing".to_owned(),
                GitPushObservation::Unavailable => "branch unavailable".to_owned(),
            };
            return Err(format!("Git publication not acknowledged; observed {observed}; this request cannot send another write").into());
        }
    }
    Ok(())
}

fn new_request_key() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
    Ok(format!("local-{:032x}", u128::from_be_bytes(bytes)))
}

fn selection_operation(
    repo: &Repository,
    generation: Option<u64>,
    key: Option<String>,
) -> Result<(u64, String)> {
    match (generation, key) {
        (None, None) => Ok((repo.status()?.generation, new_request_key()?)),
        (Some(generation), Some(key)) => Ok((generation, key)),
        _ => Err("use --expected-generation and --request-key together".into()),
    }
}

fn amend(repo: &mut Repository, args: Amend) -> Result<SelectionReceipt> {
    let (generation, key, author, message) = match (args.expected_generation, args.request_key) {
        (None, None) => {
            let current = repo.status()?;
            let previous = repo.revision(current.revision.ok_or("amend requires a commit")?)?;
            if current.root == previous.root && args.author.is_none() && args.message.is_none() {
                return Err("nothing saved to amend; capture the edited paths or supply a new message with -m".into());
            }
            (
                current.generation,
                new_request_key()?,
                args.author.unwrap_or(previous.author),
                args.message.unwrap_or(previous.message),
            )
        }
        (Some(generation), Some(key)) => (
            generation,
            key,
            args.author
                .or_else(|| std::env::var("AVC_AUTHOR").ok())
                .ok_or("pinned amend needs --author or AVC_AUTHOR")?,
            args.message.ok_or("pinned amend needs -m MESSAGE")?,
        ),
        _ => return Err("use --expected-generation and --request-key together".into()),
    };
    Ok(repo.amend(&author, &message, generation, &key)?)
}

fn commit(repo: &mut Repository, location: &Project, args: Commit) -> Result<SelectionReceipt> {
    let AuthorArgs { author, message } = args.authoring;
    if !args.hunk.is_empty() {
        let capture = args.capture.ok_or("--hunk requires --capture")?;
        if args.paths.len() != 1 {
            return Err("--hunk requires exactly one relative file path".into());
        }
        let mut paths = location.scope_paths(None, args.paths)?;
        let scope = HunkSelection::new(capture, paths.remove(0), args.hunk)?;
        let key = match args.request_key {
            Some(key) => key,
            None => new_request_key()?,
        };
        return Ok(repo.commit_hunks(&scope, &author, &message, &key)?);
    }
    let (generation, key) = match (args.expected_generation, args.capture, args.saved, args.request_key) {
        (None, None, false, None) => {
            if args.merge_parent.is_some() {
                return Err("--merge-parent requires --saved, --capture or --expected-generation".into());
            }
            let generation = repo.status()?.generation;
            let scope = if args.include_untracked {
                if !args.paths.is_empty() {
                    return Err("--include-untracked scans the whole project; omit named paths".into());
                }
                CaptureScope::including_untracked(&location.root)?
            } else if args.paths.is_empty() {
                CaptureScope::tracked(&location.root)?
            } else {
                CaptureScope::recursive_removing_missing(&location.root, location.scope_paths(None, args.paths)?)?
            };
            return match repo.commit_worktree(&scope, &author, &message, generation, &new_request_key()?) {
                Err(avc::repository::Error::SavedChangesPending) => Err(
                    "saved changes are pending; disk edits were not committed.\nReview the current saved changes with `avc diff --saved`, then commit them with `avc --experimental commit --saved -m MESSAGE`.\nIf you reviewed an exact capture, use `commit --capture KEY` instead."
                        .into(),
                ),
                result => Ok(result?),
            };
        }
        (Some(generation), None, false, Some(key)) => (generation, key),
        (None, Some(capture), false, key) => {
            let key = match key {
                Some(key) => key,
                None => new_request_key()?,
            };
            (repo.captured_source(&capture)?.generation, key)
        }
        (None, None, true, None) => (repo.status()?.generation, new_request_key()?),
        _ => return Err("--expected-generation and --request-key must be used together, or use --request-key with --capture".into()),
    };
    if !args.paths.is_empty() {
        return Err("named live paths cannot be combined with a saved selection".into());
    }
    if let Some(parent) = args.merge_parent {
        Ok(repo.commit_merge(parent.parse()?, &author, &message, generation, &key)?)
    } else {
        Ok(repo.commit(&author, &message, generation, &key)?)
    }
}

fn native_merge(project: &Path, args: &NativeMerge) -> Result<()> {
    let key = args.request_key.clone().map_or_else(new_request_key, Ok)?;
    if (args.finish.is_some() || args.cancel.is_some()) == args.revision.is_some() {
        return Err("provide a revision, --finish PREPARATION, or --cancel PREPARATION".into());
    }
    if let Some(preparation) = args.cancel.as_deref() {
        errln!("Merge cancel request: {key}")?;
        let receipt = Repository::cancel_branch_merge(project, preparation, &key)?;
        outln!("Merge cancelled. Live files were not changed.")?;
        return print_receipt(&receipt);
    }
    if args.prepare {
        let revision = args.revision.ok_or("--prepare requires a revision")?;
        errln!("Merge preparation request: {key}")?;
        let receipt = Repository::prepare_branch_merge(project, revision, &key)?;
        return print_merge_preparation(&receipt);
    }
    let message = args
        .message
        .as_deref()
        .ok_or("a merge revision requires -m MESSAGE")?;
    let author = args
        .author
        .clone()
        .or_else(|| std::env::var("AVC_AUTHOR").ok())
        .ok_or("a merge revision requires --author or AVC_AUTHOR")?;
    errln!("Merge request: {key}")?;
    let merged = if let Some(preparation) = args.finish.as_deref() {
        Repository::finish_branch_merge(project, preparation, &author, message, &key).map(Some)
    } else {
        Repository::merge_branch_here(
            project,
            args.revision.expect("checked revision"),
            &author,
            message,
            &key,
        )
    };
    match merged {
        Ok(Some(receipt)) => print_workspace_move(&receipt),
        Ok(None) => {
            outln!(
                "The current branch already contains {}.",
                args.revision.expect("checked revision")
            )?;
            Ok(())
        }
        Err(error) => {
            if matches!(Repository::pending_switch(project), Ok(Some(_))) {
                errln!(
                    "A workspace operation is pending. Run `avc status` for recovery steps and the file slot map."
                )?;
            }
            Err(error.into())
        }
    }
}

fn print_merge_preparation(receipt: &SelectionReceipt) -> Result<()> {
    outln!("Merge candidate saved. Live files and branch tip were not changed.")?;
    outln!(
        "Use `avc diff --saved` and `avc show PATH`, then resolve with `avc --experimental source resolve`."
    )?;
    let key = &receipt.request_key;
    outln!(
        "Run `avc --experimental merge --finish {key} -m MESSAGE` to finish, or `avc --experimental merge --cancel {key}` to cancel."
    )?;
    print_receipt(receipt)
}

#[derive(Clone, Copy)]
enum EditorChange {
    Pick,
    Revert,
}

fn editor_change(project: &Path, args: &SingleChange, edit: EditorChange) -> Result<()> {
    let (title, command) = match edit {
        EditorChange::Pick => ("Cherry-pick", "cherry-pick"),
        EditorChange::Revert => ("Revert", "revert"),
    };
    let key = args.request_key.clone().map_or_else(new_request_key, Ok)?;
    if (args.finish.is_some() || args.cancel.is_some()) == args.revision.is_some() {
        return Err("provide a revision, --finish PREPARATION, or --cancel PREPARATION".into());
    }
    if let Some(preparation) = args.cancel.as_deref() {
        errln!("{title} cancel request: {key}")?;
        let receipt = match edit {
            EditorChange::Pick => Repository::cancel_cherry_pick(project, preparation, &key)?,
            EditorChange::Revert => Repository::cancel_revert(project, preparation, &key)?,
        };
        outln!("{title} cancelled. Live files were not changed.")?;
        return print_receipt(&receipt);
    }
    if args.prepare {
        let revision = args.revision.ok_or("--prepare requires a revision")?;
        errln!("{title} preparation request: {key}")?;
        let receipt = match edit {
            EditorChange::Pick => Repository::prepare_cherry_pick(project, revision, &key)?,
            EditorChange::Revert => Repository::prepare_revert(project, revision, &key)?,
        };
        outln!("{title} candidate saved. Live files and branch tip were not changed.")?;
        outln!(
            "Use `avc diff --saved` and `avc show PATH`, then resolve with `avc --experimental source resolve`. Finish or cancel using preparation key {key}."
        )?;
        return print_receipt(&receipt);
    }
    let message = args
        .message
        .as_deref()
        .ok_or_else(|| format!("{command} requires -m MESSAGE"))?;
    let author = args
        .author
        .clone()
        .or_else(|| std::env::var("AVC_AUTHOR").ok())
        .ok_or_else(|| format!("{command} requires --author or AVC_AUTHOR"))?;
    errln!("{title} request: {key}")?;
    let result = match (edit, args.finish.as_deref()) {
        (EditorChange::Pick, Some(prep)) => {
            Repository::finish_cherry_pick(project, prep, &author, message, &key)
        }
        (EditorChange::Revert, Some(prep)) => {
            Repository::finish_revert(project, prep, &author, message, &key)
        }
        (EditorChange::Pick, None) => Repository::cherry_pick_here(
            project,
            args.revision.expect("checked revision"),
            &author,
            message,
            &key,
        ),
        (EditorChange::Revert, None) => Repository::revert_here(
            project,
            args.revision.expect("checked revision"),
            &author,
            message,
            &key,
        ),
    };
    report_workspace_move(project, result)
}

fn report_workspace_move(
    project: &Path,
    result: avc::repository::Result<SelectionReceipt>,
) -> Result<()> {
    match result {
        Ok(receipt) => print_workspace_move(&receipt),
        Err(error) => {
            if matches!(Repository::pending_switch(project), Ok(Some(_))) {
                errln!(
                    "A workspace operation is pending. Run `avc status` for recovery steps and the file slot map."
                )?;
            }
            Err(error.into())
        }
    }
}

fn print_replay_progress(receipt: &SelectionReceipt) -> Result<()> {
    if let avc::repository::Operation::ReplayPrepare { draft, .. } = &receipt.operation {
        print_receipt(receipt)?;
        outln!(
            "Replay stopped at {}. Branch and live files unchanged.",
            draft.checkpoint.blocked
        )?;
        let command = if draft.git.is_some() {
            "git update"
        } else {
            "restack --here"
        };
        outln!(
            "Review `avc diff --saved`, resolve the saved conflicts, then run `avc --experimental {command} --continue {}`.",
            receipt.request_key
        )?;
        Ok(())
    } else {
        print_workspace_move(receipt)
    }
}

fn print_workspace_move(receipt: &SelectionReceipt) -> Result<()> {
    use avc::repository::Operation;
    match &receipt.operation {
        Operation::BranchSwitch { name } => outln!(
            "Switched to {} in this directory.",
            name.as_str().escape_debug()
        )?,
        Operation::BranchAdvance { name } => outln!(
            "Fast-forwarded {} in this directory.",
            name.as_str().escape_debug()
        )?,
        Operation::BranchMerge { name, parent, .. } => outln!(
            "Merged {parent} into {} in this directory.",
            name.as_str().escape_debug()
        )?,
        Operation::BranchPick { name, picked, .. } => outln!(
            "Cherry-picked {picked} onto {} in this directory.",
            name.as_str().escape_debug()
        )?,
        Operation::BranchRevert { name, reverted, .. } => outln!(
            "Reverted {reverted} on {} in this directory.",
            name.as_str().escape_debug()
        )?,
        Operation::GitAdvanceHere {
            branch, upstream, ..
        } => outln!(
            "Updated {} from {} in this directory. Remote unchanged.",
            branch.as_str().escape_debug(),
            upstream.as_str().escape_debug()
        )?,
        Operation::GitMergeHere {
            branch, upstream, ..
        } => outln!(
            "Merged {} into {} in this directory. Remote unchanged.",
            upstream.as_str().escape_debug(),
            branch.as_str().escape_debug()
        )?,
        Operation::GitRebaseHere {
            branch,
            upstream,
            replay,
            merge_parent,
            ..
        } => outln!(
            "{}Replayed {} unpublished commits on {} in this directory ({}). Remote unchanged.",
            if merge_parent.is_some() {
                "Integrated the fetched Git snapshot. "
            } else {
                ""
            },
            replay.rewrites.len(),
            upstream.as_str().escape_debug(),
            branch.as_str().escape_debug()
        )?,
        Operation::RestackHere {
            branch, rewrites, ..
        } => outln!(
            "Replayed {} revisions on {} in this directory.",
            rewrites.len(),
            branch.as_str().escape_debug()
        )?,
        Operation::ShelfSave { .. } => outln!(
            "Saved unfinished work to shelf {}. Authored revision unchanged.",
            receipt.request_key
        )?,
        Operation::ShelfApply { source, .. } => {
            outln!("Applied shelf {source}. The changes are live, and the shelf is retained.")?
        }
        _ => return Err("workspace move returned an unrelated receipt".into()),
    }
    print_receipt(receipt)?;
    outln!(
        "Previous file slots: .avc/switch-{}/paths.txt",
        receipt.request_key
    )?;
    Ok(())
}

fn print_receipt(receipt: &SelectionReceipt) -> Result<()> {
    let revision = receipt
        .after
        .revision
        .map(|id| format!(" revision={id}"))
        .unwrap_or_default();
    let target = match &receipt.operation {
        avc::repository::Operation::Rebase { onto } => format!(" onto={onto}"),
        avc::repository::Operation::RevertSource { target } => {
            format!(" operation=revert-source target={target}")
        }
        avc::repository::Operation::Restack {
            base,
            onto,
            rewrites,
        } => format!(" base={base} onto={onto} rewrites={}", rewrites.len()),
        avc::repository::Operation::MergeCommit { parent } => format!(" merge-parent={parent}"),
        avc::repository::Operation::CommitWorktree { .. } => {
            " operation=commit-worktree".to_owned()
        }
        avc::repository::Operation::CommitHunks { scope } => format!(
            " operation=commit-hunks capture={} path={} hunks={:?}",
            scope.capture().escape_debug(),
            display_path(scope.path()),
            scope.numbers()
        ),
        avc::repository::Operation::Undo { target } => format!(" undo={}", target.escape_debug()),
        avc::repository::Operation::BranchSwitch { name } => {
            format!(
                " operation=branch-switch branch={}",
                name.as_str().escape_debug()
            )
        }
        avc::repository::Operation::BranchAdvance { name } => {
            format!(
                " operation=branch-advance branch={}",
                name.as_str().escape_debug()
            )
        }
        avc::repository::Operation::BranchMerge {
            name,
            parent,
            preparation,
        } => format!(
            " operation=branch-merge branch={} merge-parent={parent}{}",
            name.as_str().escape_debug(),
            preparation
                .as_ref()
                .map_or_else(String::new, |key| format!(" preparation={key}"))
        ),
        avc::repository::Operation::BranchPick {
            name,
            picked,
            preparation,
        } => format!(
            " operation=branch-pick branch={} picked={picked}{}",
            name.as_str().escape_debug(),
            preparation
                .as_ref()
                .map_or_else(String::new, |key| format!(" preparation={key}"))
        ),
        avc::repository::Operation::BranchRevert {
            name,
            reverted,
            preparation,
        } => format!(
            " operation=branch-revert branch={} reverted={reverted}{}",
            name.as_str().escape_debug(),
            preparation
                .as_ref()
                .map_or_else(String::new, |key| format!(" preparation={key}"))
        ),
        avc::repository::Operation::RevertPrepare { name, reverted } => format!(
            " operation=revert-prepare branch={} reverted={reverted}",
            name.as_str().escape_debug()
        ),
        avc::repository::Operation::RevertCancel { preparation } => {
            format!(" operation=revert-cancel preparation={preparation}")
        }
        avc::repository::Operation::PickPrepare { name, picked } => format!(
            " operation=pick-prepare branch={} picked={picked}",
            name.as_str().escape_debug(),
        ),
        avc::repository::Operation::PickCancel { preparation } => {
            format!(" operation=pick-cancel preparation={preparation}")
        }
        avc::repository::Operation::MergePrepare { name, base, parent } => format!(
            " operation=merge-prepare branch={} base={base} merge-parent={parent}",
            name.as_str().escape_debug(),
        ),
        avc::repository::Operation::MergeCancel { preparation } => {
            format!(" operation=merge-cancel preparation={preparation}")
        }
        avc::repository::Operation::Branch { name, .. } => {
            format!(" branch={}", name.as_str().escape_debug())
        }
        avc::repository::Operation::GitAdvanceHere {
            branch,
            upstream,
            generation,
        } => format!(
            " operation=git-advance-here branch={} upstream={} upstream-generation={generation}",
            branch.as_str().escape_debug(),
            upstream.as_str().escape_debug(),
        ),
        avc::repository::Operation::GitMergeHere {
            branch,
            upstream,
            generation,
            parent,
        } => format!(
            " operation=git-merge-here branch={} upstream={} upstream-generation={generation} merge-parent={parent}",
            branch.as_str().escape_debug(),
            upstream.as_str().escape_debug(),
        ),
        avc::repository::Operation::GitRebaseHere {
            branch,
            upstream,
            generation,
            preparation,
            merge_parent,
            ..
        } => format!(
            " operation=git-rebase-here branch={} upstream={} upstream-generation={generation}{}{}",
            branch.as_str().escape_debug(),
            upstream.as_str().escape_debug(),
            merge_parent.map_or_else(String::new, |id| format!(" merge-parent={id}")),
            preparation
                .as_ref()
                .map_or_else(String::new, |key| format!(" preparation={key}")),
        ),
        avc::repository::Operation::ReplayPrepare { name, draft } => {
            let (kind, target) = draft.git.as_ref().map_or_else(
                || {
                    (
                        "restack-prepare",
                        format!(
                            "base={} onto={}",
                            draft.checkpoint.base, draft.checkpoint.onto
                        ),
                    )
                },
                |git| {
                    (
                        "git-rebase-prepare",
                        format!(
                            "upstream={} upstream-generation={}{}",
                            git.upstream.as_str().escape_debug(),
                            git.observed.generation,
                            if git.basis == Some(avc::repository::GitReplayBase::Integration) {
                                format!(" merge-parent={}", git.observed.revision)
                            } else {
                                String::new()
                            }
                        ),
                    )
                },
            );
            format!(
                " operation={kind} branch={} {target} blocked={} rewritten={}",
                name.as_str().escape_debug(),
                draft.checkpoint.blocked,
                draft.checkpoint.prefix.len()
            )
        }
        avc::repository::Operation::ReplayCancel { preparation, git } => {
            let kind = if *git {
                "git-rebase-cancel"
            } else {
                "restack-cancel"
            };
            format!(" operation={kind} preparation={preparation}")
        }
        avc::repository::Operation::RestackHere {
            branch,
            base,
            onto,
            preparation,
            ..
        } => format!(
            " operation=restack-here branch={} base={base} onto={onto}{}",
            branch.as_str().escape_debug(),
            preparation
                .as_ref()
                .map_or_else(String::new, |key| format!(" preparation={key}")),
        ),
        avc::repository::Operation::ShelfSave { branch, root, .. } => format!(
            " operation=shelf-save branch={} shelf-root={root}",
            branch.as_str().escape_debug()
        ),
        avc::repository::Operation::ShelfApply {
            branch,
            source,
            preparation,
        } => format!(
            " operation=shelf-apply branch={} shelf={source}{}",
            branch.as_str().escape_debug(),
            preparation
                .as_ref()
                .map_or_else(String::new, |key| format!(" preparation={key}")),
        ),
        avc::repository::Operation::ShelfPrepare { name, source } => format!(
            " operation=shelf-prepare branch={} shelf={source}",
            name.as_str().escape_debug(),
        ),
        avc::repository::Operation::ShelfCancel { preparation } => {
            format!(" operation=shelf-cancel preparation={preparation}")
        }
        avc::repository::Operation::GitBranchUpdate(update) => format!(
            " operation={} branch={} upstream={} upstream-generation={} previous={} target={} git-tip={} to={}",
            if update.arrival {
                "git-update-arrive"
            } else {
                "git-update-depart"
            },
            update.branch.as_str().escape_debug(),
            update.upstream.as_str().escape_debug(),
            update.upstream_generation,
            update.previous,
            update.revision,
            update.commit,
            update.destination.escape_ascii(),
        ),
        avc::repository::Operation::ImportGit { commit } => format!(" foreign={commit}"),
        avc::repository::Operation::Capture { scope } => {
            format!(" capture-paths={}", scope.paths().len())
        }
        _ => String::new(),
    };
    outln!(
        "root={} generation={} request={}{}{}",
        receipt.after.root,
        receipt.after.generation,
        receipt.request_key.escape_debug(),
        revision,
        target
    )?;
    if let avc::repository::Operation::Restack { rewrites, .. }
    | avc::repository::Operation::RestackHere { rewrites, .. } = &receipt.operation
    {
        for pair in rewrites {
            outln!("Rewrite: {} -> {}", pair.before, pair.after)?;
        }
    }
    if let avc::repository::Operation::GitRebaseHere { replay, .. } = &receipt.operation {
        outln!("Replayed onto {}:", replay.onto)?;
        for pair in &replay.rewrites {
            outln!("Rewrite: {} -> {}", pair.before, pair.after)?;
        }
    }
    if let avc::repository::Operation::GitBranchUpdate(update) = &receipt.operation {
        if let Some(replay) = &update.replay {
            outln!("Replayed onto {}:", replay.onto)?;
            for pair in &replay.rewrites {
                outln!("Rewrite: {} -> {}", pair.before, pair.after)?;
            }
        }
        if let Some(parent) = update.merge_parent {
            let (merge, first_parent) = update
                .replay
                .as_ref()
                .map_or((update.revision, update.previous), |replay| {
                    (replay.onto, replay.base)
                });
            outln!("Merge: {merge} parents={first_parent} {parent}")?;
        }
    }
    if let avc::repository::Operation::Capture { scope } = &receipt.operation {
        outln!(
            "Capture directory: {}",
            scope
                .directory()
                .as_os_str()
                .as_encoded_bytes()
                .escape_ascii()
        )?;
        outln!(
            "Capture mode: {}",
            match scope.mode() {
                avc::capture::CaptureMode::Leaves => "leaves",
                avc::capture::CaptureMode::Recursive =>
                    "recursive (no ignore rules; missing selected paths refuse)",
                avc::capture::CaptureMode::RecursiveRemovingMissing =>
                    "recursive with removal of proven-missing bindings (parent coverage required)",
                avc::capture::CaptureMode::Tracked =>
                    "tracked (untracked paths omitted; includes proven deletions)",
                avc::capture::CaptureMode::IncludeUntracked =>
                    "tracked and non-ignored new paths (includes proven deletions)",
            }
        )?;
        for path in scope.paths() {
            outln!(
                "Captured: {}",
                if path.is_empty() {
                    ".".to_owned()
                } else {
                    display_path(path)
                }
            )?;
        }
    }
    Ok(())
}
fn capture_diagnostics(repo: &Repository, receipt: &SelectionReceipt) -> Result<()> {
    let witnesses = repo
        .capture_observation(&receipt.request_key)?
        .ok_or("capture receipt has no observation")?;
    let report = avc::capture::report(&witnesses)?;
    outln!(
        "Observed: files={} symlinks={} directories={}",
        report.files,
        report.symlinks,
        report.directories
    )?;
    for path in report.removed {
        outln!(
            "Removed from selected source: {} (including any selected descendants; live files not deleted)",
            display_path(&path)
        )?;
    }
    for path in report.excluded {
        outln!(
            "Unobserved administration scope: {} (not read; any selected binding retained)",
            display_path(&path)
        )?;
    }
    Ok(())
}
// Publication is already acknowledged before these optional comparisons run.
// Damaged comparison metadata must not hide a committed/recovered receipt.
fn rewrite_diagnostics(repo: &Repository, receipt: &SelectionReceipt) -> Result<()> {
    let before = repo.revision(
        receipt
            .before
            .revision
            .ok_or("rewrite receipt has no predecessor")?,
    )?;
    let after = repo.revision(
        receipt
            .after
            .revision
            .ok_or("rewrite receipt has no revision")?,
    )?;
    if receipt.before.revision == receipt.after.revision {
        errln!("Revision unchanged: already on this exact parent; generation advanced.")?;
    } else if before.root == after.root {
        errln!("Source unchanged from predecessor; a new immutable revision was published.")?;
    }
    let empty = match after.parents.as_slice() {
        [] => after.root == Object::Map(avc::Node::Leaf(Vec::new())).id()?,
        [parent] => after.root == repo.revision(*parent)?.root,
        _ => false,
    };
    if empty {
        errln!("Empty change: source equals its comparison base; predecessor retained.")?;
    }
    if matches!(receipt.operation, avc::repository::Operation::Rebase { .. })
        && repo.source_has_conflicts(after.root)?
    {
        errln!("Unresolved source conflicts preserved in the published revision.")?;
        errln!(
            "Inspect with `avc show PATH` (omit PATH for a whole-source conflict). Resolve with `avc --experimental source resolve`, then amend the rebased change with `avc --experimental amend`."
        )?;
    }
    Ok(())
}
fn read_file_bytes(path: &Path, limit: usize) -> Result<Vec<u8>> {
    // Input is an explicitly named byte supplier, not a simultaneous workspace
    // snapshot. Read bound applies even when metadata changes or is misleading.
    let file = avc::capture::open_input(path)?;
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err("input exceeds experimental object limit".into());
    }
    Ok(bytes)
}
fn source(repo: &mut Repository, command: SourceCommand) -> Result<()> {
    let receipt = match command {
        SourceCommand::Put(args) => repo.edit_source(
            args.base,
            SourceEdit::Put {
                path: &source_path(Some(&args.path))?,
                input: &args.file,
                kind: if args.symlink {
                    SourceInputKind::Symlink
                } else {
                    SourceInputKind::File {
                        executable: args.executable,
                    }
                },
            },
            args.expected_generation,
            &args.request_key,
        )?,
        SourceCommand::Mkdir(args) => repo.edit_source(
            args.base,
            SourceEdit::Mkdir(&source_path(Some(&args.path))?),
            args.expected_generation,
            &args.request_key,
        )?,
        SourceCommand::Remove(args) => repo.edit_source(
            args.base,
            SourceEdit::Remove(&source_path(Some(&args.path))?),
            args.expected_generation,
            &args.request_key,
        )?,
        SourceCommand::Move(args) => relocate(repo, args, false)?,
        SourceCommand::Copy(args) => relocate(repo, args, true)?,
        SourceCommand::Resolve(args) => {
            let (generation, key) =
                selection_operation(repo, args.expected_generation, args.request_key)?;
            let path = source_path(args.path.as_deref())?;
            let resolution = match (args.take, args.file.as_deref()) {
                (Some(take), None) => SourceResolution::Take(take),
                (None, Some(input)) => SourceResolution::File {
                    input,
                    executable: args.executable,
                },
                _ => return Err("choose --take N or --file PATH".into()),
            };
            repo.resolve_source(&path, args.expect, resolution, generation, &key)?
        }
        SourceCommand::Revert(args) => {
            let (generation, key) =
                selection_operation(repo, args.expected_generation, args.request_key)?;
            let receipt = repo.revert_source(args.revision, generation, &key)?;
            errln!(
                "Saved inverse change; review with `avc diff --saved` before committing. Working files unchanged."
            )?;
            receipt
        }
        SourceCommand::Merge(args) => {
            let (receipt, unresolved) = repo.merge_saved_source(
                args.base,
                args.left,
                args.right,
                args.expected_generation,
                &args.request_key,
            )?;
            if unresolved {
                errln!("Unresolved typed source; no marker text was substituted.")?;
            }
            receipt
        }
    };
    print_receipt(&receipt)?;
    Ok(())
}
fn relocate(repo: &mut Repository, args: Move, copy: bool) -> Result<SelectionReceipt> {
    Ok(repo.edit_source(
        args.base,
        SourceEdit::Relocate {
            source: &source_path(Some(&args.source))?,
            destination: &source_path(Some(&args.destination))?,
            copy,
            overwrite: args.overwrite,
        },
        args.expected_generation,
        &args.request_key,
    )?)
}
const NO_GIT_DEFAULT: &str = "no Git upstream configured for this branch; run `avc --experimental git upstream use NAME` or pass --upstream";

fn print_git_upstream(name: &RefName, tracked: &avc::repository::TrackedGit) -> Result<()> {
    outln!(
        "upstream={} remote={:?} branch={:?} git-tip={} revision={} generation={} state=last-observed",
        name.as_str().escape_debug(),
        tracked.upstream.remote(),
        tracked.upstream.branch(),
        tracked.commit,
        tracked.tip.revision,
        tracked.tip.generation
    )?;
    Ok(())
}

fn fetch_git(repo: &mut Repository, args: GitFetch, https: &GitHttpsOptions) -> Result<RefReceipt> {
    let provider = (&args.git_dir, &args.remote, &args.branch);
    let (commit, generation, key) = match (&args.upstream, args.commit, args.expected_generation, args.request_key) {
        (None, None, None, None) if args.into.is_none() && provider == (&None, &None, &None) => {
            let route = repo.default_git_upstream()?.ok_or(NO_GIT_DEFAULT)?;
            return Ok(repo.observe_git_upstream(&route.name, &new_request_key()?, https)?);
        }
        (Some(name), None, None, None) => {
            return Ok(repo.observe_git_upstream(name, &new_request_key()?, https)?);
        }
        (_, Some(commit), Some(generation), Some(key)) => (commit, generation, key),
        _ => return Err("a pinned fetch requires --commit, --expected-generation and --request-key together; use --upstream NAME to fetch without pins".into()),
    };
    let receipt = match (&args.into, &args.upstream, provider) {
        (Some(name), None, (Some(dir), None, None)) => {
            repo.fetch_git(dir, commit, name, generation, &key)
        }
        (Some(name), None, (None, Some(remote), Some(branch))) => repo.fetch_git_remote_with_https(
            &GitUpstream::new(remote, branch)?,
            commit,
            name,
            generation,
            &key,
            https,
        ),
        (None, Some(name), (None, None, None)) => {
            repo.refresh_git_with_https(name, generation, commit, &key, https)
        }
        _ => {
            return Err(
                "choose --upstream or use --into with --git-dir or --remote and --branch".into(),
            );
        }
    }?;
    Ok(receipt)
}

fn git_pull(project: &Path, args: GitPull, https: &GitHttpsOptions) -> Result<()> {
    let merge = if args.merge {
        let author = args
            .author
            .or_else(|| std::env::var("AVC_AUTHOR").ok())
            .ok_or("git pull --merge needs --author or AVC_AUTHOR")?;
        avc::git::validate_commit_metadata(
            &author,
            args.message.as_deref().unwrap_or("Merge Git upstream"),
        )?;
        Some((author, args.message))
    } else {
        None
    };
    let fetch_key = new_request_key()?;
    let update_key = new_request_key()?;
    errln!("Git fetch request: {fetch_key}")?;
    let fetched =
        Repository::fetch_git_for_pull_from(project, args.upstream.as_ref(), &fetch_key, https)?;
    let upstream = fetched.receipt().name.clone();
    print_ref_receipt(fetched.receipt())?;
    errln!("Git update request: {update_key}")?;
    let merge = merge.map(|(author, message)| {
        (
            author,
            message.unwrap_or_else(|| format!("Merge {}", upstream.as_str())),
        )
    });
    let moved = if args.prepare {
        Repository::replay_or_prepare_git_pull(
            project,
            fetched,
            &update_key,
            https,
            merge
                .as_ref()
                .map(|(author, message)| (author.as_str(), message.as_str())),
        )
    } else if let Some((author, message)) = merge {
        if args.rebase {
            Repository::merge_replay_git_pull(
                project,
                fetched,
                &update_key,
                https,
                &author,
                &message,
            )
        } else {
            Repository::merge_git_pull(project, fetched, &update_key, https, &author, &message)
        }
    } else if args.rebase {
        Repository::replay_git_pull(project, fetched, &update_key, https)
    } else {
        Repository::advance_git_pull(project, fetched, &update_key, https)
    };
    match moved {
        Ok(Some(receipt)) => print_replay_progress(&receipt),
        Ok(None) if args.rebase || args.merge => {
            outln!("The branch you're working on already contains the fetched Git tip.")?;
            Ok(())
        }
        Ok(None) => {
            outln!("The branch you're working on is already at the fetched Git tip.")?;
            Ok(())
        }
        Err(error) => {
            errln!(
                "Fetch is recorded under {} (request {fetch_key}).",
                upstream.as_str().escape_debug()
            )?;
            if matches!(Repository::pending_switch(project), Ok(Some(_))) {
                errln!("An update is pending. Run `avc status` for recovery steps.")?;
            }
            Err(error.into())
        }
    }
}

fn foreign_path(path: Option<&Path>) -> Result<Vec<&[u8]>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let raw = path.as_os_str().as_encoded_bytes();
    if raw.len() > 4096 {
        return Err("Git path exceeds 4096 bytes".into());
    }
    if raw == b"." {
        return Ok(Vec::new());
    }
    Ok(raw.split(|&byte| byte == b'/').collect())
}

fn run_git_foreign(args: &GitForeign) -> Result<()> {
    let open = || ForeignView::open(&args.git_dir, args.commit);
    let mut stdout = std::io::stdout().lock();
    match &args.command {
        GitForeignCommand::Status(_) => {
            let view = open()?;
            writeln!(
                stdout,
                "mode=foreign-git commit={} tree={} closure=unchecked hydration=disabled",
                view.commit(),
                view.tree()
            )?;
        }
        GitForeignCommand::List(args) => {
            let view = open()?;
            let listing = view.list(&foreign_path(args.path.as_deref())?)?;
            writeln!(
                stdout,
                "mode=foreign-git commit={} tree={} child-availability=unchecked",
                view.commit(),
                listing.tree
            )?;
            for entry in listing.entries {
                writeln!(
                    stdout,
                    "{}\t{}\t{}",
                    entry.mode.as_str(),
                    entry.oid,
                    entry.name.escape_ascii()
                )?;
            }
        }
        GitForeignCommand::Show(args) => {
            stdout.write_all(&open()?.show(&foreign_path(Some(&args.path))?)?)?
        }
        GitForeignCommand::Edit(args) => {
            let view = open()?;
            let bytes;
            let change = match (args.remove, args.file.as_deref(), args.mode.as_deref()) {
                (true, None, None) => ForeignChange::Remove,
                (false, Some(file), Some(mode @ ("100644" | "100755"))) => {
                    bytes = read_file_bytes(file, avc::repository::MAX_BLOB_BYTES)?;
                    ForeignChange::Put {
                        bytes: &bytes,
                        executable: mode == "100755",
                    }
                }
                _ => {
                    return Err(
                        "choose --remove or supply --file with --mode 100644 or 100755".into(),
                    );
                }
            };
            let result = view.edit(
                &foreign_path(Some(&args.path))?,
                args.expect,
                change,
                ForeignCommitMetadata {
                    author: &args.author,
                    message: &args.message,
                    time_seconds: args.time_seconds,
                },
            )?;
            writeln!(
                stdout,
                "mode=foreign-git commit={} tree={} parent={} publication=objects-only",
                result.commit, result.tree, result.parent
            )?;
        }
        GitForeignCommand::Push(push) => {
            let target = GitUpstream::new(&push.to, &push.branch)?;
            push_foreign(&args.git_dir, args.commit, &target, push.expected_commit)?;
            writeln!(
                stdout,
                "mode=foreign-git commit={} parent={} branch={} publication=acknowledged",
                args.commit, push.expected_commit, target.branch()
            ).map_err(|error| format!("Git publication was acknowledged but reporting failed; inspect the target branch with git ls-remote: {error}"))?;
        }
    }
    Ok(())
}

fn run(cli: CommandLine) -> Result<()> {
    if let Command::Git(git) = &cli.command
        && let GitCommand::Foreign(args) = &git.command
    {
        if matches!(
            args.command,
            GitForeignCommand::Edit(_) | GitForeignCommand::Push(_)
        ) && !cli.experimental
        {
            return Err("foreign Git object writes require --experimental".into());
        }
        git.https_options()?;
        return run_git_foreign(args);
    }
    let mutating = matches!(
        cli.command,
        Command::Init(_)
            | Command::Clone(_)
            | Command::Fetch(_)
            | Command::Pull(_)
            | Command::Push(_)
            | Command::Peer(NativePeerCommands {
                command: NativePeerCommand::Add(_) | NativePeerCommand::Remove,
            })
            | Command::Worktree(_)
            | Command::Branch(Branches {
                command: BranchCommand::New(_)
                    | BranchCommand::Create(_)
                    | BranchCommand::Attach(_)
                    | BranchCommand::Detach(_)
                    | BranchCommand::Release(_)
                    | BranchCommand::Rename(_)
                    | BranchCommand::Delete(_)
                    | BranchCommand::Switch(_)
                    | BranchCommand::Advance(_)
                    | BranchCommand::Resume(_)
                    | BranchCommand::Abort(_)
            })
            | Command::Import(_)
            | Command::Backup(Backups {
                command: BackupCommand::Restore(_)
            })
            | Command::Source(_)
            | Command::Restore(_)
            | Command::Shelf(Shelves {
                command: ShelfCommand::Save(_)
                    | ShelfCommand::Apply(_)
                    | ShelfCommand::Finish(_)
                    | ShelfCommand::Cancel(_)
            })
            | Command::Recover(Recover {
                command: RecoverCommand::Capture(_) | RecoverCommand::Displaced(_)
            })
            | Command::Commit(_)
            | Command::Capture(_)
            | Command::Amend(_)
            | Command::Merge(_)
            | Command::CherryPick(_)
            | Command::Revert(_)
            | Command::Rebase(_)
            | Command::Restack(_)
            | Command::History(History {
                command: HistoryCommand::Select(_)
                    | HistoryCommand::Undo(_)
                    | HistoryCommand::Receive(_)
                    | HistoryCommand::Fork(_)
            })
            | Command::Ref(References {
                command: RefCommand::Set(_)
                    | RefCommand::Tag(_)
                    | RefCommand::Retire(_)
                    | RefCommand::Reopen(_)
            })
            | Command::Git(Git {
                command: GitCommand::Clone(_)
                    | GitCommand::Import(_)
                    | GitCommand::ImportTag(_)
                    | GitCommand::ExportTag(_)
                    | GitCommand::Fetch(_)
                    | GitCommand::Pull(_)
                    | GitCommand::Update(_)
                    | GitCommand::Upstream(UpstreamCommands {
                        command: UpstreamCommand::Add(_)
                            | UpstreamCommand::Use(_)
                            | UpstreamCommand::Clear
                    })
                    | GitCommand::Export(_)
                    | GitCommand::Push(_),
                ..
            })
    );
    if mutating && !cli.experimental {
        return Err(
            "writes require --experimental; the format is unreleased, so keep independent backups"
                .into(),
        );
    }
    if let Command::Init(_) = cli.command {
        Repository::init(cli.repository.as_deref().unwrap_or_else(|| Path::new(".")))?;
        outln!(
            "Initialized experimental native repository; no revision authored; project files untouched."
        )?;
        return Ok(());
    }
    if let Command::Clone(args) = &cli.command {
        if cli.repository.is_some() {
            return Err(
                "clone creates a fresh project at DESTINATION; do not pass --repository".into(),
            );
        }
        check_tls_peer(&args.peer, args.tls_config.as_deref())?;
        let selected = if let Some(config) = &args.tls_config {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let peer = TlsPeer::new(
                    args.peer.to_str().ok_or("native endpoint must be UTF-8")?,
                    config,
                )?;
                let peer = if let Some(store) = &args.store {
                    peer.bind_store(store)?
                } else {
                    peer
                };
                if args.auto_checkpoint {
                    peer.clone_history_auto_checkpoint(
                        &args.name,
                        args.revision,
                        &args.destination,
                    )?
                } else if let Some(base) = &args.base_ref {
                    peer.clone_history_from_checkpoint(
                        &args.name,
                        args.revision,
                        base,
                        args.base_revision,
                        &args.destination,
                    )?
                } else if let Some(ancestor) = args.base_revision {
                    peer.clone_history_from_ancestor(
                        &args.name,
                        args.revision,
                        ancestor,
                        &args.destination,
                    )?
                } else {
                    peer.clone_history(&args.name, args.revision, &args.destination)?
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                let _ = config;
                return Err("native TLS exchange requires Linux or macOS".into());
            }
        } else {
            if args.store.is_some() {
                return Err("clone --store needs a TLS endpoint and --tls-config".into());
            }
            Repository::clone_native(&args.peer, &args.name, args.revision, &args.destination)?
        };
        outln!(
            "Cloned native reference {} into {:?}.",
            args.name.as_str().escape_debug(),
            args.destination
        )?;
        print_status(selected, "not scanned")?;
        return Ok(());
    }
    if let Command::Backup(backup) = &cli.command {
        let saved = match &backup.command {
            BackupCommand::Create(args) => {
                Repository::backup_to(&Project::locate(cli.repository)?.root, &args.output)?
            }
            BackupCommand::Restore(args) => Repository::restore_backup(&args.input, &args.to)?,
        };
        outln!(
            "root={} generation={} revision={}",
            saved.root,
            saved.generation,
            saved
                .revision
                .map_or_else(|| "unborn".to_owned(), |id| id.to_string())
        )?;
        outln!("Same-schema database snapshot; working files are not included.")?;
        return Ok(());
    }
    if let Command::Git(git) = &cli.command
        && let GitCommand::Clone(args) = &git.command
    {
        if cli.repository.is_some() {
            return Err("git clone creates a project at PATH; do not pass --repository".into());
        }
        let branch = if args.branch.starts_with("refs/heads/") {
            args.branch.clone()
        } else {
            format!("refs/heads/{}", args.branch)
        };
        let upstream = GitUpstream::new(&args.remote, &branch)?;
        let (selected, tip) =
            Repository::clone_git(&upstream, args.commit, &git.https_options()?, &args.path)?;
        let name = branch.strip_prefix("refs/heads/").unwrap();
        outln!(
            "Cloned Git branch {} at {tip} into {:?}; upstream origin/{}.",
            name.escape_debug(),
            args.path,
            name.escape_debug()
        )?;
        print_status(selected, "not scanned")?;
        return Ok(());
    }
    if let Command::Git(git) = &cli.command
        && let GitCommand::Contains(args) = &git.command
    {
        let https = git.https_options()?;
        let project = Project::locate(cli.repository)?;
        let check = Repository::git_contains(&project.root, args.revision, &args.upstream, &https)?;
        outln!(
            "revision={} projected={} upstream={} observed={} generation={} tip={} contained={}",
            args.revision,
            check.projected,
            args.upstream.as_str().escape_debug(),
            check.observed.revision,
            check.observed.generation,
            check.tip,
            check.contained
        )?;
        return Ok(());
    }
    if let Command::PushStatus(args) = &cli.command {
        return native_push_status(args);
    }
    if let Command::Ref(References { command }) = &cli.command {
        let no_local_store = || -> Result<()> {
            if cli.repository.is_some() {
                return Err("ref --peer does not use a local repository".into());
            }
            Ok(())
        };
        match command {
            RefCommand::List(args) if let Some(endpoint) = &args.peer => {
                no_local_store()?;
                return remote_ref_list(endpoint, args);
            }
            RefCommand::Show(args) if let Some(endpoint) = &args.peer => {
                no_local_store()?;
                return remote_ref_show(endpoint, args);
            }
            RefCommand::Retire(args) | RefCommand::Reopen(args)
                if let Some(endpoint) = &args.peer =>
            {
                no_local_store()?;
                return remote_ref_change(endpoint, args, matches!(command, RefCommand::Reopen(_)));
            }
            _ => {}
        }
    }
    let location = Project::locate(cli.repository)?;
    let project = &location.root;
    match &cli.command {
        Command::Show(args) if args.path_only => {
            let path = source_path(args.path.as_deref())?;
            let bytes = Repository::inspect_source_leaf(project, args.at(), &path)?;
            std::io::stdout().lock().write_all(&bytes)?;
            return Ok(());
        }
        Command::Serve(args) => {
            if !cli.experimental {
                return Err("native TLS service requires --experimental".into());
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            serve_native(project, &args.tls_config, |address| {
                outln!("Serving native history on {address}")
            })?;
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                let _ = args;
                return Err("native TLS exchange requires Linux or macOS".into());
            }
            return Ok(());
        }
        Command::Fetch(args) => {
            let route = NativeRoute::resolve(
                project,
                args.peer.as_deref(),
                args.name.as_ref(),
                args.tls_config.as_deref(),
                args.into.is_some() || args.pin.is_explicit(),
                None,
            )?;
            let into = args
                .into
                .clone()
                .or_else(|| route.incoming())
                .ok_or("fetch with an explicit peer requires --into")?;
            return print_ref_receipt(&native_fetch(project, route, &into, &args.pin, None)?);
        }
        Command::Peer(args) => return native_peer(project, &args.command),
        Command::Pull(args) => return native_pull(project, args),
        Command::Merge(args) => return native_merge(project, args),
        Command::CherryPick(args) => return editor_change(project, args, EditorChange::Pick),
        Command::Revert(args) => return editor_change(project, args, EditorChange::Revert),
        Command::Push(args) => return native_push(project, args),
        Command::Restore(args) if args.resume => {
            let key = Repository::resume_file_restore(project)?;
            outln!("Completed file restore {key}.")?;
            return Ok(());
        }
        Command::Restore(args) if args.abort => {
            let key = Repository::abort_file_restore(project)?;
            outln!("Aborted file restore {key}; did not roll back files.")?;
            return Ok(());
        }
        Command::Restore(args) if args.here.is_some() => {
            let path = args.here.as_ref().expect("guarded");
            let components = path
                .as_os_str()
                .as_encoded_bytes()
                .split(|&byte| byte == b'/')
                .map(<[u8]>::to_vec)
                .collect::<Vec<_>>();
            let key = args.request_key.clone().map_or_else(new_request_key, Ok)?;
            errln!("File restore request: --request-key {key}")?;
            if Repository::restore_file_here(project, &components, args.revision, &key)? {
                outln!(
                    "Restore {key} complete for {path:?}. To recover any original bytes: avc recover before-restore {key}"
                )?;
            } else {
                outln!("No file exchange needed for restore {key}.")?;
            }
            return Ok(());
        }
        _ => {}
    }
    if let Command::Shelf(args) = &cli.command {
        use avc::repository::{Operation, ShelfState};
        let command = &args.command;
        let key = match command {
            ShelfCommand::List(_) => {
                for entry in Repository::list_shelves(project)? {
                    let state = match entry.state {
                        ShelfState::Pending => "pending",
                        ShelfState::Saved => "saved",
                        ShelfState::Aborted => "aborted",
                    };
                    outln!(
                        "shelf={} state={state} base={} root={} branch={}",
                        entry.key,
                        entry.base,
                        entry.root,
                        entry.branch.as_str().escape_debug()
                    )?;
                }
                return Ok(());
            }
            ShelfCommand::Save(args) => {
                if args.include_untracked && !args.paths.is_empty() {
                    return Err(
                        "shelf save --include-untracked cannot be combined with paths".into(),
                    );
                }
                args.request_key.clone()
            }
            ShelfCommand::Apply(args) => args.request_key.clone(),
            ShelfCommand::Finish(args) | ShelfCommand::Cancel(args) => args.request_key.clone(),
        };
        let key = key.map_or_else(new_request_key, Ok)?;
        errln!("Shelf request: --request-key {}", key.escape_debug())?;
        let receipt = match command {
            ShelfCommand::Save(args) if args.include_untracked => {
                Repository::save_shelf_including_untracked(project, &key)
            }
            ShelfCommand::Save(args) if args.paths.is_empty() => {
                Repository::save_shelf(project, &key)
            }
            ShelfCommand::Save(args) => Repository::save_shelf_paths(
                project,
                location.scope_paths(None, args.paths.clone())?,
                &key,
            ),
            ShelfCommand::Apply(args) if args.prepare => {
                Repository::prepare_shelf_apply(project, &args.source, &key)
            }
            ShelfCommand::Apply(args) => Repository::apply_shelf(project, &args.source, &key),
            ShelfCommand::Finish(args) => {
                Repository::finish_shelf_apply(project, &args.preparation, &key)
            }
            ShelfCommand::Cancel(args) => {
                Repository::cancel_shelf_apply(project, &args.preparation, &key)
            }
            ShelfCommand::List(_) => unreachable!("shelf list returned above"),
        }
        .inspect_err(|_| {
            if matches!(Repository::pending_switch(project), Ok(Some(_))) {
                let _ = errln!(
                    "A workspace operation is pending. Run `avc status` for recovery steps."
                );
            }
        })?;
        return match receipt.operation {
            Operation::ShelfPrepare { .. } => {
                outln!(
                    "Saved conflicting shelf application; live files are unchanged. See `avc status`."
                )?;
                print_receipt(&receipt)
            }
            Operation::ShelfCancel { .. } => print_receipt(&receipt),
            _ => print_workspace_move(&receipt),
        };
    }
    if let Command::Worktree(Worktrees {
        command: WorktreeCommand::Add(args),
    }) = &cli.command
    {
        let selected = if let Some(name) = &args.branch {
            let selected =
                Repository::add_branch_worktree(project, name, &args.path, &new_request_key()?)?;
            outln!(
                "Opened branch {} at {:?}.",
                name.as_str().escape_debug(),
                args.path
            )?;
            selected
        } else {
            let selected = Repository::add_worktree(project, args.revision, &args.path)?;
            outln!("Added detached worktree at {:?}.", args.path)?;
            selected
        };
        print_status(selected, "not scanned")?;
        return Ok(());
    }
    if let Command::Branch(Branches {
        command: BranchCommand::List(args),
    }) = &cli.command
    {
        let branches = Repository::branches(project, args.after.as_ref(), args.limit)?;
        if branches.is_empty() {
            outln!("No branches in this range.")?;
        }
        for branch in branches {
            let location = match branch.location {
                BranchLocation::Here => "this worktree",
                BranchLocation::OtherWorktree => "another worktree",
                BranchLocation::Detached => "not attached",
            };
            outln!(
                "{} {} ({})",
                branch.name.as_str().escape_debug(),
                branch.revision,
                location
            )?;
        }
        return Ok(());
    }
    if let Command::Branch(Branches {
        command: BranchCommand::Path(args),
    }) = &cli.command
    {
        let path = Repository::branch_path(project, &args.name)?;
        if args.print0 {
            let mut out = std::io::stdout().lock();
            out.write_all(path.as_os_str().as_encoded_bytes())?;
            out.write_all(b"\0")?;
        } else {
            let plain = path
                .to_str()
                .filter(|s| !s.chars().any(char::is_control))
                .ok_or("branch path is not plain text; use --print0 to read the exact path")?;
            outln!("{plain}")?;
        }
        return Ok(());
    }
    if let Command::Branch(Branches {
        command: BranchCommand::Release(args),
    }) = &cli.command
    {
        let receipt = Repository::release_lost_branch(project, &args.name, &new_request_key()?)?;
        outln!(
            "Released branch {}. Files unchanged.",
            args.name.as_str().escape_debug()
        )?;
        print_receipt(&receipt)?;
        return Ok(());
    }
    if let Command::Branch(args) = &cli.command {
        let switched = match &args.command {
            BranchCommand::Switch(args) => {
                let key = new_request_key()?;
                match Repository::switch_branch(project, &args.name, &key) {
                    Ok(None) => {
                        outln!("Already on {}.", args.name.as_str().escape_debug())?;
                        return Ok(());
                    }
                    Ok(Some(receipt)) => Some(receipt),
                    Err(error) => {
                        if matches!(Repository::pending_switch(project), Ok(Some(_))) {
                            errln!(
                                "A workspace operation is pending. Run `avc status` for recovery steps and the file slot map."
                            )?;
                        }
                        return Err(error.into());
                    }
                }
            }
            BranchCommand::Advance(args) => {
                let key = match &args.request_key {
                    Some(key) => key.clone(),
                    None => new_request_key()?,
                };
                errln!("Branch advance request: {key}")?;
                match Repository::advance_branch_here(project, args.revision, &key) {
                    Ok(None) => {
                        outln!("Already at {}.", args.revision)?;
                        return Ok(());
                    }
                    Ok(Some(receipt)) => Some(receipt),
                    Err(error) => {
                        if matches!(Repository::pending_switch(project), Ok(Some(_))) {
                            errln!(
                                "A workspace operation is pending. Run `avc status` for recovery steps and the file slot map."
                            )?;
                        }
                        return Err(error.into());
                    }
                }
            }
            BranchCommand::Resume(_) => Some(Repository::resume_switch(project)?),
            BranchCommand::Abort(_) => {
                let key = Repository::abort_switch(project)?;
                outln!(
                    "Workspace operation stopped. The current branch and files were left untouched. Some changes may already be on disk."
                )?;
                outln!(
                    "Inspect current changes with `avc status`. File slot map: .avc/switch-{key}/paths.txt"
                )?;
                return Ok(());
            }
            _ => None,
        };
        if let Some(receipt) = switched {
            print_workspace_move(&receipt)?;
            return Ok(());
        }
    }
    if let Command::Status(args) = cli.command {
        return status(&location, args);
    }
    if let Command::Diff(args) = cli.command {
        return diff(&location, args);
    }
    if let Command::History(History {
        command: HistoryCommand::Fork(args),
    }) = &cli.command
    {
        use avc::repository::ForkPoint;
        let point = match (args.revision, args.capture.as_deref()) {
            (Some(id), None) => ForkPoint::Revision(id),
            (None, Some(key)) => ForkPoint::Capture(key),
            _ => {
                return Err("history fork requires exactly one of --revision and --capture".into());
            }
        };
        let saved = Repository::fork_to(project, point, &args.to)?;
        print_status(saved, "not scanned")?;
        outln!(
            "Opened an independent project at {:?}; source selection and files untouched.",
            args.to
        )?;
        return Ok(());
    }
    if let Command::History(History {
        command: HistoryCommand::Operations(args),
    }) = &cli.command
    {
        let operations = Repository::selection_operations_before(project, args.before, args.limit)?;
        if operations.is_empty() {
            if args.before.is_some() {
                outln!("No earlier local selection operations.")?;
            } else {
                outln!("No local selection operations.")?;
            }
        }
        let revision = |selection: Selection| {
            selection
                .revision
                .map_or_else(|| "unborn".to_owned(), |id| id.to_string())
        };
        for operation in operations {
            outln!(
                "generation={} operation={} request={:?} before-root={} after-root={} before-revision={} after-revision={}",
                operation.after.generation,
                operation.kind,
                operation.request_key,
                operation.before.root,
                operation.after.root,
                revision(operation.before),
                revision(operation.after),
            )?;
        }
        return Ok(());
    }
    if let Command::Verify(Verify { storage: true, .. }) = &cli.command {
        let objects = Repository::verify_storage(project)?;
        outln!(
            "Verified SQLite integrity, foreign keys and {objects} native object records. All direct owning links are present. No working files checked."
        )?;
        return Ok(());
    }
    let mut repo = Repository::open(project)?;
    match cli.command {
        Command::Init(_)
        | Command::Clone(_)
        | Command::Fetch(_)
        | Command::Pull(_)
        | Command::Merge(_)
        | Command::CherryPick(_)
        | Command::Revert(_)
        | Command::Push(_)
        | Command::PushStatus(_)
        | Command::Peer(_)
        | Command::Serve(_)
        | Command::Shelf(_)
        | Command::Backup(_)
        | Command::Status(_)
        | Command::Diff(_)
        | Command::Worktree(_) => {
            unreachable!()
        }
        Command::Branch(args) => {
            let command = match args.command {
                BranchCommand::Create(args) => {
                    return publish_branch_name(
                        &mut repo,
                        &args.name,
                        BranchNameChange::Create(args.revision),
                        args.request_key,
                    );
                }
                BranchCommand::Rename(args) => {
                    return publish_branch_name(
                        &mut repo,
                        &args.name,
                        BranchNameChange::Rename(args.to),
                        args.request_key,
                    );
                }
                BranchCommand::Delete(args) => {
                    return publish_branch_name(
                        &mut repo,
                        &args.name,
                        BranchNameChange::DeleteMerged,
                        args.request_key,
                    );
                }
                BranchCommand::Receipt(args) => {
                    return print_branch_name_receipt(
                        &repo
                            .branch_name_receipt(&args.request_key)?
                            .ok_or("no such branch name receipt")?,
                    );
                }
                command => command,
            };
            let (selection, current) = repo.branch_context()?;
            let (action, name, verb) = match command {
                BranchCommand::New(args) => (BranchAction::New, args.name, "Created and attached"),
                BranchCommand::Attach(args) => (BranchAction::Attach, args.name, "Attached"),
                BranchCommand::Detach(_) => (
                    BranchAction::Detach,
                    current.ok_or("This worktree is already detached.")?,
                    "Detached",
                ),
                BranchCommand::List(_)
                | BranchCommand::Path(_)
                | BranchCommand::Release(_)
                | BranchCommand::Create(_)
                | BranchCommand::Rename(_)
                | BranchCommand::Delete(_)
                | BranchCommand::Receipt(_)
                | BranchCommand::Switch(_)
                | BranchCommand::Advance(_)
                | BranchCommand::Resume(_)
                | BranchCommand::Abort(_) => {
                    unreachable!()
                }
            };
            let receipt =
                repo.change_branch(action, &name, selection.generation, &new_request_key()?)?;
            outln!(
                "{verb} branch {}. Files unchanged.",
                name.as_str().escape_debug()
            )?;
            print_receipt(&receipt)?;
        }
        Command::Git(args) => {
            let https = args.https_options()?;
            match args.command {
                GitCommand::Clone(_) => unreachable!(),
                GitCommand::Import(args) => {
                    let receipt = repo.import_git(&args.git_dir, args.commit, &args.request_key)?;
                    print_receipt(&receipt)?;
                    errln!(
                        "Native import anchor with retained foreign Git ancestry boundary; no Git refs or files changed."
                    )?;
                }
                GitCommand::ImportTag(args) => {
                    let name = format!("tags/{}", args.tag.name).parse()?;
                    let key = args.request_key.map_or_else(new_request_key, Ok)?;
                    print_ref_receipt(&repo.import_git_tag(
                        &args.tag.git_dir,
                        &name,
                        args.commit,
                        &key,
                    )?)?;
                }
                GitCommand::ExportTag(args) => {
                    let name: RefName = format!("tags/{}", args.name).parse()?;
                    let commit = repo.export_git_tag(&args.git_dir, &name)?;
                    outln!(
                        "ref=refs/{} commit={commit} policy=avc.git.export/v1",
                        name.as_str().escape_debug()
                    )?;
                }
                GitCommand::Fetch(args) => print_ref_receipt(&fetch_git(&mut repo, args, &https)?)?,
                GitCommand::Pull(args) => {
                    drop(repo);
                    git_pull(project, args, &https)?;
                }
                GitCommand::Update(args) => {
                    let key = args.request_key.map_or_else(new_request_key, Ok)?;
                    errln!("Git update request: {}", key.escape_debug())?;
                    let pending_hint = |_: &avc::repository::Error| {
                        if matches!(Repository::pending_switch(project), Ok(Some(_))) {
                            let _ = errln!(
                                "An update is pending. Run `avc status` for recovery steps."
                            );
                        }
                    };
                    if let Some(preparation) = args.r#continue.or(args.cancel.clone()) {
                        if !https.is_empty() {
                            return Err("HTTPS options cannot be used when continuing or cancelling a replay".into());
                        }
                        drop(repo);
                        if args.cancel.is_some() {
                            return print_receipt(&Repository::cancel_git_rebase(
                                project,
                                &preparation,
                                &key,
                            )?);
                        }
                        let receipt = Repository::continue_git_rebase(project, &preparation, &key)
                            .inspect_err(pending_hint)?;
                        return print_replay_progress(&receipt);
                    }
                    let upstream = args
                        .upstream
                        .ok_or("git update needs --upstream, --continue, or --cancel")?;
                    if args.prepare && !args.merge {
                        drop(repo);
                        return print_replay_progress(&Repository::prepare_git_rebase(
                            project, &upstream, &key, &https,
                        )?);
                    }
                    let author;
                    let message;
                    let mode = if args.merge {
                        author = args
                            .author
                            .or_else(|| std::env::var("AVC_AUTHOR").ok())
                            .ok_or("git update --merge needs --author or AVC_AUTHOR")?;
                        message = args
                            .message
                            .unwrap_or_else(|| format!("Merge {}", upstream.as_str()));
                        if args.prepare {
                            drop(repo);
                            return print_replay_progress(&Repository::prepare_git_merge_rebase(
                                project, &upstream, &author, &message, &key, &https,
                            )?);
                        }
                        if args.to.is_none() {
                            drop(repo);
                            let integrate = if args.rebase {
                                Repository::merge_rebase_git_here
                            } else {
                                Repository::merge_git_here
                            };
                            return print_workspace_move(
                                &integrate(project, &upstream, &author, &message, &key, &https)
                                    .inspect_err(pending_hint)?,
                            );
                        }
                        if args.rebase {
                            GitUpdateMode::MergeRebase {
                                author: &author,
                                message: &message,
                            }
                        } else {
                            GitUpdateMode::Merge {
                                author: &author,
                                message: &message,
                            }
                        }
                    } else if args.rebase {
                        GitUpdateMode::Rebase
                    } else {
                        GitUpdateMode::Advance
                    };
                    drop(repo);
                    if let Some(to) = &args.to {
                        let receipt = Repository::update_git_worktree(
                            project, &upstream, to, &key, &https, mode,
                        )?;
                        print_receipt(&receipt)?;
                        outln!(
                            "Update recorded in the new linked worktree. Old working files and remote unchanged."
                        )?;
                    } else {
                        let update = if args.rebase {
                            Repository::rebase_git_here
                        } else {
                            Repository::advance_git_here
                        };
                        let receipt =
                            update(project, &upstream, &key, &https).inspect_err(pending_hint)?;
                        print_workspace_move(&receipt)?;
                    }
                }
                GitCommand::Upstream(args) => match args.command {
                    UpstreamCommand::Add(args) => {
                        let upstream = GitUpstream::new(&args.remote, &args.branch)?;
                        print_ref_receipt(&repo.track_git_with_https(
                            &args.name,
                            &upstream,
                            args.commit,
                            &args.request_key,
                            &https,
                        )?)?;
                    }
                    UpstreamCommand::Show(args) => {
                        let tracked = repo
                            .git_upstream(&args.name)?
                            .ok_or(avc::repository::Error::NotGitUpstream(args.name.clone()))?;
                        print_git_upstream(&args.name, &tracked)?;
                    }
                    UpstreamCommand::Use(args) => {
                        let branch = repo.configure_git_upstream(Some(&args.name))?;
                        outln!(
                            "local-branch={:?} upstream={} default=git",
                            branch.as_str(),
                            args.name.as_str().escape_debug()
                        )?;
                    }
                    UpstreamCommand::Current => match repo.default_git_upstream()? {
                        Some(route) => {
                            outln!("local-branch={:?}", route.branch.as_str())?;
                            print_git_upstream(&route.name, &route.tracked)?;
                        }
                        None => outln!("{NO_GIT_DEFAULT}")?,
                    },
                    UpstreamCommand::Clear => {
                        let branch = repo.configure_git_upstream(None)?;
                        outln!(
                            "local-branch={:?} default=none; upstream observations retained",
                            branch.as_str()
                        )?;
                    }
                },
                GitCommand::Export(args) => {
                    let revision = match args.revision {
                        Some(id) => id,
                        None => {
                            let current = repo.status()?;
                            let id = current
                                .revision
                                .ok_or("Git export requires an authored revision")?;
                            if repo.revision(id)?.root != current.root {
                                return Err("Git export refuses selected-but-uncommitted source; commit it or select --revision explicitly".into());
                            }
                            id
                        }
                    };
                    let oid = if args.require_connected {
                        repo.export_git_connected(&args.git_dir, revision)?
                    } else {
                        repo.export_git(&args.git_dir, revision)?
                    };
                    outln!(
                        "commit={oid} revision={revision} policy=avc.git.export/v1 publication=objects-only"
                    )?;
                    errln!(
                        "Candidate objects only: no Git ref, index, worktree or network publication. Git timestamps use floor seconds; exact native nanoseconds remain in audit headers."
                    )?;
                }
                GitCommand::Push(args) => push_git(&mut repo, args, &https)?,
                GitCommand::Foreign(_) | GitCommand::Contains(_) => {
                    unreachable!("Git inspection handled before writable repository open")
                }
                GitCommand::Origins(args) => {
                    let head = args.revision.or(repo.status()?.revision);
                    let origins = match head {
                        Some(id) => repo.git_origins(id)?,
                        None => Vec::new(),
                    };
                    if origins.is_empty() {
                        outln!(
                            "No retained foreign Git boundary; this does not certify an authentic Git root."
                        )?;
                    }
                    for origin in origins {
                        if !repo.revision(origin.revision)?.parents.is_empty() {
                            outln!(
                                "continuation={} foreign={} ancestry=native",
                                origin.revision,
                                origin.commit
                            )?;
                            continue;
                        }
                        outln!(
                            "anchor={} foreign={} foreign-parents={} ancestry=foreign",
                            origin.revision,
                            origin.commit,
                            origin.parents.len()
                        )?;
                        for parent in origin.parents {
                            outln!("foreign-parent={parent}")?;
                        }
                    }
                }
            }
        }
        Command::Show(args) => {
            let path = source_path(args.path.as_deref())?;
            match repo.inspect_source(args.at(), &path, args.variant)? {
                InspectedSource::Bytes(bytes) => std::io::stdout().lock().write_all(&bytes)?,
                InspectedSource::Directory(entries) => {
                    for (name, entry) in entries {
                        outln!("{}\t{}", name.escape_ascii(), entry_text(&entry))?;
                    }
                }
                InspectedSource::Conflict(id, conflict) => {
                    outln!("Conflict {id}")?;
                    for (index, (entry, count)) in conflict.positive.iter().enumerate() {
                        outln!("take={} +{count} {}", index + 1, entry_text(entry))?;
                    }
                    for (entry, count) in &conflict.negative {
                        outln!("-{count} {}", entry_text(entry))?;
                    }
                }
            }
        }
        Command::Verify(args) => {
            let root = selected(&repo, args.root)?;
            repo.verify(root)?;
            outln!("Complete present closure verified: {root}")?;
        }
        Command::Export(args) => {
            if args.history {
                let snapshot = if args.large_blobs {
                    repo.export_large_blob_history_file(&args.output, args.capture.as_deref())?
                } else if let Some(key) = &args.capture {
                    repo.export_capture_history_file(key, &args.output)?
                } else {
                    repo.export_history_file(&args.output)?
                };
                let scope = args
                    .capture
                    .map_or_else(|| "selected".to_owned(), |key| format!("capture {key:?}"));
                let head = snapshot
                    .revision
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "unborn".to_owned());
                outln!(
                    "Exported {scope} history: root={} revision={head}; retained Git origins included when needed; named refs, local operations, instance/workspace and derived Git maps excluded.",
                    snapshot.root
                )?;
            } else {
                let root = selected(&repo, args.root)?;
                repo.export_file(root, &args.output)?;
                outln!(
                    "Exported exact source closure {root}; authored history, named refs and private operations excluded."
                )?;
            }
        }
        Command::Import(args) => {
            let input = avc::capture::open_input(&args.input)?;
            let receipt = if args.large_blobs {
                repo.import_large_blob_history(input, &args.request_key)?
            } else if args.history {
                repo.import_history(input, &args.request_key)?
            } else {
                repo.import(input, &args.request_key)?
            };
            print_receipt(&receipt)?;
        }
        Command::Restore(args) => {
            let to = args
                .to
                .ok_or("use --to DIR, --here PATH, --resume or --abort")?;
            if let Some(revision) = args.revision {
                let root = repo.revision(revision)?.root;
                materialize_source(&repo, root, &to)?;
                outln!(
                    "Materialized revision {revision} (source {root}) into {}; selection unchanged, no workspace registered.",
                    to.display()
                )?;
            } else {
                let root = selected(&repo, args.root)?;
                materialize_source(&repo, root, &to)?;
                outln!(
                    "Materialized {root} into {}; no workspace registered.",
                    to.display()
                )?;
            }
        }
        Command::Recover(args) => match args.command {
            RecoverCommand::List(list) => {
                let captures = if list.linked {
                    repo.linked_captured_sources(list.after.as_deref(), list.limit)?
                } else {
                    repo.captured_sources(list.after.as_deref(), list.limit)?
                };
                for capture in captures {
                    let revision = capture
                        .after
                        .revision
                        .map_or_else(|| "unborn".to_owned(), |id| id.to_string());
                    outln!(
                        "capture={:?} root={} generation={} revision={revision}",
                        capture.request_key,
                        capture.after.root,
                        capture.after.generation
                    )?;
                }
            }
            RecoverCommand::BeforeRestore(args) => {
                std::io::stdout().lock().write_all(
                    &repo
                        .file_before_restore(&args.request_key)?
                        .ok_or("the path was absent before restore; there are no original bytes")?,
                )?;
            }
            RecoverCommand::Workspace(_) => {
                drop(repo);
                let Some(report) = Repository::inspect_pending_move(project)? else {
                    outln!("No workspace move is pending in this directory.")?;
                    return Ok(());
                };
                outln!(
                    "Pending workspace move {} to {}",
                    report.request_key,
                    report.target.as_str().escape_debug()
                )?;
                let (mut ready, mut applied, mut blocked) = (0, 0, 0);
                let mut has_displaced = false;
                for path in report.paths {
                    let (state, reason) = match &path.state {
                        WorkspacePathState::Ready => {
                            ready += 1;
                            ("ready", None)
                        }
                        WorkspacePathState::Applied => {
                            applied += 1;
                            ("applied", None)
                        }
                        WorkspacePathState::Blocked(reason) => {
                            blocked += 1;
                            ("blocked", Some(reason))
                        }
                    };
                    has_displaced |= path.displaced_file;
                    let displaced = if path.displaced_file {
                        " (displaced file in escrow)"
                    } else {
                        ""
                    };
                    outln!("{state}: {}{displaced}", display_path(&path.path))?;
                    if let Some(reason) = reason {
                        outln!("  {}", reason.escape_debug())?;
                    }
                }
                outln!("\nPaths checked: {ready} ready, {applied} applied, {blocked} blocked.")?;
                if blocked == 0 {
                    outln!(
                        "Next: `avc --experimental branch resume`. AVC checks the paths again before moving files."
                    )?;
                } else {
                    outln!("Resume is blocked. Inspect the paths marked blocked above.")?;
                    outln!(
                        "To stop, run `avc --experimental branch abort`. This leaves the files as they are; it does not undo the move."
                    )?;
                }
                if has_displaced {
                    outln!(
                        "Copy a displaced file with `avc --experimental recover displaced {} PATH --to NEW_DIR`.",
                        report.request_key
                    )?;
                }
            }
            RecoverCommand::Displaced(args) => {
                drop(repo);
                let path = args
                    .path
                    .as_os_str()
                    .as_encoded_bytes()
                    .split(|&byte| byte == b'/')
                    .map(<[u8]>::to_vec)
                    .collect::<Vec<_>>();
                let (bytes, executable) =
                    Repository::displaced_workspace_file(project, &args.request_key, &path)?;
                let basename = path.last().ok_or("expected a file path")?;
                let mut engine = Engine::new();
                let root = engine.empty()?;
                let blob = engine.blob(bytes)?;
                let root = engine.edit(
                    root,
                    &[Edit {
                        path: vec![basename.clone()],
                        expected: Entry::Absent,
                        value: Entry::File { blob, executable },
                    }],
                )?;
                avc::materialize::restore(&engine, root, &args.to).map_err(|error| {
                    format!("{error}; escrow is unchanged; destination may be incomplete—use a different fresh directory")
                })?;
                outln!(
                    "Copied {} into {:?}; no existing files replaced.",
                    display_path(&path),
                    args.to
                )?;
            }
            RecoverCommand::Capture(capture) => {
                let after = if capture.linked {
                    repo.linked_captured_source(&capture.request_key)?
                } else {
                    repo.captured_source(&capture.request_key)?
                };
                materialize_source(&repo, after.root, &capture.to)?;
                outln!(
                    "Recovered capture {:?} source={} into {}; selection unchanged, no workspace registered.",
                    capture.request_key,
                    after.root,
                    capture.to.display()
                )?;
            }
        },
        Command::Receipt(args) => {
            let receipt = repo
                .receipt(&args.request_key)?
                .ok_or("request has no committed receipt; no success may be assumed")?;
            match receipt {
                avc::repository::Receipt::Selection(receipt) => print_receipt(&receipt)?,
                avc::repository::Receipt::Ref(receipt) => print_ref_receipt(&receipt)?,
                avc::repository::Receipt::GitPush(receipt) => print_git_push(&receipt)?,
            }
        }
        Command::Ref(args) => match args.command {
            RefCommand::Show(args) => {
                let name = args.name.parse()?;
                match repo.reference_state(&name)? {
                    RefState::Absent => return Err("reference does not exist".into()),
                    RefState::Live(value) => print_reference(&name, value)?,
                    RefState::Retired(value) => print_retired_reference(&name, value)?,
                }
            }
            RefCommand::Compare(args) => {
                let name: RefName = args.name.parse()?;
                let compared = repo.compare_reference(&name)?;
                let state = match (compared.head, compared.ahead, compared.behind) {
                    (None, _, _) => "unborn",
                    (Some(_), 0, 0) => "equal",
                    (Some(_), _, 0) => "ahead",
                    (Some(_), 0, _) => "behind",
                    (Some(_), _, _) => "diverged",
                };
                let head = compared
                    .head
                    .map_or_else(|| "unborn".to_owned(), |id| id.to_string());
                outln!(
                    "reference={} generation={} revision={} head={head} ahead={} behind={} state={state} ancestry=native",
                    name.as_str().escape_debug(),
                    compared.observed.generation,
                    compared.observed.revision,
                    compared.ahead,
                    compared.behind
                )?;
            }
            RefCommand::Retire(args) => {
                let receipt = repo.retire_reference(
                    &args.name.parse()?,
                    parse_ref_lease(&args.expect)?,
                    &args.request_key,
                )?;
                print_ref_receipt(&receipt)?;
            }
            RefCommand::Reopen(args) => {
                let receipt = repo.reopen_reference(
                    &args.name.parse()?,
                    parse_ref_lease(&args.expect)?,
                    &args.request_key,
                )?;
                print_ref_receipt(&receipt)?;
            }
            RefCommand::List(args) => {
                let after = args.after.as_deref().map(str::parse).transpose()?;
                for named in repo.references(after.as_ref(), args.limit)? {
                    print_reference(&named.name, named.value)?;
                }
            }
            RefCommand::Set(args) => {
                let name = args.name.parse()?;
                let receipt = repo.set_reference(
                    &name,
                    args.revision,
                    args.expected_generation,
                    &args.request_key,
                )?;
                print_ref_receipt(&receipt)?;
            }
            RefCommand::Tag(args) => {
                let name: RefName = format!("tags/{}", args.name).parse()?;
                let key = args.request_key.map_or_else(new_request_key, Ok)?;
                print_ref_receipt(&repo.create_tag(&name, args.revision, &key)?)?;
            }
        },
        Command::Source(args) => source(&mut repo, args.command)?,
        Command::Capture(args) => {
            let human = args.request_key.is_none();
            let (generation, key) =
                selection_operation(&repo, args.expected_generation, args.request_key)?;
            let paths = location.scope_paths(args.from.as_deref(), args.paths)?;
            let directory = args.from.as_deref().unwrap_or(project);
            let scope = if args.include_untracked {
                CaptureScope::including_untracked(directory)?
            } else if args.tracked {
                CaptureScope::tracked(directory)?
            } else if args.remove_missing {
                CaptureScope::recursive_removing_missing(directory, paths)?
            } else if args.recursive {
                CaptureScope::recursive(directory, paths)?
            } else {
                CaptureScope::new(directory, paths)?
            };
            let receipt = repo.capture(&scope, generation, &key)?;
            print_receipt(&receipt)?;
            if let Err(error) = capture_diagnostics(&repo, &receipt) {
                errln!("Capture committed; observation diagnostics unavailable: {error}")?;
            }
            outln!(
                "Pinned selected source; no revision authored and no live files written. Unselected source retained. Not an atomic filesystem snapshot."
            )?;
            if human {
                // Generated keys contain only shell-safe ASCII. Do not print
                // arbitrary user-supplied keys as part of runnable commands.
                outln!("Review: avc diff --text --capture {key}")?;
                outln!("Commit: avc --experimental commit --capture {key} -m MESSAGE")?;
            } else {
                outln!("Review: avc diff --text --capture CAPTURE_KEY")?;
                outln!(
                    "Author: avc --experimental commit --capture CAPTURE_KEY --request-key NEW_KEY --author AUTHOR -m MESSAGE"
                )?;
                outln!(
                    "Cancel: avc --experimental history undo CAPTURE_KEY --expected-generation {} --request-key NEW_KEY",
                    receipt.after.generation
                )?;
                outln!(
                    "Use the same --repository; replace CAPTURE_KEY with the request key above and NEW_KEY with a fresh key."
                )?;
            }
        }
        Command::Commit(args) => print_receipt(&commit(&mut repo, &location, args)?)?,
        Command::Amend(args) => {
            let human = args.request_key.is_none();
            let receipt = amend(&mut repo, args)?;
            print_receipt(&receipt)?;
            if human {
                errln!("Amended from saved source. Edits on disk were not included.")?;
            }
            if let Err(error) = rewrite_diagnostics(&repo, &receipt) {
                errln!("Amend committed; comparison diagnostics unavailable: {error}")?;
            }
        }
        Command::Rebase(args) => {
            let (generation, key) =
                selection_operation(&repo, args.expected_generation, args.request_key)?;
            let receipt = repo.rebase(args.onto, generation, &key)?;
            print_receipt(&receipt)?;
            errln!("Replayed saved history only; working files unchanged.")?;
            if let Err(error) = rewrite_diagnostics(&repo, &receipt) {
                errln!("Rebase committed; comparison diagnostics unavailable: {error}")?;
            }
        }
        Command::Restack(args) => {
            if let Some(preparation) = args.r#continue.or(args.cancel.clone()) {
                let key = args.request_key.map_or_else(new_request_key, Ok)?;
                drop(repo);
                if args.cancel.is_some() {
                    return print_receipt(&Repository::cancel_restack(
                        project,
                        &preparation,
                        &key,
                    )?);
                }
                errln!("Restack request: {}", key.escape_debug())?;
                return print_replay_progress(&Repository::continue_restack(
                    project,
                    &preparation,
                    &key,
                )?);
            }
            let base = args
                .base
                .ok_or("restack needs --base and --onto, --continue, or --cancel")?
                .parse()?;
            let onto = args.onto.ok_or("restack needs --onto")?.parse()?;
            if args.here {
                let key = match args.request_key {
                    Some(key) => key,
                    None if args.expected_generation.is_some() => {
                        return Err("use --expected-generation with --request-key".into());
                    }
                    None => new_request_key()?,
                };
                drop(repo);
                if args.prepare {
                    return print_replay_progress(&Repository::prepare_restack_draft(
                        project,
                        base,
                        onto,
                        args.expected_generation,
                        &key,
                    )?);
                }
                let receipt =
                    Repository::restack_here(project, base, onto, args.expected_generation, &key)?;
                print_workspace_move(&receipt)?;
            } else {
                let (generation, key) =
                    selection_operation(&repo, args.expected_generation, args.request_key)?;
                print_receipt(&repo.restack(base, onto, generation, &key)?)?;
                errln!("Replayed saved history only; working files unchanged.")?;
            }
        }
        Command::History(args) => match args.command {
            HistoryCommand::Select(args) => {
                let revision = args.revision.parse()?;
                let receipt =
                    repo.select_revision(revision, args.expected_generation, &args.request_key)?;
                print_receipt(&receipt)?;
                outln!(
                    "Selected stored revision source/head; no checkout, live files or named refs changed."
                )?;
            }
            HistoryCommand::Operations(_) => unreachable!("operations opens a read-only store"),
            HistoryCommand::Undo(args) => {
                let (target, generation, request_key) =
                    match (args.operation, args.expected_generation, args.request_key) {
                        (Some(target), Some(generation), Some(key)) => (target, generation, key),
                        (None, None, None) => {
                            let latest = Repository::selection_operations(project, 1)?
                                .pop().ok_or("no local selection operation to undo")?;
                            if latest.kind == "undo" {
                                return Err("latest operation is already an undo; see `avc history operations` for its request and generation".into());
                            }
                            (latest.request_key, latest.after.generation, new_request_key()?)
                        }
                        _ => return Err("use no arguments or specify OPERATION_KEY, --expected-generation and --request-key together".into()),
                    };
                let receipt = repo.undo(&target, generation, &request_key)?;
                print_receipt(&receipt)?;
                errln!(
                    "Local source/head selection restored under a new generation; filesystem and remotes unchanged."
                )?;
            }
            HistoryCommand::Receive(args) => {
                let name = args.into.parse()?;
                let input = avc::capture::open_input(&args.input)?;
                let receive = if args.large_blobs {
                    Repository::receive_large_blob_history
                } else {
                    Repository::receive_history
                };
                let receipt = receive(
                    &mut repo,
                    input,
                    &name,
                    args.revision,
                    args.expected_generation,
                    &args.request_key,
                )?;
                print_ref_receipt(&receipt)?;
            }
            HistoryCommand::Fork(_) => unreachable!("fork opens its own stores"),
            HistoryCommand::MergeBase(args) => {
                let base = repo.merge_base(args.left.parse()?, args.right.parse()?)?;
                outln!(
                    "base-revision={} base-root={} left-root={} right-root={}",
                    base.revision,
                    base.root,
                    base.left_root,
                    base.right_root
                )?;
            }
        },
        Command::Blame(args) => {
            use avc::repository::LineOrigin;

            let file = repo.blame(args.revision, &source_path(Some(&args.path))?)?;
            let mut output = std::io::stdout().lock();
            for (index, line) in file.lines.into_iter().enumerate() {
                let content = &file.text[line.range];
                let number = index + 1;
                let original = line.original_line;
                match line.origin.as_ref() {
                    LineOrigin::Native { revision, author } => writeln!(
                        output,
                        "{number}\t{revision}:{original}\t{author:?}\t{content:?}"
                    )?,
                    LineOrigin::GitBoundary { revision } => writeln!(
                        output,
                        "{number}\t{revision}:{original}\t[Git boundary]\t{content:?}"
                    )?,
                }
            }
        }
        Command::Log(args) => {
            let start = if let Some(name) = args.branch {
                Some(repo.branch_tip(&name)?.ok_or("unknown branch")?)
            } else if let Some(name) = args.name {
                Some(repo.reference(&name)?.ok_or("unknown native ref")?.revision)
            } else {
                args.revision
            };
            let graph = args.all_parents || args.exclude.is_some();
            let scoped = args.path.is_some();
            let records = if let Some(path) = args.path.as_deref() {
                repo.log_path(
                    start,
                    args.exclude,
                    args.all_parents,
                    &source_path(Some(path))?,
                    args.limit,
                )?
            } else if graph {
                repo.log_graph(start, args.exclude, args.limit)?
            } else {
                repo.log(start, args.limit)?
            };
            let mut output = std::io::stdout().lock();
            for (id, revision) in records {
                let change: String = revision
                    .change
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                writeln!(
                    output,
                    "Revision: {id}\nChange: {change}\nSource: {}\nAuthor: {}\nTime: {} ns UTC (offset {} minutes)",
                    revision.root,
                    revision.author.escape_debug(),
                    revision.time_ns,
                    revision.timezone_minutes
                )?;
                if (graph || scoped) && revision.git_origin.is_some() && revision.parents.is_empty()
                {
                    writeln!(output, "Boundary: Git import (native history stops here)")?;
                }
                for parent in revision.parents {
                    writeln!(output, "Parent: {parent}")?;
                }
                writeln!(output, "Message: {}\n", revision.message.escape_debug())?;
            }
        }
    }
    Ok(())
}
fn main() -> std::process::ExitCode {
    match run(CommandLine::parse()).and_then(|()| Ok(std::io::stdout().flush()?)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            let _ = errln!("avc: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
