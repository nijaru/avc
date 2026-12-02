//! Isolated Git transport and validated, exact endpoint/branch identities.
use super::{GitOid, GitStore, Reap, invalid};
use crate::repository::{Error, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    ffi::OsString,
    fs::OpenOptions,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
};

const STAGED_REF: &str = "refs/avc/fetched";

/// Per-invocation HTTPS settings. Deliberately not Debug, serialized, or part
/// of the endpoint identity or any receipt.
#[derive(Default)]
pub struct GitHttpsOptions {
    authorization: Option<String>,
    ca_file: Option<PathBuf>,
}

impl GitHttpsOptions {
    pub fn basic(user: &str, token: &str) -> Result<Self> {
        if user.is_empty()
            || user.len() > 1024
            || user.contains(':')
            || token.is_empty()
            || token.len() > 8192
            || user.chars().chain(token.chars()).any(char::is_control)
        {
            return Err(invalid("invalid Git HTTPS username or token"));
        }
        Ok(Self {
            authorization: Some(format!(
                "Authorization: Basic {}",
                STANDARD.encode(format!("{user}:{token}"))
            )),
            ca_file: None,
        })
    }

    pub fn with_ca_file(mut self, path: PathBuf) -> Self {
        self.ca_file = Some(path);
        self
    }

    pub(crate) fn has_auth(&self) -> bool {
        self.authorization.is_some()
    }

    pub fn is_empty(&self) -> bool {
        !self.has_auth() && self.ca_file.is_none()
    }
}

/// The configured transport and branch, not a permanent remote repository ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitUpstream {
    remote: String,
    branch: String,
    transport: Transport,
}

impl GitUpstream {
    /// Validates spelling without Git, filesystem access or network I/O.
    pub fn new(remote: &str, branch: &str) -> Result<Self> {
        let transport = Transport::parse(remote)?;
        if !branch.starts_with("refs/heads/")
            || branch.len() > 1024
            || branch
                .chars()
                .any(|c| c.is_control() || " ~^:?*[\\".contains(c))
            || branch.contains("..")
            || branch.contains("@{")
            || branch.ends_with('.')
            || branch
                .split('/')
                .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
        {
            return Err(invalid("invalid Git branch name; expected refs/heads/NAME"));
        }
        Ok(Self {
            remote: remote.to_owned(),
            branch: branch.to_owned(),
            transport,
        })
    }

    pub fn remote(&self) -> &str {
        &self.remote
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }

    pub(crate) fn is_https(&self) -> bool {
        self.transport == Transport::Https
    }

    pub(super) fn open_bare(&self) -> Result<GitStore> {
        if self.transport != Transport::Bare {
            return Err(invalid("operation requires a trusted local bare endpoint"));
        }
        GitStore::open_bare(Path::new(&self.remote))
    }

    fn endpoint(&self) -> Result<(OsString, &'static str)> {
        match self.transport {
            Transport::Bare => Ok((self.open_bare()?.git_dir.into_os_string(), "file")),
            Transport::Https => Ok((self.remote.clone().into(), "https")),
        }
    }
}

pub(crate) struct StagedGit {
    _directory: tempfile::TempDir,
    pub(crate) store: GitStore,
}

/// A verified smart fetch bound to the exact endpoint, branch and commit it
/// observed. Only the operation that recorded it may carry it into pull.
pub(crate) struct GitSnapshot {
    staged: StagedGit,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    upstream: GitUpstream,
    pub(crate) commit: GitOid,
}

impl GitSnapshot {
    pub(crate) fn fetch(upstream: GitUpstream, https: &GitHttpsOptions) -> Result<Self> {
        let (staged, commit) = StagedGit::fetch_snapshot(&upstream, https, false)?;
        Ok(Self {
            staged,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            upstream,
            commit,
        })
    }

