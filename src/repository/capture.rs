//! Explicit capture selects pinned bytes; it does not author or write live files.
use super::{observed_payloads::ObservedPayloads, *};
use crate::{
    capture::{CaptureMode, CaptureReport, MAX_WITNESS_BYTES, Observation, UntrackedPath},
    engine::{Difference, ObservationTree, ObservationView},
};
use std::borrow::Cow;

/// Exact requested filesystem scope and inclusion/removal policy. Ordinary
/// recursive scopes include new descendants; tracked scope omits new names.
/// Removal requires a removal mode and guarded raw parent membership.
/// Relative directory inputs become absolute lexically;
/// constructing retry identity never opens the source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CaptureScope {
    directory: PathBuf,
    paths: Vec<Vec<Vec<u8>>>,
    mode: CaptureMode,
}
impl CaptureScope {
    /// Select explicit file or symlink leaves only.
    pub fn new(directory: &Path, paths: Vec<Vec<Vec<u8>>>) -> Result<Self> {
        Self::with_mode(directory, paths, CaptureMode::Leaves)
    }
    /// Include complete existing directory descendants. An empty path selects
    /// the root directory. Missing previously selected bindings still refuse.
    pub fn recursive(directory: &Path, paths: Vec<Vec<Vec<u8>>>) -> Result<Self> {
        Self::with_mode(directory, paths, CaptureMode::Recursive)
    }
    /// Also remove selected missing raw-name bindings using complete successful
    /// parent enumeration, including directly requested tracked paths. Missing
    /// filesystem parents and untracked typos still refuse. A directly named
    /// directory can be replaced by a file or link only at the exact raw name
    /// and only if its old descendants are safe to remove. Unselected sibling
    /// payloads are not captured.
    pub fn recursive_removing_missing(directory: &Path, paths: Vec<Vec<Vec<u8>>>) -> Result<Self> {
        Self::with_mode(directory, paths, CaptureMode::RecursiveRemovingMissing)
    }
    /// Capture the whole selected source, excluding untracked live names.
    /// Includes removals proved by successful parent enumeration.
    pub fn tracked(directory: &Path) -> Result<Self> {
        Self::with_mode(directory, vec![vec![]], CaptureMode::Tracked)
    }
    /// Observe tracked changes and non-ignored new paths, including subdirectories.
    pub fn including_untracked(directory: &Path) -> Result<Self> {
        Self::with_mode(directory, vec![vec![]], CaptureMode::IncludeUntracked)
    }
    fn with_mode(
        directory: &Path,
        mut paths: Vec<Vec<Vec<u8>>>,
        mode: CaptureMode,
    ) -> Result<Self> {
        let directory = std::path::absolute(directory)?;
        if directory
            .components()
            .any(|p| matches!(p, std::path::Component::ParentDir))
        {
            return Err(invalid("capture directory must not contain '..'"));
        }
        if directory.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(invalid("capture directory contains NUL"));
        }
        if directory.as_os_str().as_encoded_bytes().len() > 4096 {
            return Err(Error::Limit("capture directory path"));
        }
        crate::capture::validate_paths(&paths, mode)?;
        paths.sort();
        Ok(Self {
            directory,
            paths,
            mode,
        })
    }
    pub fn directory(&self) -> &Path {
        &self.directory
    }
    pub fn paths(&self) -> &[Vec<Vec<u8>>] {
        &self.paths
    }

    pub fn mode(&self) -> CaptureMode {
        self.mode
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        let mut out = b"AVCCAP03".to_vec();
        out.push(self.mode as u8);
        let root = self.directory.as_os_str().as_encoded_bytes();
        out.extend_from_slice(&(root.len() as u32).to_le_bytes());
        out.extend_from_slice(root);
        self.append_paths(&mut out);
        out
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn shelf_scope(&self) -> [u8; 32] {
        // The plan already pins the worktree. Bind the scan policy and the
        // sorted project-relative paths, not the spelling of the project path.
        let mut out = b"AVCSHELF01".to_vec();
        out.push(self.mode as u8);
        self.append_paths(&mut out);
        *blake3::hash(&out).as_bytes()
    }

    fn append_paths(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.paths.len() as u32).to_le_bytes());
        for path in &self.paths {
            out.extend_from_slice(&(path.len() as u16).to_le_bytes());
            for part in path {
                out.extend_from_slice(&(part.len() as u16).to_le_bytes());
                out.extend_from_slice(part);
            }
        }
    }
    #[cfg(unix)]
    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        use std::os::unix::ffi::OsStringExt;
        fn take<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
            if input.len() < len {
                return Err(invalid("truncated capture scope"));
            }
            let (value, rest) = input.split_at(len);
            *input = rest;
            Ok(value)
        }
        fn number(input: &mut &[u8], width: usize) -> Result<usize> {
            let mut n = 0usize;
            for (i, b) in take(input, width)?.iter().enumerate() {
                n |= usize::from(*b) << (i * 8);
            }
            Ok(n)
        }
        if bytes.len() > 131072 {
            return Err(Error::Limit("stored capture scope"));
        }
        let mut input = bytes;
        if take(&mut input, 8)? != b"AVCCAP03" {
            return Err(invalid("capture scope version"));
        }
        let mode = CaptureMode::try_from(take(&mut input, 1)?[0])?;
        let len = number(&mut input, 4)?;
        if len > 4096 {
            return Err(Error::Limit("capture directory path"));
        }
        let directory = PathBuf::from(std::ffi::OsString::from_vec(
            take(&mut input, len)?.to_vec(),
        ));
        if !directory.is_absolute() {
            return Err(invalid("stored capture directory is not absolute"));
        }
        let count = number(&mut input, 4)?;
        if count == 0 || count > 1024 {
            return Err(Error::Limit("stored capture paths"));
        }
        let mut paths = Vec::with_capacity(count);
        for _ in 0..count {
            let count = number(&mut input, 2)?;
            if count > 256 {
                return Err(invalid("stored capture path components"));
            }
            let mut path = Vec::with_capacity(count);
            for _ in 0..count {
                let len = number(&mut input, 2)?;
                if len > 255 {
                    return Err(invalid("stored capture basename"));
                }
                path.push(take(&mut input, len)?.to_vec());
            }
            paths.push(path);
        }
        let scope = Self::with_mode(&directory, paths, mode)?;
        if !input.is_empty() || scope.encode() != bytes {
            return Err(invalid("noncanonical capture scope"));
        }
        Ok(scope)
    }
    #[cfg(not(unix))]
    pub(super) fn decode(_: &[u8]) -> Result<Self> {
        Err(invalid("capture requires Unix"))
    }
}

