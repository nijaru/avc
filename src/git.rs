//! SHA-1 Git translation. Transport stages a pinned remote tip in a private
//! bare store; translation never writes into a Git worktree, index or ref.
//!
//! Limits apply independently to Git payloads and native canonical payloads:
//! 16 MiB/object, 256 MiB/buffered closure, 100,000 unique objects and expanded
//! entries, 256 path components and 4096 path bytes. Long native projection
//! stages payloads on disk rather than buffering history. Export policy 1 refuses empty
//! directory entries (not an empty root), conflicts, negative dates and
//! NUL-containing commit messages.
//! Git's own object validator also refuses `.git`/HFS/NTFS aliases and other
//! Git-invalid tree names/modes before import or candidate writes.
//! Git administration files are locally trusted;
//! inherited environment, configuration-driven execution, and source bytes are not.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::str::FromStr;

use crate::engine::{Engine, Limits, SnapshotAssembly};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::repository::source_limits;
use crate::repository::{
    Error, MAX_BLOB_BYTES, MAX_CLOSURE_BYTES, MAX_OBJECT_BYTES, MAX_OBJECTS, MAX_SOURCE_BYTES,
    Result, object_byte_limit,
};
use crate::{Entry, Id, Node, Object, Revision};
use sha1collisiondetection::Sha1CD;
use std::borrow::Borrow;

const MAX_ENTRIES: usize = 100_000;
const MAX_AUTHOR: usize = 4096;
const MAX_MESSAGE: usize = 1024 * 1024;

// Import and offline receipt verification must admit the same corridor.
// Keep the commit-byte ceiling of the old 64-commit window.
pub(crate) const MAX_LINEAR_SUCCESSORS: usize = 256;
pub(crate) const MAX_LINEAR_COMMIT_BYTES: u64 = 64 * MAX_OBJECT_BYTES as u64;

mod foreign;
pub use foreign::edit::{ForeignCandidate, ForeignChange, ForeignCommitMetadata, GitBinding};
pub use foreign::publish::push_foreign;
pub use foreign::{ForeignView, GitTreeListing, GitUnavailable};
mod push;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use push::GitHistorySource;
pub(crate) use push::{BarePush, BareTag};
mod remote;
pub use remote::{GitHttpsOptions, GitUpstream};
pub(crate) use remote::{GitSnapshot, StagedGit, StagedHttpsPush};
mod plan;
use plan::PlannedObjects;
mod syntax;
use syntax::SyntaxBatch;

#[cfg(test)]
mod tests;

/// Persisted OIDs always include algorithm tag 1, never an untyped digest.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct GitOid([u8; 20]);

impl GitOid {
    pub fn to_bytes(self) -> [u8; 21] {
        let mut bytes = [1; 21];
        bytes[1..].copy_from_slice(&self.0);
        bytes
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 21 || bytes[0] != 1 {
            return Err(invalid("Git OID requires SHA-1 algorithm tag and 20 bytes"));
        }
        let mut digest = [0; 20];
        digest.copy_from_slice(&bytes[1..]);
        Ok(Self(digest))
    }

    fn hex(self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

impl fmt::Display for GitOid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sha1:{}", self.hex())
    }
}

impl FromStr for GitOid {
    type Err = Error;
    fn from_str(text: &str) -> Result<Self> {
        let text = text.strip_prefix("sha1:").unwrap_or(text);
        if text.len() != 40 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid("expected a SHA-1 Git OID"));
        }
        let mut digest = [0; 20];
        for (out, pair) in digest.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
            let digit = |b: u8| {
                if b <= b'9' {
                    b - b'0'
                } else {
                    b.to_ascii_lowercase() - b'a' + 10
                }
            };
            *out = digit(pair[0]) * 16 + digit(pair[1]);
        }
        Ok(Self(digest))
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct GitCommit {
    pub oid: GitOid,
    pub tree: GitOid,
    pub parents: Vec<GitOid>,
    pub raw: Vec<u8>,
    pub author: String,
    pub message: String,
    pub time_ns: i64,
    pub timezone_minutes: i16,
}

impl GitCommit {
    /// Decode retained bytes without Git, checking the exact Git object hash
    /// before applying the same bounded grammar used by local import.
    pub fn decode(oid: GitOid, raw: Vec<u8>) -> Result<Self> {
        if hash_object(Kind::Commit, &raw)? != oid {
            return Err(invalid("Git commit hash mismatch"));
        }
        parse_commit(oid, raw)
    }
}

pub struct GitStore {
    git_dir: PathBuf,
    sync_writes: bool,
}

impl GitStore {
    /// Explicit administration directory only; never discovers a parent repo.
    pub fn open(git_dir: &Path) -> Result<Self> {
        Self::open_checked(git_dir, false)
    }

    fn open_bare(git_dir: &Path) -> Result<Self> {
        Self::open_checked(git_dir, true)
    }

