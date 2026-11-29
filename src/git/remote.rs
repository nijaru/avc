//! Read-only transport. An endpoint supplies bytes for an exact commit; it
//! never becomes mutable tracking authority in the native repository.
use super::{GitOid, GitStore, invalid};
use crate::repository::{Error, Result};
use std::{ffi::OsString, path::Path, process::Stdio};

const STAGED_REF: &str = "refs/avc/fetched";

pub(crate) struct StagedTip {
    _directory: tempfile::TempDir,
    pub(crate) store: GitStore,
}

impl StagedTip {
    pub(crate) fn fetch(remote: &str, branch: &str, expected: GitOid) -> Result<Self> {
        if !branch.starts_with("refs/heads/") || branch.len() > 1024 {
            return Err(invalid("expected a full Git branch name under refs/heads/"));
        }
        let (endpoint, protocol) = endpoint(remote)?;
        let directory = tempfile::Builder::new().prefix("avc-git-").tempdir()?;
        let store = GitStore {
            git_dir: directory.path().canonicalize()?,
        };
        store
            .small(&["check-ref-format", branch], &[], 0)
            .map_err(|_| invalid("invalid Git branch name"))?;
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
        Ok(Self {
            _directory: directory,
            store,
        })
    }
}

fn endpoint(remote: &str) -> Result<(OsString, &'static str)> {
    if Path::new(remote).is_absolute() {
        let store = GitStore::open(Path::new(remote))?;
        if store.small(&["rev-parse", "--is-bare-repository"], &[], 16)? != b"true\n" {
            return Err(invalid("local Git transport requires a bare repository"));
        }
        return Ok((store.git_dir.into_os_string(), "file"));
    }
    // Deliberately narrow HTTPS URL grammar. Reject credentials, fragments,
    // queries and escapes, and never reinterpret another scheme as a path.
    if remote.len() <= 4096
        && let Some((authority, path)) = remote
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
        if valid_host && valid_port {
            return Ok((remote.into(), "https"));
        }
    }
    Err(invalid(
        "expected an HTTPS Git URL without credentials or an absolute path to a trusted bare Git repository",
    ))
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
            assert_eq!(endpoint(url).unwrap(), (url.into(), "https"));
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
            let error = endpoint(url).unwrap_err().to_string();
            assert!(!error.contains("secret"));
        }
    }
}