/// Metadata from one committed capture, not a payload-health certificate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapturedSource {
    pub request_key: String,
    pub after: Selection,
}

/// An ephemeral comparison against one pinned selection. Never a receipt or a
/// claim that live files were observed at one instant.
#[derive(Debug)]
pub struct WorktreeStatus {
    pub selected: Selection,
    pub basis: Id,
    pub differences: Vec<Difference>,
    pub observed: CaptureReport,
}

/// Both comparisons use one pinned worktree state. During integration preparation,
/// live files are compared with the prior authored root. The saved comparison
/// and conflict flags come from verified roots regardless of the live scan.
#[derive(Debug)]
pub struct StatusReport {
    pub selected: Selection,
    pub branch: Option<BranchName>,
    pub preparation: Option<SelectionReceipt>,
    pub saved: Vec<Difference>,
    pub authored_has_conflicts: bool,
    pub saved_has_conflicts: bool,
    pub live: LiveComparison,
}

/// A live failure is not an empty or partial comparison. Consumers can show
/// the independently verified saved status and still report the failure.
#[derive(Debug)]
pub enum LiveComparison {
    NotRequested,
    Compared(LiveStatus),
    Failed(Error),
}

impl StatusReport {
    fn require_live_success(self) -> Result<Self> {
        match self.live {
            LiveComparison::Failed(error) => Err(error),
            _ => Ok(self),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum LiveBasis {
    Saved(Id),
    BeforePreparation(Id),
}

impl LiveBasis {
    pub(super) fn root(self) -> Id {
        match self {
            Self::Saved(root) | Self::BeforePreparation(root) => root,
        }
    }
}

#[derive(Debug)]
pub struct LiveStatus {
    pub differences: Vec<Difference>,
    pub observed: CaptureReport,
    /// Present only when untracked names were requested.
    pub untracked: Option<Vec<UntrackedPath>>,
}

/// One read-only inspection of a worktree. Recovery advice and selection
/// are pinned together before any live paths are scanned.
pub struct StatusInspection {
    repo: Repository,
    selected: Selection,
    branch: Option<BranchName>,
    preparation: Option<SelectionReceipt>,
    pending_switch: Option<(BranchName, String)>,
    pending_restore: Option<String>,
}

impl StatusInspection {
    pub fn open(project: &Path) -> Result<Self> {
        let repo = Repository::open_for_inspection(project)?;
        let tx = repo.connection.unchecked_transaction()?;
        let selected = selection(&tx, repo.worktree)?;
        let branch = branch::attached(&tx, repo.worktree)?;
        let preparation = branch_switch::active_draft(&tx, repo.worktree, selected)?;
        let pending_switch = branch_switch::read_pending_switch(&tx, repo.worktree)?;
        let pending_restore = branch_switch::read_pending_restore(&tx, repo.worktree)?;
        tx.commit()?;
        Ok(Self {
            repo,
            selected,
            branch,
            preparation,
            pending_switch,
            pending_restore,
        })
    }

    pub fn pending_switch(&self) -> Option<(&BranchName, &str)> {
        self.pending_switch
            .as_ref()
            .map(|(branch, key)| (branch, key.as_str()))
    }

    pub fn pending_file_restore(&self) -> Option<&str> {
        self.pending_restore.as_deref()
    }

    /// Compare the pinned saved source with the authored revision. If a live
    /// scope is supplied, also observe that scope against the pinned basis.
    pub fn report(self, live: Option<&CaptureScope>) -> Result<StatusReport> {
        self.compare(live, false)
    }

    /// Compare tracked files and discover untracked names in this directory.
    pub fn project_report(self, directory: &Path) -> Result<StatusReport> {
        let scope = CaptureScope::tracked(directory)?;
        self.compare(Some(&scope), true)
    }

    fn compare(self, live: Option<&CaptureScope>, discover: bool) -> Result<StatusReport> {
        let Self {
            repo,
            selected,
            branch,
            preparation,
            ..
        } = self;
        let head = history::authored_root(&repo.connection, selected.revision)?;
        let mut view = repo.inspect_sources([head, selected.root], source_limits())?;
        let authored_has_conflicts = view.has_conflicts(head)?;
        let saved_has_conflicts = view.has_conflicts(selected.root)?;
        let saved = view.diff(head, selected.root)?;
        let live = if let Some(scope) = live {
            let (basis, conflicted) = if preparation.is_some() {
                (head, authored_has_conflicts)
            } else {
                (selected.root, saved_has_conflicts)
            };
            match compare_live(&mut view, basis, scope, discover) {
                Ok(comparison) => LiveComparison::Compared(comparison),
                // A conflicted basis may block the scan. Keep the verified
                // saved report, but don't present partial live results.
                Err(error) if conflicted => LiveComparison::Failed(error),
                Err(error) => return Err(error),
            }
        } else {
            LiveComparison::NotRequested
        };
        Ok(StatusReport {
            selected,
            branch,
            preparation,
            saved,
            authored_has_conflicts,
            saved_has_conflicts,
            live,
        })
    }
}

fn observe_scope(
    engine: &mut Engine,
    base: Id,
    scope: &CaptureScope,
) -> Result<(Observation, BTreeSet<Id>)> {
    // Resolve the explicitly supplied root only. Trusted roots such as macOS
    // /var commonly contain aliases. The observer anchors every descendant.
    let directory = scope.directory().canonicalize()?;
    crate::capture::observe_verified(engine, base, &directory, scope.paths(), scope.mode())
}

pub(super) fn require_worktree_commit_base(
    connection: &Connection,
    selected: Selection,
) -> Result<()> {
    if selected.root != history::authored_root(connection, selected.revision)? {
        return Err(Error::SavedChangesPending);
    }
    Ok(())
}

struct PreparedObservation {
    observed: Observation,
    bodies: ObservedPayloads,
    metadata: BTreeMap<Id, Vec<u8>>,
    missing: Vec<Id>,
}

impl PreparedObservation {
    fn payload(&self, id: Id) -> Result<Cow<'_, [u8]>> {
        if let Some(bytes) = self.metadata.get(&id) {
            return Ok(Cow::Borrowed(bytes));
        }
        self.bodies.get(id)?.ok_or(Error::MissingObject(id))
    }

    fn install(&self, tx: &Connection) -> Result<()> {
        staged_objects::install_records(tx, self.missing.iter().copied(), |id| self.payload(id))
    }
}

/// One finished scan with a checked base and independently checked candidate.
pub(super) struct ScopedObservation {
    pub observed: Observation,
    pub view: ObservationView,
    pub owning: BTreeSet<Id>,
}

fn check_observation(
    base: Id,
    observed: &Observation,
    owning: &BTreeSet<Id>,
    committing: bool,
) -> Result<()> {
    if committing {
        if observed.root == base {
            return Err(invalid(
                "nothing to commit in the observed scope; name new paths explicitly",
            ));
        }
        if owning.iter().any(|id| id.kind == crate::CONFLICT_KIND) {
            return Err(invalid("unresolved conflicts in the proposed source"));
        }
    }
    if observed.witnesses.is_empty() || observed.witnesses.len() > MAX_WITNESS_BYTES {
        return Err(Error::Limit("capture observation witness bytes"));
    }
    Ok(())
}

/// Keep the checked base's metadata. Send new bodies to the caller only
/// after the guarded read; the observer never reopens a path for its payload.
struct CaptureTree<'a, F> {
    view: ObservationView,
    record: F,
    connection: &'a Connection,
    directory: &'a Path,
}

impl<F: FnMut(&Path, Id, Vec<u8>) -> Result<()>> ObservationTree for CaptureTree<'_, F> {
    type BlobError = Error;
    const MAX_OBSERVED_BYTES: usize = crate::capture::MAX_OBSERVED_BYTES;

