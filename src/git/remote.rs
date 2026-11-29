//! Read-only transport and validated, exact endpoint/branch identities.
use super::{GitOid, GitStore, invalid};
use crate::repository::{Error, Result};
use std::{ffi::OsString, path::Path, process::Stdio};

const STAGED_REF: &str = "refs/avc/fetched";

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

    pub(super) fn open_bare(&self) -> Result<GitStore> {
        if self.transport != Transport::Bare {
            return Err(invalid(
                "Git push requires a trusted local bare endpoint; network push is not supported",
            ));
        }
        let store = GitStore::open(Path::new(&self.remote))?;
        if store.small(&["rev-parse", "--is-bare-repository"], &[], 16)? != b"true\n" {
            return Err(invalid("local Git transport requires a bare repository"));
        }
        Ok(store)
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

    pub(crate) fn fetch(upstream: &GitUpstream, expected: GitOid) -> Result<Self> {
        let branch = upstream.branch();
        let (endpoint, protocol) = upstream.endpoint()?;
        let staged = Self::init()?;
        let store = &staged.store;
        store
            .small(&["check-ref-format", branch], &[], 0)
            .map_err(|_| invalid("invalid Git branch name"))?;
        // The new store has no config beyond init, no hooks and no remotes.
        // Widen the plumbing subprocess's protocol allowlist for this one call.
        let status = store
            .command()
            .env("GIT_ALLOW_PROTOCOL", protocol)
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
                "-c",
                "fetch.fsckObjects=true",
                "fetch",
                "--quiet",
                "--depth=1",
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
        let actual = store.small(
            &["rev-parse", "--verify", "--end-of-options", STAGED_REF],
            &[],
            41,
        )?;
        let actual: GitOid = std::str::from_utf8(
            actual
                .strip_suffix(b"\n")
                .ok_or_else(|| invalid("Git staging ref framing"))?,
        )
        .map_err(|_| invalid("Git staging ref is not a SHA-1 OID"))?
        .parse()?;
        if actual != expected {
            return Err(Error::StaleGitTip { expected, actual });
        }
        Ok(staged)
    }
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