    fn open_checked(git_dir: &Path, bare: bool) -> Result<Self> {
        let git_dir = git_dir.canonicalize()?;
        if !git_dir.is_dir() {
            return Err(invalid("Git administration path is not a directory"));
        }
        let store = Self {
            git_dir,
            sync_writes: false,
        };
        let mut args = vec!["rev-parse", "--show-object-format=storage"];
        if bare {
            args.push("--is-bare-repository");
        }
        // Check both properties during one invocation for a local endpoint.
        let output = store.small(&args, &[], 64)?;
        match (bare, output.as_slice()) {
            (false, b"sha1\n") | (true, b"sha1\ntrue\n") => Ok(store),
            (true, b"sha1\nfalse\n") => {
                Err(invalid("local Git transport requires a bare repository"))
            }
            _ => Err(invalid("only SHA-1 Git repositories are supported")),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new("git");
        // Raw cat-file never applies filters/textconv. Empty allow-list also
        // overrides per-protocol config, including custom remote helpers.
        command.env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_GRAFT_FILE", "/dev/null")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_PROTOCOL_FROM_USER", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("LC_ALL", "C")
            .arg("--no-pager")
            .arg("--no-replace-objects")
            .arg("--no-lazy-fetch")
            .arg("--git-dir")
            .arg(&self.git_dir);
        for setting in [
            "core.hooksPath=/dev/null",
            "core.fsmonitor=false",
            "core.useReplaceRefs=false",
            "core.commitGraph=false",
            // Our explicit /dev/null graft override must not itself emit
            // deprecation advice into the diagnostic-sensitive protocol.
            "advice.graftFileDeprecated=false",
            "protocol.allow=never",
            "gc.auto=0",
            "maintenance.auto=false",
        ] {
            command.args(["-c", setting]);
        }
        if self.sync_writes {
            command.args(["-c", "core.fsync=all", "-c", "core.fsyncMethod=fsync"]);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run<T>(
        &self,
        args: &[impl AsRef<OsStr>],
        input: &[u8],
        read: impl FnOnce(&mut BufReader<std::process::ChildStdout>) -> Result<T>,
    ) -> Result<T> {
        let (value, status) = self.run_status(args, input, read)?;
        if !status.success() {
            return Err(invalid("Git plumbing subprocess failed"));
        }
        Ok(value)
    }

    fn run_status<T>(
        &self,
        args: &[impl AsRef<OsStr>],
        input: &[u8],
        read: impl FnOnce(&mut BufReader<std::process::ChildStdout>) -> Result<T>,
    ) -> Result<(T, ExitStatus)> {
        self.run_io(args, |mut stdin, mut stdout| {
            // Only hash-object receives a large input in this mode. It emits
            // one OID after stdin; single-object cat-file receives one OID.
            stdin.write_all(input)?;
            drop(stdin);
            read(&mut stdout)
        })
    }

    fn run_io<T>(
        &self,
        args: &[impl AsRef<OsStr>],
        exchange: impl FnOnce(ChildStdin, BufReader<ChildStdout>) -> Result<T>,
    ) -> Result<(T, ExitStatus)> {
        let mut command = self.command();
        command.args(args);
        Self::checked_io(command, |child, stdout| {
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| invalid("Git stdin unavailable"))?;
            exchange(stdin, stdout)
        })
    }

    fn checked_io<T>(
        mut command: Command,
        exchange: impl FnOnce(&mut Child, BufReader<ChildStdout>) -> Result<T>,
    ) -> Result<(T, ExitStatus)> {
        std::thread::scope(|scope| {
            let mut child = Reap(command.spawn()?);
            let mut stderr = child
                .0
                .stderr
                .take()
                .ok_or_else(|| invalid("Git stderr unavailable"))?;
            // cat-file can print an exact missing response and exit zero after
            // failing to inflate a corrupt object. Any diagnostic must refuse.
            // Drain concurrently with stdin/stdout using constant memory, so
            // large diagnostics cannot fill a pipe or grow an allocation.
            let diagnostics = std::thread::Builder::new()
                .name("git-stderr".into())
                .spawn_scoped(scope, move || -> std::io::Result<bool> {
                    let mut buffer = [0; 8192];
                    let mut seen = false;
                    loop {
                        match stderr.read(&mut buffer) {
                            Ok(0) => return Ok(seen),
                            Ok(_) => seen = true,
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                            Err(error) => return Err(error),
                        }
                    }
                })?;
            let result = (|| {
                let stdout = child
                    .0
                    .stdout
                    .take()
                    .ok_or_else(|| invalid("Git stdout unavailable"))?;
                let value = exchange(&mut child.0, BufReader::new(stdout))?;
                Ok((value, child.0.wait()?))
            })();
            // On EVERY error, kill/reap before joining the stderr reader. In
            // particular, do not let scope's implicit join precede Reap::drop.
            drop(child);
            let diagnostic_seen = diagnostics
                .join()
                .map_err(|_| invalid("Git stderr reader panicked"))??;
            if diagnostic_seen {
                return Err(invalid("Git plumbing subprocess emitted diagnostics"));
            }
            result
        })
    }

    fn small(&self, args: &[impl AsRef<OsStr>], input: &[u8], cap: usize) -> Result<Vec<u8>> {
        self.run(args, input, |reader| {
            let mut output = Vec::new();
            reader.take((cap + 1) as u64).read_to_end(&mut output)?;
            if output.len() > cap {
                return Err(Error::Limit("Git command output"));
            }
            Ok(output)
        })
    }

    fn hash(&self, kind: Kind, data: &[u8], write: bool) -> Result<GitOid> {
        if data.len() > kind.byte_limit() {
            return Err(Error::Limit("Git object payload"));
        }
        let mut args = vec!["hash-object", "-t", kind.name(), "--stdin", "--no-filters"];
        // Keep Git's object-grammar checks in both read-only preflight and
        // writes. This does not require or fetch historical commit parents.
        if write {
            args.push("-w");
        }
        let output = self.small(&args, data, 64)?;
        let text = std::str::from_utf8(&output).map_err(|_| invalid("non-ASCII Git hash"))?;
        if text.len() != 41 || !text.ends_with('\n') {
            return Err(invalid("invalid Git hash output"));
        }
        text[..40].parse()
    }

    fn optional_object(
        &self,
        oid: GitOid,
        expected: Kind,
        remaining: usize,
    ) -> Result<Option<Vec<u8>>> {
        let raw = self.run(
            &["cat-file", "--batch", "--no-use-mailmap"],
            format!("{}\n", oid.hex()).as_bytes(),
            |reader| {
                let data = read_object_frame(reader, oid, expected, remaining)?;
                require_batch_eof(reader)?;
                Ok(data)
            },
        )?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        // cat-file returns bytes from an OID slot, not a verified content hash.
        // Normal hash-object also applies Git's object-grammar checks (including
        // filesystem aliases of .git), without fetching or traversing children.
        if hash_object(expected, &raw)? != oid || self.hash(expected, &raw, false)? != oid {
            return Err(invalid("Git object hash mismatch"));
        }
        Ok(Some(raw))
    }

    fn missing_planned_slots(
        &self,
        plan: &PlannedObjects,
        mut objects: impl Iterator<Item = GitOid>,
    ) -> Result<Vec<GitOid>> {
        const WINDOW: usize = 32;
        let (missing, status) = self.run_io(
            &[
                "cat-file",
                "--batch-command",
                "--buffer",
                "--no-use-mailmap",
            ],
            |mut stdin, mut stdout| {
                let mut missing = Vec::new();
                let mut window = Vec::with_capacity(WINDOW);
                let mut requests = Vec::with_capacity(WINDOW * 50 + 6);
                loop {
                    window.extend(objects.by_ref().take(WINDOW));
                    if window.is_empty() {
                        break;
                    }
                    // Git defers all replies until flush. Queue only this
                    // bounded window, then drain in order, one payload at a
                    // time. Neither pipe must fit the object's contents.
                    for oid in &window {
                        writeln!(requests, "contents {}", oid.hex())?;
                    }
                    requests.extend_from_slice(b"flush\n");
                    stdin.write_all(&requests)?;
                    requests.clear();
                    for oid in window.drain(..) {
                        // Recheck staged bytes even for missing slots before
                        // any writes. The window holds IDs, not payloads.
                        let (kind, raw) = plan.payload(oid)?;
                        match read_object_frame(&mut stdout, oid, kind, kind.byte_limit())? {
                            // Exact equality carries over SHA1CD and grammar.
                            Some(actual) if actual == raw.as_ref() => {}
                            Some(_) => {
                                return Err(invalid("stored Git candidate differs from plan"));
                            }
                            None => missing.push(oid),
                        }
                    }
                }
                drop(stdin);
                require_batch_eof(&mut stdout)?;
                Ok(missing)
            },
        )?;
        if !status.success() {
            return Err(invalid("Git plumbing subprocess failed"));
        }
        Ok(missing)
    }

    fn object(&self, oid: GitOid, expected: Kind, remaining: usize) -> Result<Vec<u8>> {
        self.optional_object(oid, expected, remaining)?
            .ok_or_else(|| invalid("missing Git object"))
    }

    pub fn read_commit(&self, oid: GitOid) -> Result<GitCommit> {
        GitCommit::decode(oid, self.object(oid, Kind::Commit, MAX_OBJECT_BYTES)?)
    }

    /// Only an exact missing-object response, EOF, successful exit and quiet
    /// stderr produce None. Corrupt loose objects can otherwise look missing.
    pub fn read_commit_optional(&self, oid: GitOid) -> Result<Option<GitCommit>> {
        self.optional_object(oid, Kind::Commit, MAX_OBJECT_BYTES)?
            .map(|raw| GitCommit::decode(oid, raw))
            .transpose()
    }

    // cat-file synthesizes the empty tree, even over a corrupt physical slot.
    // fsck with this sole reachability root checks actual storage, not that
    // virtual object. Foreign commit parents remain unreachable and unfetched.
    // Accept only success with no output, or Git's exact missing-root report
    // with its connectivity-error status (2); all other failures reject.
    // This is a whole-target ODB scan: only its captured output is bounded,
    // NOT its work or the target bytes examined. It conservatively rejects
    // unrelated corrupt target objects. Run once in preflight, and again after
    // installing a physically missing empty tree, never per source root.
    fn stored_empty_tree(&self, oid: GitOid) -> Result<bool> {
        let hex = oid.hex();
        let (output, status) = self.run_status(
            &[
                "fsck",
                "--full",
                "--strict",
                "--no-reflogs",
                "--no-dangling",
                "--no-progress",
                &hex,
            ],
            &[],
            |reader| {
                let mut output = Vec::new();
                reader.take(129).read_to_end(&mut output)?;
                if output.len() > 128 {
                    return Err(Error::Limit("Git empty-tree storage check output"));
                }
                Ok(output)
            },
        )?;
        if status.success() && output.is_empty() {
            Ok(true)
        } else if status.code() == Some(2) && output == format!("missing tree {hex}\n").as_bytes() {
            Ok(false)
        } else {
            Err(invalid("Git empty-tree physical storage check failed"))
        }
    }

    pub fn import_source(&self, tree: GitOid, engine: &mut Engine) -> Result<Id> {
        let (root, native) = self.read_source(tree)?;
        engine.import(import_records(native)?, root, limits())?;
        Ok(root)
    }

    /// Decode a Git snapshot into an isolated native engine. The complete
    /// plumbing exchange and structured Git syntax checks precede return.
    pub(crate) fn read_source(&self, tree: GitOid) -> Result<(Id, Engine)> {
        self.import_batch(MAX_CLOSURE_BYTES, |import| {
            let mut source = Engine::new();
            let (root, _) = import.tree(tree, 0, &mut source)?;
            Ok((root, source))
        })
    }

    /// Read one exact Git tree into a native assembly while staging blob
    /// bytes privately. The caller must finish its rooted proof before
    /// admitting any records from the assembly or the staging sink.
    pub(crate) fn stage_source(
        &self,
        tree: GitOid,
        stage: impl FnMut(Id, &Object) -> Result<()>,
    ) -> Result<(Id, SnapshotAssembly)> {
        self.import_batch(MAX_SOURCE_BYTES, |import| {
            let mut source = SpooledSource {
                native: SnapshotAssembly::default(),
                stage,
            };
            let (root, _) = import.tree(tree, 0, &mut source)?;
            Ok((root, source.native))
        })
    }

    // The tip source is already retained and verified by the caller. Stage
    // oldest first, in private scratch only: nothing is admitted until this
    // complete cat-file session and all stock Git syntax batches succeed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn import_linear(
        &self,
        base: GitOid,
        tip: &GitCommit,
        tip_root: Id,
        staging: &mut impl LinearSink,
    ) -> Result<()> {
        // Preserve the old total work bound for independently reconstructed
        // intermediate sources. The tip source is already retained.
        const SOURCE_BYTES: u64 = 63 * MAX_CLOSURE_BYTES as u64;
        if base == tip.oid {
            return Err(invalid("branch already matches the observed Git tip"));
        }
        self.import_batch(MAX_SOURCE_BYTES, |import| {
            import.history = Some(ImportHistory::default());
            let mut cursor = tip.oid;
            let mut commits = Vec::new();
            let mut raw_commits = tempfile::tempfile()?;
            let mut offset = 0;
            while cursor != base {
                if commits.len() == MAX_LINEAR_SUCCESSORS {
                    return Err(Error::Limit("linear Git update commits"));
                }
                import.git_budget = Budget::default();
                let commit = parse_commit(cursor, import.read(cursor, Kind::Commit)?)?;
                let [parent] = commit.parents.as_slice() else {
                    return Err(invalid(
                        "Git update requires an exact linear advance from the branch head",
                    ));
                };
                if cursor == tip.oid && commit != *tip {
                    return Err(invalid("Git observation does not match original commit"));
                }
                let end = offset + commit.raw.len() as u64;
                if end > MAX_LINEAR_COMMIT_BYTES {
                    return Err(Error::Limit("linear Git update commit bytes"));
                }
                let digest = blake3::hash(&commit.raw);
                raw_commits.write_all(&commit.raw)?;
                commits.push((cursor, offset, commit.raw.len(), digest));
                offset = end;
                cursor = *parent;
            }
            let mut trees = BTreeMap::new();
            let mut known_blobs = BTreeMap::new();
            let mut git_bytes = SOURCE_BYTES;
            let mut native_bytes = SOURCE_BYTES;
            let mut parent = base;
            for (oid, offset, length, digest) in commits.into_iter().rev() {
                raw_commits.seek(SeekFrom::Start(offset))?;
                let mut raw = vec![0; length];
                raw_commits.read_exact(&mut raw)?;
                if blake3::hash(&raw) != digest {
                    return Err(invalid("staged Git commit changed after reading"));
                }
                let commit = parse_commit(oid, raw)?;
                if commit.parents != [parent] {
                    return Err(invalid("unexpected Git continuation parent"));
                }
                parent = oid;
                let root = if oid == tip.oid {
                    tip_root
                } else if let Some(&root) = trees.get(&commit.tree) {
                    root
                } else {
                    let mut source = LinearSource {
                        native: SnapshotAssembly::default(),
                        known_blobs: &mut known_blobs,
                        staging,
                    };
                    let (root, _) = import.tree(commit.tree, 0, &mut source)?;
                    let (used, metadata) =
                        source
                            .native
                            .finish(root, source_limits(), MAX_BLOB_BYTES)?;
                    // Reused blobs pay for each reconstructed source; an
                    // already verified whole tree does not reconstruct one.
                    git_bytes = git_bytes
                        .checked_sub(import.git_budget.bytes as u64)
                        .ok_or(Error::Limit("linear Git update Git source bytes"))?;
                    native_bytes = native_bytes
                        .checked_sub(used)
                        .ok_or(Error::Limit("linear Git update native source bytes"))?;
                    for (id, object) in metadata {
                        source.staging.stage_object(id, &object)?;
                    }
                    trees.insert(commit.tree, root);
                    import.reset_snapshot();
                    root
                };
                staging.stage_commit(commit, root)?;
            }
            Ok(())
        })
    }

    fn import_batch<T>(
        &self,
        byte_limit: usize,
        read: impl FnOnce(&mut Import<'_>) -> Result<T>,
    ) -> Result<T> {
        let ((output, syntax), status) = self.run_io(
            &["cat-file", "--batch", "--no-use-mailmap"],
            |stdin, stdout| {
                let mut import = Import {
                    store: self,
                    syntax: SyntaxBatch::default(),
                    stdin,
                    stdout,
                    entries: 0,
                    git_budget: Budget::default(),
                    byte_limit,
                    history: None,
                    trees: BTreeMap::new(),
                    blobs: BTreeMap::new(),
                    active: BTreeSet::new(),
                };
                let output = read(&mut import)?;
                drop(import.stdin);
                require_batch_eof(&mut import.stdout)?;
                Ok((output, import.syntax))
            },
        )?;
        if !status.success() {
            return Err(invalid("Git plumbing subprocess failed"));
        }
        syntax.finish(self)?;
        Ok(output)
    }
}

// Git budgets bound the reader; canonical radix expansion has its own budget.
// Charge the exact union before admitting these objects to another engine.
fn import_records(native: Engine) -> Result<Vec<(Id, Vec<u8>)>> {
    let mut budget = Budget::default();
    let mut records = Vec::new();
    for (id, object) in native.objects() {
        let raw = object.encode()?;
        budget.add(raw.len(), object_byte_limit(id.kind))?;
        records.push((id, raw));
    }
    Ok(records)
}

/// Drop handles every short read, parse failure, broken pipe and wait error.
/// This guard must drop before joining the concurrent stderr drain.
struct Reap(Child);
impl Drop for Reap {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitObjectKind {
    Blob,
    Tree,
    Commit,
}
use GitObjectKind as Kind;

impl GitObjectKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Commit => "commit",
        }
    }