    fn read(&self, root: Id, path: &[Vec<u8>]) -> crate::Result<Entry> {
        self.view.read(root, path)
    }
    fn list(&self, root: Id) -> crate::Result<Vec<(Vec<u8>, Entry)>> {
        self.view.list(root)
    }
    fn put(
        &mut self,
        root: Id,
        path: &[Vec<u8>],
        expected: Entry,
        value: Entry,
    ) -> crate::Result<Id> {
        self.view.put(root, path, expected, value)
    }
    fn empty(&mut self) -> crate::Result<Id> {
        self.view.empty()
    }
    fn directory(&mut self, entries: Vec<(Vec<u8>, Entry)>) -> crate::Result<Id> {
        self.view.directory(entries)
    }
    fn blob(&mut self, bytes: Vec<u8>) -> Result<Id> {
        let id = self.view.record_blob(&bytes)?;
        // An equal ID in the view is not proof that two payloads are equal.
        if self.view.is_retained(id) {
            with_object_payload(self.connection, id, |retained| {
                // `record_blob` hashed the observed bytes. Exact equality
                // authenticates this row without hashing the same bytes again.
                if retained != bytes {
                    Object::verify_blob(id, retained)?;
                    return Err(invalid("object collision"));
                }
                Ok(())
            })?
            .ok_or(Error::MissingObject(id))?;
        } else {
            (self.record)(self.directory, id, bytes)?;
        }
        Ok(id)
    }
}