    pub(crate) fn store(&self) -> &GitStore {
        &self.staged.store
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn deepen(
        &self,
        upstream: &GitUpstream,
        expected: GitOid,
        https: &GitHttpsOptions,
    ) -> Result<&GitStore> {
        if &self.upstream != upstream || self.commit != expected {
            return Err(invalid("Git snapshot does not match the pinned upstream"));
        }
        self.staged.deepen(upstream, expected, https)?;
        Ok(self.store())
    }
}

pub(crate) struct StagedHttpsPush {
    staged: StagedGit,
    exec: PathBuf,
}

impl StagedGit {
    pub(crate) fn init() -> Result<Self> {
        let directory = tempfile::Builder::new().prefix("avc-git-").tempdir()?;
        let store = GitStore {
            git_dir: directory.path().canonicalize()?,
            sync_writes: false,
        };
        store.small(
            &[
                "init",
                "--quiet",
                "--bare",
                "--template=",
                "--object-format=sha1",
                "--initial-branch=avc",
            ],
            &[],
            0,
        )?;

        Ok(Self {
            _directory: directory,
            store,
        })
    }

    /// Snapshots fetch depth one. Publication fetches the complete branch to
    /// prove actual Git ancestry and prepare a connected pack without promises.
    pub(crate) fn fetch(
        upstream: &GitUpstream,
        expected: GitOid,
        https: &GitHttpsOptions,
        full_history: bool,
    ) -> Result<Self> {
        let (staged, actual) = Self::fetch_snapshot(upstream, https, full_history)?;
        if actual != expected {
            return Err(Error::StaleGitTip { expected, actual });
        }
        Ok(staged)
    }

    pub(crate) fn fetch_snapshot(
        upstream: &GitUpstream,
        https: &GitHttpsOptions,
        full_history: bool,
    ) -> Result<(Self, GitOid)> {
        let staged = Self::init()?;
        let actual = staged.fetch_branch(upstream, https, full_history)?;
        Ok((staged, actual))
    }

    /// Fill in ancestry in the same private HTTPS staging store. The shallow
    /// pack was already fetched with fsck; the next fetch negotiates against
    /// its verified objects. Never return a different tip or a shallow graph.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn deepen(
        &self,
        upstream: &GitUpstream,
        expected: GitOid,
        https: &GitHttpsOptions,
    ) -> Result<()> {
        let actual = self.staged_tip()?;
        if actual != expected {
            return Err(Error::StaleGitTip { expected, actual });
        }
        let actual = self.fetch_branch(upstream, https, true)?;
        if actual != expected {
            return Err(Error::StaleGitTip { expected, actual });
        }
        Ok(())
    }

    fn fetch_branch(
        &self,
        upstream: &GitUpstream,
        https: &GitHttpsOptions,
        full_history: bool,
    ) -> Result<GitOid> {
        let branch = upstream.branch();
        let (endpoint, protocol) = upstream.endpoint()?;
        if full_history && !upstream.is_https() {
            return Err(invalid("full-history transport staging requires HTTPS"));
        }
        let store = &self.store;
        store
            .small(&["check-ref-format", branch], &[], 0)
            .map_err(|_| invalid("invalid Git branch name"))?;
        let mut command = self.transport_command(protocol, https)?;
        if protocol == "file" {
            // For a depth-one snapshot on the same machine, searching for
            // deltas among current files and compressing harder can cost
            // more than the saved private pack I/O. Git clears command-line
            // -c settings when starting upload-pack for a local path. Supply
            // only these defaults via a private file that survives that
            // boundary, not through the user's configuration.
            let config = store.git_dir.join("avc-local-snapshot.conf");
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&config)?
                .write_all(b"[pack]\n\twindow = 0\n\tcompression = 1\n")?;
            command.env("GIT_CONFIG_GLOBAL", config);
        }
        command.args(["-c", "fetch.fsckObjects=true", "fetch", "--quiet"]);
        // Git's INFINITE_DEPTH requests the entire history, but still requires
        // smart HTTP. An ordinary unbounded fetch could fall back to a dumb
        // object walk and follow http-alternates with our headers.
        command.arg(if full_history {
            "--depth=2147483647"
        } else {
            "--depth=1"
        });
        let status = command
            .args([
                "--no-tags",
                "--no-recurse-submodules",
                "--no-write-fetch-head",
                "--no-auto-maintenance",
                "--no-write-commit-graph",
                "--refmap=",
                "--",
            ])
            .arg(endpoint)
            .arg(format!("{branch}:{STAGED_REF}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            // Do not relay arbitrary server diagnostics or credential prompts.
            return Err(invalid(
                "Git transport failed; check endpoint, branch, access and SHA-1 support",
            ));
        }
        if full_history
            && store.small(&["rev-parse", "--is-shallow-repository"], &[], 16)? != b"false\n"
        {
            return Err(invalid(
                "Git HTTPS operation requires complete, non-shallow branch ancestry",
            ));
        }
        self.staged_tip()
    }