    const fn byte_limit(self) -> usize {
        match self {
            Self::Blob => MAX_BLOB_BYTES,
            Self::Tree | Self::Commit => MAX_OBJECT_BYTES,
        }
    }
}

// Never use the Digest trait's infallible finalizer: it can return a
// substituted safe hash on collision. A detected attack must reject the object.
fn hash_object(kind: Kind, raw: &[u8]) -> Result<GitOid> {
    if raw.len() > kind.byte_limit() {
        return Err(Error::Limit("Git object payload"));
    }
    let mut hash = Sha1CD::default();
    hash.update(format!("{} {}\0", kind.name(), raw.len()));
    hash.update(raw);
    let digest = hash
        .finalize_cd()
        .map_err(|_| invalid("Git SHA-1 collision detected"))?;
    let mut oid = [0; 20];
    oid.copy_from_slice(&digest);
    Ok(GitOid(oid))
}

#[derive(Clone, Copy, Default)]
enum SourceBudget {
    #[default]
    Buffered,
    Streamed,
    History,
}
impl SourceBudget {
    fn bytes(self) -> usize {
        match self {
            Self::Buffered => MAX_CLOSURE_BYTES,
            Self::Streamed => MAX_SOURCE_BYTES,
            Self::History => usize::MAX,
        }
    }
}