fn compare_live(
    view: &mut ObservationView,
    root: Id,
    scope: &CaptureScope,
    discover: bool,
) -> Result<LiveStatus> {
    let directory = scope.directory().canonicalize()?;
    let (observation, untracked) = crate::capture::observe_tree(
        view,
        root,
        &directory,
        scope.paths(),
        scope.mode(),
        discover,
    )?;
    Ok(LiveStatus {
        differences: view.diff_observed(root, observation.root)?,
        observed: crate::capture::report(&observation.witnesses)?,
        untracked: discover.then_some(untracked),
    })
}

impl Repository {
    /// Authenticate every retained owning record within its source's budget.
    /// Only canonical metadata and blob identities survive the proof.
    fn inspect_sources<const N: usize>(
        &self,
        roots: [Id; N],
        bounds: crate::engine::Limits,
    ) -> Result<ObservationView> {
        self.ensure_idle()?;
        let mut statement = self
            .connection
            .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        let checked = source_inventory::verify_sources(roots, bounds, |id| {
            read_graph_record(&mut statement, id)
        })?;
        Ok(checked.into_observation(bounds, MAX_BLOB_BYTES))
    }

    /// Compare pinned saved and optionally live source, verifying both retained roots.
    pub fn inspect_status(project: &Path, live: Option<&CaptureScope>) -> Result<StatusReport> {
        StatusInspection::open(project)?
            .report(live)?
            .require_live_success()
    }

    /// Inspect tracked edits and discover untracked names against one selection.
    pub fn inspect_project_status(project: &Path, directory: &Path) -> Result<StatusReport> {
        StatusInspection::open(project)?
            .project_report(directory)?
            .require_live_success()
    }

    /// Read the exact authored and saved sources for review, without a live
    /// scan. As with explicit two-source review, each root pays its own limit.
    pub fn preview_saved(project: &Path) -> Result<(Engine, [Id; 2])> {
        let repo = Self::open_for_inspection(project)?;
        let [head, saved] = repo.saved_review_roots()?;
        Ok((repo.load_review_sources(head, saved)?, [head, saved]))
    }

    pub(super) fn saved_review_roots(&self) -> Result<[Id; 2]> {
        let selected = self.status()?;
        let head = history::authored_root(&self.connection, selected.revision)?;
        Ok([head, selected.root])
    }