    fn staged_tip(&self) -> Result<GitOid> {
        let actual = self.store.small(
            &["rev-parse", "--verify", "--end-of-options", STAGED_REF],
            &[],
            41,
        )?;
        std::str::from_utf8(
            actual
                .strip_suffix(b"\n")
                .ok_or_else(|| invalid("Git staging ref framing"))?,
        )
        .map_err(|_| invalid("Git staging ref is not a SHA-1 OID"))?
        .parse()
    }

    fn transport_command(&self, protocol: &str, https: &GitHttpsOptions) -> Result<Command> {
        // The isolated HOME also rules out incidental netrc credentials.
        let mut command = self.store.command();
        command
            .env("GIT_ALLOW_PROTOCOL", protocol)
            .env("HOME", &self.store.git_dir)
            .args([
                "-c",
                "credential.helper=",
                "-c",
                "credential.interactive=never",
                "-c",
                "http.sslVerify=true",
                "-c",
                "http.followRedirects=false",
                "-c",
                "http.lowSpeedLimit=1",
                "-c",
                "http.lowSpeedTime=30",
            ]);
        if protocol != "https" && !https.is_empty() {
            return Err(invalid(
                "HTTPS options cannot be used with a local Git endpoint",
            ));
        }
        if let Some(header) = &https.authorization {
            // Env-scoped Git config avoids credentials in argv, the URL, files,
            // and durable journal metadata. Never relay transport diagnostics.
            command
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                .env("GIT_CONFIG_VALUE_0", header);
        }
        if let Some(path) = &https.ca_file {
            command.env("GIT_SSL_CAINFO", path.canonicalize()?);
        }
        Ok(command)
    }

    pub(crate) fn inspect_https(
        &self,
        upstream: &GitUpstream,
        https: &GitHttpsOptions,
    ) -> Result<Option<GitOid>> {
        if !upstream.is_https() {
            return Err(invalid("operation requires a Git HTTPS endpoint"));
        }
        let mut command = self.transport_command("https", https)?;
        // --symref lets an advertised symbolic branch refuse. The server's
        // later old-OID transaction, not this snapshot, owns the lease.
        command.args([
            "-c",
            "protocol.version=2",
            "ls-remote",
            "--symref",
            "--exit-code",
            "--",
            upstream.remote(),
            upstream.branch(),
        ]);
        let (output, status) = transport_output(command)?;
        if status.code() == Some(2) && output.is_empty() {
            return Ok(None);
        }
        if !status.success() {
            return Err(invalid("unable to inspect Git HTTPS branch"));
        }
        let line =
            std::str::from_utf8(&output).map_err(|_| invalid("Git HTTPS ref response framing"))?;
        if line.starts_with("ref: ") {
            return Err(invalid(
                "Git HTTPS publication refuses an advertised symbolic branch",
            ));
        }
        let (oid, branch) = line
            .strip_suffix('\n')
            .and_then(|line| line.split_once('\t'))
            .ok_or_else(|| invalid("Git HTTPS ref response framing"))?;
        if branch != upstream.branch() {
            return Err(invalid("unexpected Git HTTPS ref response"));
        }
        Ok(Some(oid.parse()?))
    }