#[derive(Default)]
struct Budget {
    bytes: usize,
    objects: usize,
}
impl Budget {
    fn add(&mut self, length: usize, object_limit: usize) -> Result<()> {
        self.add_with_limit(length, object_limit, MAX_CLOSURE_BYTES)
    }

    fn add_with_limit(
        &mut self,
        length: usize,
        object_limit: usize,
        max_bytes: usize,
    ) -> Result<()> {
        if length > object_limit {
            return Err(Error::Limit("object payload"));
        }
        if self.objects >= MAX_OBJECTS || length > max_bytes - self.bytes {
            return Err(Error::Limit("Git/native closure"));
        }
        self.objects += 1;
        self.bytes += length;
        Ok(())
    }
}

// Metrics count the expanded logical tree, not just unique DAG nodes. This
// prevents tiny shared subtrees from bypassing traversal and path budgets.
#[derive(Clone, Copy, Default)]
struct Bounds {
    entries: usize,
    depth: usize,
    path: usize,
}
impl Bounds {
    fn entry(&mut self, name: &[u8], child: Self) -> Result<()> {
        self.entries = self
            .entries
            .checked_add(1 + child.entries)
            .ok_or(Error::Limit("expanded Git entries"))?;
        self.depth = self.depth.max(1 + child.depth);
        self.path = self
            .path
            .max(name.len() + usize::from(child.depth != 0) + child.path);
        if self.entries > MAX_ENTRIES || self.depth > 256 || self.path > 4096 {
            return Err(Error::Limit("expanded Git entries/depth/path"));
        }
        Ok(())
    }
}

/// A sink owns temporary native records, comparing repeated or retained IDs
/// against exact bytes. Nothing can publish before the entire import succeeds.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) trait LinearSink {
    fn stage_commit(&mut self, commit: GitCommit, root: Id) -> Result<()>;
    fn stage_object(&mut self, id: Id, object: &Object) -> Result<()>;
    fn blob(&mut self, id: Id) -> Result<Vec<u8>>;
}

trait TreeSource {
    fn blob(&mut self, import: &mut Import<'_>, oid: GitOid) -> Result<Id>;
    fn directory(&mut self, entries: Vec<(Vec<u8>, Entry)>) -> Result<Id>;
}

impl TreeSource for Engine {
    fn blob(&mut self, import: &mut Import<'_>, oid: GitOid) -> Result<Id> {
        Ok(Engine::blob(self, import.read(oid, Kind::Blob)?)?)
    }

    fn directory(&mut self, entries: Vec<(Vec<u8>, Entry)>) -> Result<Id> {
        Ok(Engine::directory(self, entries)?)
    }
}

struct SpooledSource<F> {
    native: SnapshotAssembly,
    stage: F,
}

impl<F: FnMut(Id, &Object) -> Result<()>> TreeSource for SpooledSource<F> {
    fn blob(&mut self, import: &mut Import<'_>, oid: GitOid) -> Result<Id> {
        let (id, _) = stage_imported_blob(
            &mut self.native,
            import.read(oid, Kind::Blob)?,
            &mut self.stage,
        )?;
        Ok(id)
    }