    /// Read the comparison basis and an ephemeral live candidate. The candidate
    /// is not stored or selected. A later capture observes live files anew.
    pub fn preview_worktree(project: &Path, scope: &CaptureScope) -> Result<(Engine, [Id; 2])> {
        let repo = Self::open_for_inspection(project)?;
        let (_, basis) = repo.live_basis()?;
        let basis = basis.root();
        let mut engine = repo.load_root(basis)?;
        let (observed, _) = observe_scope(&mut engine, basis, scope)?;
        Ok((engine, [basis, observed.root]))
    }

    pub(super) fn live_basis(&self) -> Result<(Selection, LiveBasis)> {
        let tx = self.connection.unchecked_transaction()?;
        let selected = selection(&tx, self.worktree)?;
        let basis = match branch_switch::active_draft(&tx, self.worktree, selected)? {
            Some(draft) => LiveBasis::BeforePreparation(branch_switch::draft_basis(&tx, &draft)?),
            None => LiveBasis::Saved(selected.root),
        };
        tx.commit()?;
        Ok((selected, basis))
    }

    /// Compare a bounded live scope to the live comparison basis using capture's
    /// observation policy. Neither repository state nor live files are updated.
    /// A later capture is a new observation, not confirmation of these bytes.
    pub fn inspect_worktree(project: &Path, scope: &CaptureScope) -> Result<WorktreeStatus> {
        let repo = Self::open_for_inspection(project)?;
        let (selected, basis) = repo.live_basis()?;
        let basis = basis.root();
        let mut view = repo.inspect_sources([basis], source_limits())?;
        let LiveStatus {
            differences,
            observed,
            ..
        } = compare_live(&mut view, basis, scope, false)?;
        Ok(WorktreeStatus {
            selected,
            basis,
            differences,
            observed,
        })
    }

    /// Inspect only bindings in the selected source. Raw names in tracked
    /// directories still establish absence; new live payloads are not read.
    pub fn inspect_tracked_worktree(project: &Path, directory: &Path) -> Result<WorktreeStatus> {
        Self::inspect_worktree(project, &CaptureScope::tracked(directory)?)
    }