    #[cfg(unix)]
    pub(crate) fn into_https_push(self) -> Result<StagedHttpsPush> {
        use std::{
            fs,
            os::unix::fs::{PermissionsExt, symlink},
        };
        // Git's dumb HTTP push fallback (WebDAV) does not carry send-pack's
        // explicit CAS lease. Only allow the stock HTTPS helper and builtins.
        // Establish this isolation before any durable submission is reserved.
        let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        let git = std::env::split_paths(&path)
            .map(|p| p.join("git"))
            .find(|p| {
                fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .ok_or_else(|| invalid("Git executable is not on PATH"))?
            .canonicalize()?;
        let builtins = self.store.small(&["--list-cmds=builtins"], &[], 16384)?;
        if builtins
            .split(|b| b.is_ascii_whitespace())
            .any(|name| name == b"http-push")
        {
            return Err(invalid("cannot isolate Git WebDAV publication"));
        }
        let git_exec = self.store.small(&["--exec-path"], &[], 8192)?;
        let git_exec = std::str::from_utf8(
            git_exec
                .strip_suffix(b"\n")
                .ok_or_else(|| invalid("Git exec-path framing"))?,
        )
        .map_err(|_| invalid("Git exec path is not UTF-8"))?;
        let helper = Path::new(git_exec)
            .join("git-remote-https")
            .canonicalize()?;
        let allowed = self.store.git_dir.join("avc-smart-http");
        fs::create_dir(&allowed)?;
        symlink(git, allowed.join("git"))?;
        symlink(helper, allowed.join("git-remote-https"))?;
        Ok(StagedHttpsPush {
            staged: self,
            exec: allowed,
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn into_https_push(self) -> Result<StagedHttpsPush> {
        Err(invalid("isolated Git HTTPS publication requires Unix"))
    }
}

impl StagedHttpsPush {
    pub(crate) fn publish(
        &self,
        upstream: &GitUpstream,
        expected: Option<GitOid>,
        candidate: GitOid,
        https: &GitHttpsOptions,
    ) -> Result<()> {
        let mut command = self.staged.transport_command("https", https)?;
        command
            .env("GIT_EXEC_PATH", &self.exec)
            .env("PATH", &self.exec);
        let spec = format!("{}:{}", candidate.hex(), upstream.branch());
        let lease = format!(
            "--force-with-lease={}:{}",
            upstream.branch(),
            expected.map_or_else(String::new, |oid| oid.hex())
        );
        command.args([
            "push",
            "--porcelain",
            "--no-follow-tags",
            "--no-verify",
            "--recurse-submodules=no",
            &lease,
            "--",
            upstream.remote(),
            &spec,
        ]);
        let (output, status) = transport_output(command)?;
        if !status.success() || !confirmed_update(&output, &spec, expected, candidate) {
            return Err(invalid(if expected.is_some() {
                "Git HTTPS push did not acknowledge the leased fast-forward"
            } else {
                "Git HTTPS push did not acknowledge the branch creation"
            }));
        }
        Ok(())
    }
}

fn transport_output(mut cmd: Command) -> Result<(Vec<u8>, ExitStatus)> {
    let mut child = Reap(cmd.stdin(Stdio::null()).stderr(Stdio::null()).spawn()?);
    let output = child
        .0
        .stdout
        .take()
        .ok_or_else(|| invalid("Git transport stdout unavailable"))?;
    let mut bytes = Vec::new();
    output.take(8193).read_to_end(&mut bytes)?;
    if bytes.len() > 8192 {
        return Err(Error::Limit("Git transport response"));
    }
    Ok((bytes, child.0.wait()?))
}

fn confirmed_update(bytes: &[u8], spec: &str, expected: Option<GitOid>, candidate: GitOid) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut lines = text.split('\n');
    let (Some(target), Some(update), Some("Done"), Some(""), None) = (
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
    ) else {
        return false;
    };
    if !target.starts_with("To ") {
        return false;
    }
    let mut fields = update.split('\t');
    let (Some(flag), Some(refspec), Some(summary), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return false;
    };
    if refspec != spec {
        return false;
    }
    let Some(expected) = expected else {
        return flag == "*" && summary == "[new branch]";
    };
    let Some((old, new)) = summary.split_once("..") else {
        return false;
    };
    flag == " "
        && !old.is_empty()
        && !new.is_empty()
        && expected.hex().starts_with(old)
        && candidate.hex().starts_with(new)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Transport {
    Bare,
    Https,
}

impl Transport {
    fn parse(remote: &str) -> Result<Self> {
        if remote.len() <= 4096 && !remote.chars().any(char::is_control) {
            if Path::new(remote).is_absolute() {
                return Ok(Self::Bare);
            }
            if is_https(remote) {
                return Ok(Self::Https);
            }
        }
        Err(invalid(
            "expected an HTTPS Git URL without credentials or an absolute path to a trusted bare Git repository",
        ))
    }
}

// Deliberately narrow HTTPS URL grammar: no credentials, queries or escapes.
fn is_https(remote: &str) -> bool {
    if let Some((authority, path)) = remote
        .strip_prefix("https://")
        .and_then(|s| s.split_once('/'))
        && !path.is_empty()
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-~".contains(&b))
    {
        let (host, port) = authority
            .rsplit_once(':')
            .map_or((authority, None), |(h, p)| (h, Some(p)));
        let valid_port = port.is_none_or(|p| {
            !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && p.parse::<u16>().is_ok_and(|n| n != 0)
        });
        let valid_host = host.len() <= 253
            && host.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        return valid_host && valid_port;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_porcelain_acknowledges_only_the_requested_ref_transaction() {
        let old: GitOid = "1111111111111111111111111111111111111111".parse().unwrap();
        let new: GitOid = "2222222222222222222222222222222222222222".parse().unwrap();
        let spec = format!("{}:refs/heads/main", new.hex());
        let check = |lease, status: &str, refspec: &str, summary: &str| {
            confirmed_update(
                format!("To https://example.test/repo\n{status}\t{refspec}\t{summary}\nDone\n")
                    .as_bytes(),
                &spec,
                lease,
                new,
            )
        };
        assert!(check(Some(old), " ", &spec, "1111111..2222222"));
        assert!(!check(Some(old), "=", &spec, "[up to date]"));
        assert!(!check(
            Some(old),
            "+",
            &spec,
            "1111111...2222222 (forced update)"
        ));
        assert!(!check(Some(old), " ", &spec, "3333333..2222222"));
        assert!(!check(Some(old), "*", &spec, "[new branch]"));
        assert!(check(None, "*", &spec, "[new branch]"));
        assert!(!check(None, "*", "HEAD:refs/heads/main", "[new branch]"));
        assert!(!check(None, "=", &spec, "[up to date]"));
        assert!(!check(None, " ", &spec, "1111111..2222222"));
        assert!(!confirmed_update(b"Done\n", &spec, Some(old), new));
    }

    #[test]
    fn https_endpoint_allowlist_never_selects_another_scheme_or_embedded_credentials() {
        for url in [
            "https://example.test/owner/repo.git",
            "https://git.test:8443/repo",
        ] {
            assert_eq!(Transport::parse(url).unwrap(), Transport::Https);
        }
        for url in [
            "http://example.test/repo",
            "ssh://example.test/repo",
            "file:///tmp/git",
            "https::example.test/repo",
            "example.test:repo",
            "https://user:secret@example.test/repo",
            "https://example.test/repo?credential=secret",
            "https://example.test/repo#fragment",
            "https://example.test%40elsewhere.test/repo",
            "https://example.test\\@elsewhere.test/repo",
            "https://example.test:65536/repo",
            "https:///example.test/repo",
        ] {
            let error = Transport::parse(url).unwrap_err().to_string();
            assert!(!error.contains("secret"));
        }
    }
}