    fn directory(&mut self, entries: Vec<(Vec<u8>, Entry)>) -> Result<Id> {
        Ok(self.native.directory(entries)?)
    }
}

fn stage_imported_blob(
    source: &mut SnapshotAssembly,
    bytes: Vec<u8>,
    stage: impl FnOnce(Id, &Object) -> Result<()>,
) -> Result<(Id, usize)> {
    let id = Id::hash(crate::BLOB_KIND, &bytes)?;
    source.blob(id, &bytes)?;
    let length = bytes.len();
    stage(id, &Object::Blob(bytes))?;
    Ok((id, length))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct LinearSource<'a, S> {
    native: SnapshotAssembly,
    known_blobs: &'a mut BTreeMap<GitOid, (Id, usize)>,
    staging: &'a mut S,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl<S: LinearSink> TreeSource for LinearSource<'_, S> {
    fn blob(&mut self, import: &mut Import<'_>, oid: GitOid) -> Result<Id> {
        if let Some(&(id, length)) = self.known_blobs.get(&oid) {
            // The Git object was SHA1CD-checked on its first read. Count the
            // full bytes in this snapshot and authenticate the native copy.
            import
                .git_budget
                .add_with_limit(length, Kind::Blob.byte_limit(), import.byte_limit)?;
            let bytes = self.staging.blob(id)?;
            if bytes.len() != length {
                return Err(invalid("Git blob differs from its staged native copy"));
            }
            self.native.blob(id, &bytes)?;
            return Ok(id);
        }
        let (id, length) = stage_imported_blob(
            &mut self.native,
            import.read(oid, Kind::Blob)?,
            |id, object| self.staging.stage_object(id, object),
        )?;
        self.known_blobs.insert(oid, (id, length));
        Ok(id)
    }

    fn directory(&mut self, entries: Vec<(Vec<u8>, Entry)>) -> Result<Id> {
        Ok(self.native.directory(entries)?)
    }
}

#[derive(Default)]
struct ImportHistory {
    objects: BTreeMap<GitOid, (Kind, blake3::Hash)>,
    bindings: usize,
}

struct Import<'a> {
    store: &'a GitStore,
    syntax: SyntaxBatch,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    entries: usize,
    git_budget: Budget,
    byte_limit: usize,
    history: Option<ImportHistory>,
    trees: BTreeMap<GitOid, (Id, Bounds)>,
    blobs: BTreeMap<GitOid, Id>,
    active: BTreeSet<GitOid>,
}
impl Import<'_> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn reset_snapshot(&mut self) {
        self.entries = 0;
        self.git_budget = Budget::default();
        self.trees.clear();
        self.blobs.clear();
        debug_assert!(self.active.is_empty());
    }

    fn read(&mut self, oid: GitOid, kind: Kind) -> Result<Vec<u8>> {
        if self.git_budget.objects >= MAX_OBJECTS {
            return Err(Error::Limit("Git closure objects"));
        }
        // Keep one request in flight so both pipes stay bounded even when
        // reading a large object or traversing a wide directory.
        writeln!(self.stdin, "{}", oid.hex())?;
        let raw = read_object_frame(
            &mut self.stdout,
            oid,
            kind,
            self.byte_limit - self.git_budget.bytes,
        )?
        .ok_or_else(|| invalid("missing Git object"))?;
        self.git_budget
            .add_with_limit(raw.len(), kind.byte_limit(), self.byte_limit)?;
        if hash_object(kind, &raw)? != oid {
            return Err(invalid("Git object hash mismatch"));
        }
        // Rebuilt snapshots may reuse the same Git objects. Their bytes are
        // checked on every read; historical grammar work and object counts
        // are charged once per exact OID.
        if let Some(history) = &mut self.history {
            let claim = (kind, blake3::hash(&raw));
            if let Some(prior) = history.objects.get(&oid) {
                if *prior != claim {
                    return Err(invalid("Git object changed during linear import"));
                }
                return Ok(raw);
            }
            if history.objects.len() == MAX_OBJECTS {
                return Err(Error::Limit("Git closure objects"));
            }
            history.objects.insert(oid, claim);
        }
        self.syntax.add(self.store, kind, oid, &raw)?;
        Ok(raw)
    }

    fn blob(&mut self, oid: GitOid, source: &mut impl TreeSource) -> Result<Id> {
        if let Some(id) = self.blobs.get(&oid) {
            return Ok(*id);
        }
        let id = source.blob(self, oid)?;
        self.blobs.insert(oid, id);
        Ok(id)
    }

    fn tree(
        &mut self,
        oid: GitOid,
        depth: usize,
        source: &mut impl TreeSource,
    ) -> Result<(Id, Bounds)> {
        if depth > 256 {
            return Err(Error::Limit("Git tree nesting"));
        }
        if let Some(result) = self.trees.get(&oid) {
            return Ok(*result);
        }
        if !self.active.insert(oid) {
            return Err(invalid("cyclic Git tree"));
        }
        let first = self
            .history
            .as_ref()
            .is_some_and(|h| !h.objects.contains_key(&oid));
        let raw = self.read(oid, Kind::Tree)?;
        let entries = parse_tree(&raw)?;
        if let Some(history) = self.history.as_mut().filter(|_| first) {
            history.bindings += entries.len();
            if history.bindings > MAX_ENTRIES {
                return Err(Error::Limit("Git closure bindings"));
            }
        }
        self.entries += entries.len();
        if self.entries > MAX_ENTRIES {
            return Err(Error::Limit("Git closure bindings"));
        }
        let mut bindings = Vec::with_capacity(entries.len());
        let mut bounds = Bounds::default();
        for GitTreeEntry {
            name,
            mode,
            oid: child,
        } in entries
        {
            let (entry, child_bounds) = match mode {
                Mode::Directory => {
                    let (id, bounds) = self.tree(child, depth + 1, source)?;
                    (Entry::Directory(id), bounds)
                }
                Mode::File | Mode::Executable => (
                    Entry::File {
                        blob: self.blob(child, source)?,
                        executable: mode == Mode::Executable,
                    },
                    Bounds::default(),
                ),
                Mode::Symlink => (Entry::Symlink(self.blob(child, source)?), Bounds::default()),
                Mode::Gitlink => return Err(invalid("unsupported Git mode (including gitlinks)")),
            };
            bounds.entry(&name, child_bounds)?;
            bindings.push((name, entry));
        }
        let id = source.directory(bindings)?;
        self.active.remove(&oid);
        self.trees.insert(oid, (id, bounds));
        Ok((id, bounds))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitTreeMode {
    Directory,
    File,
    Executable,
    Symlink,
    Gitlink,
}
use GitTreeMode as Mode;

impl GitTreeMode {
    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        match bytes {
            b"40000" => Ok(Self::Directory),
            b"100644" => Ok(Self::File),
            b"100755" => Ok(Self::Executable),
            b"120000" => Ok(Self::Symlink),
            b"160000" => Ok(Self::Gitlink),
            _ => Err(invalid("unsupported Git tree mode")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Directory => "40000",
            Self::File => "100644",
            Self::Executable => "100755",
            Self::Symlink => "120000",
            Self::Gitlink => "160000",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitTreeEntry {
    pub name: Vec<u8>,
    pub mode: GitTreeMode,
    pub oid: GitOid,
}
fn sort_key(name: &[u8], mode: Mode) -> Vec<u8> {
    let mut key = name.to_vec();
    if mode == Mode::Directory {
        key.push(b'/');
    }
    key
}
fn parse_tree(mut raw: &[u8]) -> Result<Vec<GitTreeEntry>> {
    let mut entries = Vec::new();
    let mut names = BTreeSet::new();
    let mut previous = None;
    while !raw.is_empty() {
        if entries.len() >= MAX_ENTRIES {
            return Err(Error::Limit("Git tree entries"));
        }
        let space = raw
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(|| invalid("Git tree mode framing"))?;
        let mode = Mode::from_bytes(&raw[..space])?;
        raw = &raw[space + 1..];
        let nul = raw
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| invalid("Git tree name framing"))?;
        let name = &raw[..nul];
        crate::validate_name(name)?;
        if !names.insert(name.to_vec()) {
            return Err(invalid("duplicate Git basename"));
        }
        let key = sort_key(name, mode);
        if previous.as_ref().is_some_and(|previous| previous >= &key) {
            return Err(invalid("unsorted Git tree"));
        }
        previous = Some(key);
        let digest = raw
            .get(nul + 1..nul + 21)
            .ok_or_else(|| invalid("truncated Git tree OID"))?;
        let mut oid = [0; 20];
        oid.copy_from_slice(digest);
        entries.push(GitTreeEntry {
            name: name.to_vec(),
            mode,
            oid: GitOid(oid),
        });
        raw = &raw[nul + 21..];
    }
    Ok(entries)
}

/// Encode a Git-ordered directory. Producers establish order and uniqueness;
/// planned writes check the emitted bytes with stock Git before installation.
fn encode_tree(entries: &[GitTreeEntry]) -> Result<Vec<u8>> {
    if entries.len() > MAX_ENTRIES {
        return Err(Error::Limit("Git tree entries"));
    }
    let mut raw = Vec::new();
    for entry in entries {
        raw.extend_from_slice(entry.mode.as_str().as_bytes());
        raw.push(b' ');
        raw.extend_from_slice(&entry.name);
        raw.push(0);
        raw.extend_from_slice(&entry.oid.0);
        if raw.len() > MAX_OBJECT_BYTES {
            return Err(Error::Limit("Git tree payload"));
        }
    }
    Ok(raw)
}

#[derive(Clone, Copy)]
struct TreeInfo {
    oid: GitOid,
    bounds: Bounds,
    native_candidate: bool,
}

/// Shared source traversal. Engine is already a verified, immutable canonical
/// authority; account each native radix node once instead of re-verifying every
/// overlapping root. Caches hold OIDs/metrics, never source payloads.
#[derive(Default)]
struct SourceTrees {
    roots: BTreeMap<Id, TreeInfo>,
    blobs: BTreeMap<Id, GitOid>,
    native_seen: BTreeSet<Id>,
    native_budget: Budget,
    bindings: usize,
    scope: SourceBudget,
}
impl SourceTrees {
    fn byte_limit(&self) -> usize {
        self.scope.bytes()
    }

    fn account<O: Borrow<Object>>(
        &mut self,
        load: &mut impl FnMut(Id) -> Result<O>,
        root: Id,
    ) -> Result<()> {
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            if self.native_seen.contains(&id) {
                continue;
            }
            let loaded = load(id)?;
            let object = loaded.borrow();
            let length = match object {
                Object::Blob(raw) => raw.len(),
                _ => object.encode()?.len(),
            };
            self.native_budget.add_with_limit(
                length,
                object_byte_limit(id.kind),
                self.byte_limit(),
            )?;
            self.native_seen.insert(id);
            if let Object::Map(Node::Branch { children, .. }) = object {
                pending.extend(children.values().copied());
            }
        }
        Ok(())
    }

    fn directory<O: Borrow<Object>>(
        &mut self,
        load: &mut impl FnMut(Id) -> Result<O>,
        root: Id,
        depth: usize,
        add: &mut impl FnMut(Id, Kind, &[u8]) -> Result<GitOid>,
    ) -> Result<TreeInfo> {
        if depth > 256 {
            return Err(Error::Limit("Git export nesting"));
        }
        if let Some(result) = self.roots.get(&root) {
            return Ok(*result);
        }
        self.account(load, root)?;
        let mut entries = Vec::new();
        crate::engine::visit_bindings(root, &[], &mut *load, |key, entry| -> Result<()> {
            if self.bindings >= MAX_ENTRIES {
                return Err(Error::Limit("native source bindings"));
            }
            self.bindings += 1;
            entries.push((crate::engine::bytes_from_nibbles(key)?, entry.clone()));
            Ok(())
        })?;
        let mut output = Vec::with_capacity(entries.len());
        let mut bounds = Bounds::default();
        let mut native_candidate = true;
        for (name, entry) in entries {
            crate::validate_name(&name)?;
            let (mode, oid, child) = match entry {
                Entry::Directory(id) => {
                    let child = self.directory(load, id, depth + 1, add)?;
                    native_candidate &= child.native_candidate && child.bounds.entries != 0;
                    (Mode::Directory, child.oid, child.bounds)
                }
                Entry::File { blob, executable } => (
                    if executable {
                        Mode::Executable
                    } else {
                        Mode::File
                    },
                    self.blob(load, blob, add)?,
                    Bounds::default(),
                ),
                Entry::Symlink(blob) => (
                    Mode::Symlink,
                    self.blob(load, blob, add)?,
                    Bounds::default(),
                ),
                _ => {
                    return Err(invalid(
                        "native conflicts/absent bindings cannot be exported",
                    ));
                }
            };
            bounds.entry(&name, child)?;
            output.push(GitTreeEntry { name, mode, oid });
        }
        output.sort_by_cached_key(|entry| sort_key(&entry.name, entry.mode));
        let result = TreeInfo {
            oid: add(root, Kind::Tree, &encode_tree(&output)?)?,
            bounds,
            native_candidate,
        };
        self.roots.insert(root, result);
        Ok(result)
    }

    fn blob<O: Borrow<Object>>(
        &mut self,
        load: &mut impl FnMut(Id) -> Result<O>,
        id: Id,
        add: &mut impl FnMut(Id, Kind, &[u8]) -> Result<GitOid>,
    ) -> Result<GitOid> {
        if let Some(oid) = self.blobs.get(&id) {
            return Ok(*oid);
        }
        let loaded = load(id)?;
        let Object::Blob(raw) = loaded.borrow() else {
            return Err(invalid("native file does not reference a blob"));
        };
        self.native_budget
            .add_with_limit(raw.len(), MAX_BLOB_BYTES, self.byte_limit())?;
        let oid = add(id, Kind::Blob, raw)?;
        self.blobs.insert(id, oid);
        Ok(oid)
    }
}

/// Bounded, offline original-source hashing across many overlapping roots.
/// Preserves nested empty directories. Retains only OIDs and traversal metrics,
/// not cloned blobs or serialized trees. Limits cover the union of roots.
#[derive(Default)]
pub struct GitTreeHasher {
    sources: SourceTrees,
    seen: BTreeMap<GitOid, (Kind, Id)>,
    budget: Budget,
    failed: bool,
}
impl GitTreeHasher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tree(&mut self, engine: &Engine, root: Id) -> Result<GitOid> {
        if let Err(error) = engine.require_verified_root(root) {
            self.failed = true;
            return Err(error.into());
        }
        self.hash_tree(|id| Ok(engine.object(id)?), root, false)
    }

    pub(crate) fn history() -> Self {
        Self::scoped(SourceBudget::History)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn streamed_source() -> Self {
        Self::scoped(SourceBudget::Streamed)
    }

    fn scoped(scope: SourceBudget) -> Self {
        Self {
            sources: SourceTrees {
                scope,
                ..SourceTrees::default()
            },
            ..Self::default()
        }
    }

    /// Only use with an already verified, immutable closure.
    pub(crate) fn verified_tree(
        &mut self,
        load: impl FnMut(Id) -> Result<Object>,
        root: Id,
        candidate: bool,
    ) -> Result<GitOid> {
        self.hash_tree(load, root, candidate)
    }

    fn hash_tree<O: Borrow<Object>>(
        &mut self,
        mut load: impl FnMut(Id) -> Result<O>,
        root: Id,
        candidate: bool,
    ) -> Result<GitOid> {
        let result = (|| {
            if self.failed {
                return Err(invalid("Git source hashing context has failed"));
            }
            let byte_limit = self.sources.byte_limit();
            let info = self
                .sources
                .directory(&mut load, root, 0, &mut |id, kind, raw| {
                    let oid = hash_object(kind, raw)?;
                    if let Some(previous) = self.seen.get(&oid) {
                        // Canonical source-to-Git serialization is injective
                        // for supported trees/blobs. Native identity detects
                        // observed aliases without retaining the source bytes.
                        if *previous != (kind, id) {
                            return Err(invalid("Git hash collision"));
                        }
                    } else {
                        self.budget
                            .add_with_limit(raw.len(), kind.byte_limit(), byte_limit)?;
                        self.seen.insert(oid, (kind, id));
                    }
                    Ok(oid)
                })?;
            if candidate && !info.native_candidate {
                return Err(invalid("native empty directory entries cannot be exported"));
            }
            Ok(info.oid)
        })();
        self.failed |= result.is_err();
        result
    }
}

/// Read-only, bounded planning followed by immutable candidate-object writes.
/// A failed planning operation invalidates the entire plan. Offline originals
/// preserve their raw commit, including opaque unfetched foreign parents.
/// Stock Git admission and every target slot are checked before any writes.
/// A successful write never publishes a ref. Plans containing the empty tree
/// additionally require a whole-target physical-storage fsck: unlike source
/// traversal, that scan is not bounded by the planned closure's size and may
/// reject unrelated target corruption. Git's normal reader synthesizes the
/// empty tree, masking both physical absence and corruption at that OID.
#[derive(Default)]
pub struct GitPlan {
    planned: PlannedObjects,
    sources: SourceTrees,
    native_roots: BTreeSet<Id>,
    failed: bool,
}
impl GitPlan {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn history() -> Self {
        Self {
            planned: PlannedObjects::history(),
            sources: SourceTrees {
                scope: SourceBudget::History,
                ..SourceTrees::default()
            },
            ..Self::default()
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn history_projection() -> Self {
        Self {
            planned: PlannedObjects::history_projection(),
            ..Self::history()
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn source_projection() -> Self {
        Self {
            planned: PlannedObjects::source_projection(),
            sources: SourceTrees {
                scope: SourceBudget::Streamed,
                ..SourceTrees::default()
            },
            ..Self::default()
        }
    }

    fn source_tree<O: Borrow<Object>>(
        &mut self,
        load: &mut impl FnMut(Id) -> Result<O>,
        root: Id,
    ) -> Result<TreeInfo> {
        self.sources.directory(load, root, 0, &mut |id, kind, raw| {
            self.planned.add_source(id, kind, raw)
        })
    }

    pub fn tree(&mut self, store: &GitStore, engine: &Engine, root: Id) -> Result<GitOid> {
        if let Err(error) = engine.require_verified_root(root) {
            self.failed = true;
            return Err(error.into());
        }
        let tree = self.plan_tree_loaded(&mut |id| Ok(engine.object(id)?), root)?;
        self.verify_syntax(store)?;
        Ok(tree)
    }

    /// Use only a loader from the same immutable, verified owning closure.
    pub(crate) fn plan_tree_loaded<O: Borrow<Object>>(
        &mut self,
        load: &mut impl FnMut(Id) -> Result<O>,
        root: Id,
    ) -> Result<GitOid> {
        let result = (|| {
            self.usable_objects()?;
            let info = self.source_tree(load, root)?;
            // This includes cached original roots: original policy must never
            // confer policy-1 representability on a native candidate.
            if !info.native_candidate {
                return Err(invalid("native empty directory entries cannot be exported"));
            }
            self.native_roots.insert(root);
            Ok(info.oid)
        })();
        self.failed |= result.is_err();
        result
    }

    /// Plan the complete current-source closure and unchanged original commit
    /// without Git. Foreign parents remain opaque OIDs, never fetched/fabricated.
    pub fn original(&mut self, engine: &Engine, root: Id, original: &GitCommit) -> Result<GitOid> {
        let result = (|| {
            self.usable_objects()?;
            let decoded = GitCommit::decode(original.oid, original.raw.clone())?;
            if decoded != *original {
                return Err(invalid("original Git commit fields do not match raw bytes"));
            }
            engine.require_verified_root(root)?;
            self.plan_original_loaded(&mut |id| Ok(engine.object(id)?), root, &decoded)
        })();
        self.failed |= result.is_err();
        result
    }

    /// Caller checked exact origin fields and verified the owning closure.
    pub(crate) fn plan_original_loaded<O: Borrow<Object>>(
        &mut self,
        load: &mut impl FnMut(Id) -> Result<O>,
        root: Id,
        original: &GitCommit,
    ) -> Result<GitOid> {
        let result = (|| {
            self.usable_objects()?;
            if self.source_tree(load, root)?.oid != original.tree {
                return Err(invalid("original Git source tree mismatch"));
            }
            self.planned.add(Kind::Commit, &original.raw)
        })();
        self.failed |= result.is_err();
        result
    }

    pub fn commit(
        &mut self,
        store: &GitStore,
        revision_id: Id,
        revision: &Revision,
        parents: &[GitOid],
    ) -> Result<GitOid> {
        let commit = self.plan_commit(store, revision_id, revision, parents)?;
        self.verify_syntax(store)?;
        Ok(commit)
    }

    pub(crate) fn plan_commit(
        &mut self,
        store: &GitStore,
        revision_id: Id,
        revision: &Revision,
        parents: &[GitOid],
    ) -> Result<GitOid> {
        let result = (|| {
            if self.failed {
                return Err(invalid("Git preflight plan has failed"));
            }
            if !self.native_roots.contains(&revision.root) {
                return Err(invalid("revision source tree was not preflighted"));
            }
            let tree = self.sources.roots[&revision.root].oid;
            let raw = native_commit_payload(revision_id, revision, tree, parents)?;
            for parent in parents {
                if let Some(kind) = self.planned.kind(*parent) {
                    if kind != Kind::Commit {
                        return Err(invalid("Git parent is not a commit"));
                    }
                } else {
                    store.object(*parent, Kind::Commit, MAX_OBJECT_BYTES)?;
                }
            }
            self.planned.add(Kind::Commit, raw.as_bytes())
        })();
        self.failed |= result.is_err();
        result
    }

    /// Repository projection may accumulate the graph first, but must finish
    /// stock grammar checks before returning any planned projection.
    pub(crate) fn verify_syntax(&mut self, store: &GitStore) -> Result<()> {
        self.usable_objects()?;
        let result = self.planned.validate_pending(store);
        self.failed |= result.is_err();
        result
    }

    pub fn write(&self, store: &GitStore) -> Result<()> {
        self.usable_objects()?.write(store)
    }

    fn usable_objects(&self) -> Result<&PlannedObjects> {
        if self.failed {
            return Err(invalid("Git preflight plan has failed"));
        }
        Ok(&self.planned)
    }
}

/// Pure policy-1 identity calculation. Does not certify Git admission or
/// availability; writing objects still requires stock Git checks.
pub(crate) fn project_native_commit(
    id: Id,
    revision: &Revision,
    tree: GitOid,
    parents: &[GitOid],
) -> Result<GitOid> {
    let raw = native_commit_payload(id, revision, tree, parents)?;
    hash_object(Kind::Commit, raw.as_bytes())
}

fn native_commit_payload(
    id: Id,
    revision: &Revision,
    tree: GitOid,
    parents: &[GitOid],
) -> Result<String> {
    if revision.git_origin.is_some() {
        return Err(invalid("Git imports require exact origin projection"));
    }
    if Object::Revision(revision.clone()).id()? != id {
        return Err(invalid("native revision ID mismatch"));
    }
    validate_commit_metadata(&revision.author, &revision.message)?;
    if revision.time_ns < 0 {
        return Err(invalid("negative Git export timestamps are unsupported"));
    }
    if parents.len() != revision.parents.len()
        || parents.len() > 16
        || parents.iter().collect::<BTreeSet<_>>().len() != parents.len()
    {
        return Err(invalid(
            "Git parents must correspond to ordered native parents",
        ));
    }
    let mut raw = format!("tree {}\n", tree.hex());
    for parent in parents {
        raw.push_str(&format!("parent {}\n", parent.hex()));
    }
    let minutes = revision.timezone_minutes;
    let zone = format!(
        "{}{:02}{:02}",
        if minutes < 0 { '-' } else { '+' },
        minutes.unsigned_abs() / 60,
        minutes.unsigned_abs() % 60
    );
    let identity = format!(
        "{} {} {}",
        revision.author,
        revision.time_ns.div_euclid(1_000_000_000),
        zone
    );
    raw.push_str(&format!(
        "author {identity}\ncommitter {identity}\navc-revision {id}\navc-time-ns {}\n\n",
        revision.time_ns
    ));
    raw.push_str(&revision.message);
    Ok(raw)
}
fn read_object_frame(
    reader: &mut impl BufRead,
    oid: GitOid,
    kind: Kind,
    remaining: usize,
) -> Result<Option<Vec<u8>>> {
    let mut header = Vec::new();
    reader.by_ref().take(129).read_until(b'\n', &mut header)?;
    if header.len() > 128 || !header.ends_with(b"\n") {
        return Err(invalid("invalid or overlong Git object header"));
    }
    let header = std::str::from_utf8(&header).map_err(|_| invalid("invalid Git object header"))?;
    let hex = oid.hex();
    // Only the exact protocol response is missing, and the caller must
    // still check the subprocess's complete output, diagnostics and status.
    if header == format!("{hex} missing\n") {
        return Ok(None);
    }
    let fields: Vec<_> = header.trim_end_matches('\n').split(' ').collect();
    if fields.len() != 3 || fields[0] != hex || fields[1] != kind.name() {
        return Err(invalid("missing Git object or incorrect object type"));
    }
    if fields[2].is_empty() || !fields[2].bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid("invalid Git object size"));
    }
    let length: usize = fields[2]
        .parse()
        .map_err(|_| Error::Limit("Git object size"))?;
    if length > kind.byte_limit() || length > remaining {
        return Err(Error::Limit("Git payload budget"));
    }
    let mut data = vec![0; length];
    reader.read_exact(&mut data)?;
    let mut end = [0];
    reader.read_exact(&mut end)?;
    if end != *b"\n" {
        return Err(invalid("Git payload framing"));
    }
    Ok(Some(data))
}

fn require_batch_eof(reader: &mut impl Read) -> Result<()> {
    if reader.read(&mut [0; 1])? != 0 {
        return Err(invalid("unexpected trailing Git batch output"));
    }
    Ok(())
}

fn parse_commit(oid: GitOid, raw: Vec<u8>) -> Result<GitCommit> {
    if raw.contains(&0) {
        return Err(invalid("NUL-containing Git commits are unsupported"));
    }
    let split = raw
        .windows(2)
        .position(|bytes| bytes == b"\n\n")
        .ok_or_else(|| invalid("Git commit lacks header separator"))?;
    let mut tree = None;
    let mut parents = Vec::new();
    let mut author = None;
    let mut committer = None;
    let mut continuation = false;
    for (index, line) in raw[..split].split(|b| *b == b'\n').enumerate() {
        if line.starts_with(b" ") {
            if !continuation {
                return Err(invalid("continuation on required Git header"));
            }
            continue;
        }
        let space = line
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(|| invalid("invalid Git commit header"))?;
        let (key, value) = (&line[..space], &line[space + 1..]);
        if key.is_empty() || !key.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-') {
            return Err(invalid("invalid Git commit header"));
        }
        continuation = false;
        match key {
            b"tree" => {
                if tree.is_some() || index != 0 {
                    return Err(invalid("Git tree must be the unique first header"));
                }
                tree = Some(header_oid(value)?);
            }
            b"parent" => {
                if tree.is_none() || author.is_some() {
                    return Err(invalid("Git parents must immediately follow tree"));
                }
                if parents.len() >= 16 {
                    return Err(Error::Limit("Git commit parents (maximum 16)"));
                }
                let parent = header_oid(value)?;
                if parents.contains(&parent) {
                    return Err(invalid("duplicate Git parent"));
                }
                parents.push(parent);
            }
            b"author" => {
                if tree.is_none() || author.is_some() || committer.is_some() {
                    return Err(invalid("Git author must uniquely follow tree/parents"));
                }
                author = Some(parse_person(value)?);
            }
            b"committer" => {
                if author.is_none() || committer.is_some() {
                    return Err(invalid("Git committer must uniquely follow author"));
                }
                committer = Some(parse_person(value)?);
            }
            _ => {
                if committer.is_none() {
                    return Err(invalid("extra Git headers must follow committer"));
                }
                continuation = true;
            }
        }
    }
    let tree = tree.ok_or_else(|| invalid("missing Git tree header"))?;
    let (author, _, _) = author.ok_or_else(|| invalid("missing Git author"))?;
    let author = std::str::from_utf8(author).map_err(|_| invalid("Git author is not UTF-8"))?;
    validate_identity(author)?;
    let author = author.to_owned();
    let (_, seconds, timezone_minutes) =
        committer.ok_or_else(|| invalid("missing Git committer"))?;
    let time_ns = seconds
        .checked_mul(1_000_000_000)
        .ok_or_else(|| invalid("Git committer timestamp outside native range"))?;
    let message =
        std::str::from_utf8(&raw[split + 2..]).map_err(|_| invalid("Git message is not UTF-8"))?;
    validate_message(message)?;
    let message = message.to_owned();
    Ok(GitCommit {
        oid,
        tree,
        parents,
        raw,
        author,
        message,
        time_ns,
        timezone_minutes,
    })
}
fn header_oid(raw: &[u8]) -> Result<GitOid> {
    if raw.len() != 40 {
        return Err(invalid("Git header requires a bare SHA-1 OID"));
    }
    std::str::from_utf8(raw)
        .map_err(|_| invalid("invalid Git header OID"))?
        .parse()
}
/// Check authored metadata against the Git commit grammar before an update.
pub fn validate_commit_metadata(author: &str, message: &str) -> Result<()> {
    validate_identity(author)?;
    validate_message(message)
}

fn validate_message(message: &str) -> Result<()> {
    if message.len() > MAX_MESSAGE {
        return Err(Error::Limit("Git message"));
    }
    if message.contains('\0') {
        return Err(invalid(
            "NUL-containing Git commit messages are unsupported",
        ));
    }
    Ok(())
}
fn validate_identity(identity: &str) -> Result<()> {
    if identity.len() > MAX_AUTHOR || identity.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
        return Err(invalid(
            "Git identity must be bounded and single-line without NUL",
        ));
    }
    validate_raw_identity(identity.as_bytes())
}
fn validate_raw_identity(identity: &[u8]) -> Result<()> {
    let split = identity
        .windows(2)
        .rposition(|b| b == b" <")
        .ok_or_else(|| invalid("Git identity requires Name <email>"))?;
    let name = &identity[..split];
    let email = identity[split + 2..]
        .strip_suffix(b">")
        .ok_or_else(|| invalid("Git identity requires Name <email>"))?;
    if name.is_empty()
        || email.is_empty()
        || name
            .iter()
            .chain(email)
            .any(|b| matches!(b, b'<' | b'>' | 0 | b'\r' | b'\n'))
    {
        return Err(invalid("Git identity requires Name <email>"));
    }
    Ok(())
}
fn parse_person(raw: &[u8]) -> Result<(&[u8], i64, i16)> {
    let mut fields = raw.rsplitn(3, |b| *b == b' ');
    let zone = fields
        .next()
        .ok_or_else(|| invalid("missing Git timezone"))?;
    let seconds = fields
        .next()
        .ok_or_else(|| invalid("missing Git timestamp"))?;
    let identity = fields
        .next()
        .ok_or_else(|| invalid("missing Git identity"))?;
    validate_raw_identity(identity)?;
    let seconds = std::str::from_utf8(seconds).map_err(|_| invalid("invalid Git timestamp"))?;
    if seconds.is_empty()
        || !seconds.bytes().all(|b| b.is_ascii_digit())
        || (seconds.len() > 1 && seconds.starts_with('0'))
    {
        return Err(invalid("invalid Git timestamp"));
    }
    let seconds = seconds
        .parse()
        .map_err(|_| invalid("Git timestamp out of range"))?;
    if zone.len() != 5
        || !matches!(zone[0], b'+' | b'-')
        || !zone[1..].iter().all(u8::is_ascii_digit)
    {
        return Err(invalid("invalid Git timezone"));
    }
    let hour = i16::from(zone[1] - b'0') * 10 + i16::from(zone[2] - b'0');
    let minute = i16::from(zone[3] - b'0') * 10 + i16::from(zone[4] - b'0');
    if hour > 23 || minute > 59 {
        return Err(invalid("Git timezone outside +/-2359"));
    }
    let minutes = (hour * 60 + minute) * if zone[0] == b'-' { -1 } else { 1 };
    Ok((identity, seconds, minutes))
}
fn limits() -> Limits {
    Limits {
        objects: MAX_OBJECTS,
        bindings: MAX_ENTRIES,
        bytes: MAX_CLOSURE_BYTES,
    }
}
fn invalid(message: &str) -> Error {
    Error::Invalid(message.to_owned())
}