    /// List retained captures by exact request key from one SQL snapshot.
    /// Neither the live filesystem nor source payloads are read.
    pub fn captured_sources(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CapturedSource>> {
        self.list_captures(after, limit, false)
    }

    /// List capture metadata from linked worktrees, including lost registrations.
    /// Only the primary can do this. No linked paths or source payloads are read.
    pub fn linked_captured_sources(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CapturedSource>> {
        self.require_primary_recovery()?;
        self.list_captures(after, limit, true)
    }

    fn list_captures(
        &self,
        after: Option<&str>,
        limit: usize,
        linked: bool,
    ) -> Result<Vec<CapturedSource>> {
        self.ensure_idle()?;
        if let Some(key) = after {
            check_request_key(key)?;
        }
        if limit > 1000 {
            return Err(Error::Limit("capture list (maximum 1000 records)"));
        }
        let mut statement = self.connection.prepare(if linked {
            "SELECT request_key, after_root, after_generation, after_revision FROM operations
             WHERE kind = 'capture' AND worktree > ?1 AND request_key > ?2 ORDER BY request_key LIMIT ?3"
        } else {
            "SELECT request_key, after_root, after_generation, after_revision FROM operations
             WHERE kind = 'capture' AND worktree = ?1 AND request_key > ?2 ORDER BY request_key LIMIT ?3"
        })?;
        let worktree = if linked {
            PRIMARY_WORKTREE
        } else {
            self.worktree
        };
        let mut rows = statement.query(params![worktree, after.unwrap_or(""), limit as i64])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            let request_key: String = row.get(0)?;
            check_request_key(&request_key)?;
            let after = decode_selection((row.get(1)?, row.get(2)?, row.get(3)?))?;
            if after.generation == 0 {
                return Err(invalid("capture receipt has an initial generation"));
            }
            result.push(CapturedSource { request_key, after });
        }
        Ok(result)
    }

    /// Resolve a committed capture's exact after-selection, with the usual
    /// receipt durability fence. Use `load_root` before trusting its source.
    pub fn captured_source(&self, key: &str) -> Result<Selection> {
        check_request_key(key)?;
        Self::capture_after(self.receipt(key)?)
    }

    /// Resolve a linked worktree's committed capture for source recovery only.
    /// This does not grant access to the owning selection or its mutations.
    /// Use `load_root` to verify the recovered source before materializing it.
    pub fn linked_captured_source(&self, key: &str) -> Result<Selection> {
        self.ensure_idle()?;
        self.require_primary_recovery()?;
        check_request_key(key)?;
        let owner: Option<i64> = self
            .connection
            .query_row(
                "SELECT worktree FROM operations
             WHERE request_key = ?1 AND kind = 'capture' AND worktree > ?2",
                params![key, PRIMARY_WORKTREE],
                |row| row.get(0),
            )
            .optional()?;
        // The operation row is immutable. Decode it under its actual owner,
        // without weakening the scope checks for ordinary receipt access.
        let prior = match owner {
            Some(owner) => receipt(&self.connection, key, Some(owner))?,
            None => None,
        };
        let after = Self::capture_after(prior)?;
        durability_fence(&self.connection)?;
        Ok(after)
    }

    fn require_primary_recovery(&self) -> Result<()> {
        if self.worktree != PRIMARY_WORKTREE {
            return Err(invalid(
                "linked capture recovery requires the primary worktree",
            ));
        }
        Ok(())
    }

    fn capture_after(prior: Option<Receipt>) -> Result<Selection> {
        match prior {
            Some(Receipt::Selection(SelectionReceipt {
                operation: Operation::Capture { .. },
                after,
                ..
            })) => Ok(after),
            _ => Err(invalid(
                "this operation requires a committed capture receipt",
            )),
        }
    }

    /// Observe explicit existing scopes once, then atomically select their exact
    /// bytes under the current source CAS. Unselected source and authored head
    /// remain unchanged. A retry recovers the original observation without any
    /// source filesystem access, even after later edits or selection changes.
    pub fn capture(
        &mut self,
        scope: &CaptureScope,
        expected: u64,
        key: &str,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(key)?;
        if let Some(prior) = self.selection_receipt(key)? {
            return self.reconcile_capture(prior, expected, scope);
        }
        let before = self.status()?;
        if before.generation != expected {
            if let Some(prior) = self.selection_receipt(key)? {
                return self.reconcile_capture(prior, expected, scope);
            }
            return Err(Error::Stale {
                expected,
                actual: before.generation,
            });
        }
        let prepared = self.prepare_observation(before.root, scope, false)?;
        self.publish_with(
            expected,
            key,
            Mutation::Capture {
                root: prepared.observed.root,
                scope,
                witnesses: &prepared.observed.witnesses,
            },
            |tx| prepared.install(tx),
        )
    }

    /// Observe changed tracked source or an explicit scope and publish one commit.
    /// Requires the selected source to match its authored head (or empty at init).
    /// A committed retry returns the same observed bytes without opening live files.
    pub fn commit_worktree(
        &mut self,
        scope: &CaptureScope,
        author: &str,
        message: &str,
        expected: u64,
        key: &str,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(key)?;
        if let Some(prior) = self.selection_receipt(key)? {
            return self.reconcile_worktree_commit(prior, expected, scope, author, message);
        }
        history::validate_authoring(author, message)?;
        let before = self.status()?;
        if before.generation != expected {
            if let Some(prior) = self.selection_receipt(key)? {
                return self.reconcile_worktree_commit(prior, expected, scope, author, message);
            }
            return Err(Error::Stale {
                expected,
                actual: before.generation,
            });
        }
        if let Err(error) = require_worktree_commit_base(&self.connection, before) {
            if matches!(error, Error::SavedChangesPending) {
                // An in-progress operation owns the selection, not the user’s
                // next commit. Prefer its recovery guidance on this refusal path.
                branch_switch::require_no_pending(&self.connection, Some(self.worktree))?;
                branch_switch::require_no_draft(&self.connection, self.worktree)?;
            }
            return Err(error);
        }
        let prepared = self.prepare_observation(before.root, scope, true)?;
        self.publish_with(
            expected,
            key,
            Mutation::CommitWorktree {
                root: prepared.observed.root,
                scope,
                witnesses: &prepared.observed.witnesses,
                author,
                message,
            },
            |tx| prepared.install(tx),
        )
    }

    pub(super) fn reconcile_worktree_commit(
        &self,
        prior: SelectionReceipt,
        expected: u64,
        scope: &CaptureScope,
        author: &str,
        message: &str,
    ) -> Result<SelectionReceipt> {
        if prior.before.generation != expected
            || !matches!(&prior.operation, Operation::CommitWorktree { scope: saved } if saved == scope)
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

    fn prepare_observation(
        &self,
        base: Id,
        scope: &CaptureScope,
        committing: bool,
    ) -> Result<PreparedObservation> {
        let mut bodies = ObservedPayloads::default();
        let ScopedObservation {
            observed,
            view,
            owning,
        } = self.observe_changed_payloads(base, scope, |directory, id, bytes| {
            bodies.record(directory, id, bytes)
        })?;
        check_observation(base, &observed, &owning, committing)?;
        bodies.retain_owning(&owning);
        let metadata = view
            .observed_metadata()
            .filter(|(id, _)| owning.contains(id))
            .map(|(id, object)| Ok((id, encode_bounded(object)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let mut ids = bodies
            .ids()
            .chain(metadata.keys().copied())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        let mut prepared = PreparedObservation {
            observed,
            bodies,
            metadata,
            missing: Vec::new(),
        };
        prepared.missing =
            staged_objects::missing_records(&self.connection, ids, |id| prepared.payload(id))?;
        Ok(prepared)
    }

    pub(super) fn observe_changed_payloads(
        &self,
        base: Id,
        scope: &CaptureScope,
        record: impl FnMut(&Path, Id, Vec<u8>) -> Result<()>,
    ) -> Result<ScopedObservation> {
        let view = self.inspect_sources([base], source_limits())?.for_capture();
        // Only the explicitly trusted root may pass through canonicalize.
        let directory = scope.directory().canonicalize()?;
        let mut tree = CaptureTree {
            view,
            record,
            connection: &self.connection,
            directory: &directory,
        };
        let (observed, _) = crate::capture::observe_tree(
            &mut tree,
            base,
            &directory,
            scope.paths(),
            scope.mode(),
            false,
        )?;
        let owning = tree.view.verify_candidate(observed.root)?;
        Ok(ScopedObservation {
            observed,
            view: tree.view,
            owning,
        })
    }
    pub(super) fn reconcile_capture(
        &self,
        prior: SelectionReceipt,
        expected: u64,
        scope: &CaptureScope,
    ) -> Result<SelectionReceipt> {
        if prior.before.generation != expected
            || prior.operation
                != (Operation::Capture {
                    scope: scope.clone(),
                })
        {
            return Err(Error::RequestKeyReuse(prior.request_key));
        }
        Ok(prior)
    }
    /// Retained versioned observation evidence, not a filesystem snapshot proof.
    /// Unlike receipt recovery, this explicitly checks witness-record custody.
    pub fn capture_observation(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let Some(Receipt::Selection(prior)) = self.receipt(key)? else {
            return Ok(None);
        };
        let scope = match prior.operation {
            Operation::Capture { scope } | Operation::CommitWorktree { scope } => scope,
            _ => return Ok(None),
        };
        let row: Option<(Vec<u8>, Vec<u8>)> = self
            .connection
            .query_row(
                "SELECT witnesses, checksum FROM capture_observations WHERE request_key = ?1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (witnesses, checksum) = row.ok_or_else(|| invalid("missing capture observation"))?;
        if witnesses.is_empty()
            || witnesses.len() > MAX_WITNESS_BYTES
            || checksum != observation_checksum(prior.after.root, &scope, &witnesses)?
        {
            return Err(invalid("capture observation checksum"));
        }
        Ok(Some(witnesses))
    }
}
fn observation_checksum(root: Id, scope: &CaptureScope, witnesses: &[u8]) -> Result<Vec<u8>> {
    let scope = scope.encode();
    let mut h = blake3::Hasher::new();
    h.update(b"AVC-CAPTURE-OBSERVATION\0v1\0");
    h.update(&root.to_bytes()?);
    h.update(&(scope.len() as u32).to_le_bytes());
    h.update(&scope);
    h.update(&(witnesses.len() as u32).to_le_bytes());
    h.update(witnesses);
    Ok(h.finalize().as_bytes().to_vec())
}
pub(super) fn insert_observation(
    connection: &Connection,
    key: &str,
    root: Id,
    scope: &CaptureScope,
    witnesses: &[u8],
) -> Result<()> {
    connection.execute(
        "INSERT INTO capture_observations VALUES (?1, ?2, ?3)",
        params![
            key,
            witnesses,
            observation_checksum(root, scope, witnesses)?
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_checks_old_only_bytes_with_independent_source_budgets() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(dir.path()).unwrap();
        let mut engine = Engine::new();
        let kept = engine.blob(vec![1; 512]).unwrap();
        let old = engine.blob(vec![2; 256]).unwrap();
        let new = engine.blob(vec![3; 384]).unwrap();
        let [head, saved] = [old, new].map(|blob| {
            engine
                .directory(
                    [(b"edit", blob), (b"kept", kept)]
                        .map(|(name, blob)| {
                            (
                                name.to_vec(),
                                Entry::File {
                                    blob,
                                    executable: false,
                                },
                            )
                        })
                        .to_vec(),
                )
                .unwrap()
        });
        let first = repo.commit_source(&engine, head, 0, "first").unwrap();
        repo.commit_source(&engine, saved, first.after.generation, "saved")
            .unwrap();
        let size = |id| engine.admitted_object(id).unwrap().encoded_len();
        let bounds = crate::engine::Limits {
            bytes: size(saved) + size(new) + size(kept),
            ..limits()
        };
        assert!(size(saved) + size(new) + size(kept) + size(head) + size(old) > bounds.bytes);
        let expected = engine.diff(head, saved).unwrap();
        let view = repo.inspect_sources([head, saved], bounds).unwrap();
        assert_eq!(view.diff(head, saved).unwrap(), expected);
        assert!(matches!(
            repo.inspect_sources(
                [head, saved],
                crate::engine::Limits {
                    bytes: bounds.bytes - 1,
                    ..bounds
                }
            ),
            Err(Error::Limit("closure bytes"))
        ));
        // Discarding old bodies is not permission to trust an old-only ID.
        repo.connection
            .execute_batch("DROP TRIGGER objects_no_update")
            .unwrap();
        repo.connection
            .execute(
                "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
                [old.to_bytes().unwrap()],
            )
            .unwrap();
        let Err(error) = repo.inspect_sources([head, saved], bounds) else {
            panic!("old-only damage was not detected");
        };
        assert!(error.to_string().contains("hash mismatch"), "{error}");
    }

    #[test]
    fn scope_mode_and_root_round_trip_without_opening_the_directory() {
        let directory = Path::new("/nonexistent-avc-scope/input");
        let root = CaptureScope::recursive(directory, vec![Vec::new()]).unwrap();
        let encoded = root.encode();
        assert!(encoded.starts_with(b"AVCCAP03\x01"));
        assert_eq!(CaptureScope::decode(&encoded).unwrap(), root);
        assert!(CaptureScope::new(directory, vec![Vec::new()]).is_err());
        let leaf = CaptureScope::new(directory, vec![vec![b"a".to_vec()]]).unwrap();
        let recursive = CaptureScope::recursive(directory, vec![vec![b"a".to_vec()]]).unwrap();
        assert_ne!(leaf, recursive);
        assert_ne!(leaf.encode(), recursive.encode());
        assert_eq!(CaptureScope::decode(&leaf.encode()).unwrap(), leaf);
        assert_eq!(
            CaptureScope::decode(&recursive.encode()).unwrap(),
            recursive
        );
        let removing =
            CaptureScope::recursive_removing_missing(directory, vec![Vec::new()]).unwrap();
        assert_ne!(removing, root);
        assert!(removing.encode().starts_with(b"AVCCAP03\x02"));
        assert_eq!(CaptureScope::decode(&removing.encode()).unwrap(), removing);
        let tracked = CaptureScope::tracked(directory).unwrap();
        assert!(tracked.encode().starts_with(b"AVCCAP03\x03"));
        assert_eq!(CaptureScope::decode(&tracked.encode()).unwrap(), tracked);
        let including = CaptureScope::including_untracked(directory).unwrap();
        assert!(including.encode().starts_with(b"AVCCAP03\x04"));
        assert_eq!(
            CaptureScope::decode(&including.encode()).unwrap(),
            including
        );
        for mode in [CaptureMode::Tracked, CaptureMode::IncludeUntracked] {
            let mut nonroot = recursive.encode();
            nonroot[8] = mode as u8;
            assert!(CaptureScope::decode(&nonroot).is_err());
        }
    }

    #[test]
    fn stored_scope_rejects_unknown_mode_old_version_and_trailing_or_noncanonical_data() {
        let root = CaptureScope::recursive(Path::new("/input"), vec![Vec::new()]).unwrap();
        for mode in [0, 5, 255] {
            let mut bytes = root.encode();
            bytes[8] = mode;
            assert!(CaptureScope::decode(&bytes).is_err());
        }
        for &version in b"12" {
            let mut bytes = root.encode();
            bytes[7] = version;
            assert!(CaptureScope::decode(&bytes).is_err());
        }
        let mut bytes = root.encode();
        bytes.push(0);
        assert!(CaptureScope::decode(&bytes).is_err());
        let mut bytes = CaptureScope::new(
            Path::new("/input"),
            vec![vec![b"a".to_vec()], vec![b"b".to_vec()]],
        )
        .unwrap()
        .encode();
        let n = bytes.len();
        bytes.swap(n - 1, n - 6);
        assert!(CaptureScope::decode(&bytes).is_err());
    }
}
