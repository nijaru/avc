//! Publication to a locally trusted bare SHA-1 repository. A prepared Git
//! reference transaction holds the no-dereference lock while we check ref type.
use super::{GitOid, GitPlan, GitStore, GitUpstream, Reap, StagedGit, invalid};
use crate::repository::Result;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    process::Stdio,
};

pub(crate) struct BarePush {
    store: GitStore,
    branch: String,
}

impl BarePush {
    pub(crate) fn open(upstream: &GitUpstream) -> Result<Self> {
        let mut store = upstream.open_bare()?;
        for path in [
            "commondir",
            "worktrees",
            "shallow",
            "objects/info/alternates",
        ] {
            match fs::symlink_metadata(store.git_dir.join(path)) {
                Ok(_) => {
                    return Err(invalid(
                        "Git push requires a standalone, non-shallow bare repository without alternates or linked worktrees",
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        if !fs::symlink_metadata(store.git_dir.join("objects"))?.is_dir() {
            return Err(invalid("Git push requires a local object directory"));
        }
        store.sync_writes = true;
        Ok(Self {
            store,
            branch: upstream.branch().to_owned(),
        })
    }

    /// Consume the private store once it borrows target objects. No writer may
    /// use it afterward: Git can freshen object mtimes even in an alternate.
    pub(crate) fn verify_staged_fast_forward(
        &self,
        scratch: StagedGit,
        expected: GitOid,
        candidate: GitOid,
    ) -> Result<()> {
        let objects = self.store.git_dir.join("objects");
        let path = objects
            .to_str()
            .filter(|p| !p.contains(['\n', '\r']))
            .ok_or_else(|| invalid("Git object directory cannot be represented as an alternate"))?;
        fs::write(
            scratch.store.git_dir.join("objects/info/alternates"),
            format!("{path}\n"),
        )?;
        scratch.store.verify_fast_forward(expected, candidate)
    }

    pub(crate) fn tip(&self) -> Result<Option<GitOid>> {
        // Exact name sorts before any descendant match. A descendant alone
        // is not a match, and tags or abbreviated branch names never qualify.
        let out = self.store.small(
            &[
                "for-each-ref",
                "--sort=refname",
                "--count=1",
                "--format=%(refname)%00%(objectname)%00%(symref)",
                &self.branch,
            ],
            &[],
            8192,
        )?;
        if out.is_empty() {
            return Ok(None);
        }
        let line = out
            .strip_suffix(b"\n")
            .ok_or_else(|| invalid("Git branch query framing"))?;
        let [refname, oid, symref]: [&[u8]; 3] = line
            .split(|&b| b == 0)
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| invalid("Git branch query framing"))?;
        if refname != self.branch.as_bytes() {
            return Ok(None);
        }
        if !symref.is_empty() {
            return Err(invalid("Git push refuses a symbolic branch"));
        }
        parse_oid(oid).map(Some)
    }

    pub(crate) fn require_tip(&self, expected: GitOid) -> Result<()> {
        let current = self.tip()?;
        if current == Some(expected) {
            return Ok(());
        }
        let actual = current.map_or_else(|| "missing".to_owned(), |oid| oid.to_string());
        Err(invalid(&format!(
            "stale Git push target: expected {expected}, found {actual}"
        )))
    }

    pub(crate) fn publish(
        &self,
        plan: &GitPlan,
        expected: GitOid,
        candidate: GitOid,
    ) -> Result<()> {
        self.require_tip(expected)?;
        plan.write(&self.store)?;
        // Confirm dependencies against the actual recipient after installing
        // the plan, not only against the working scratch store.
        self.store.connected(candidate)?;
        self.update(expected, candidate)
    }

    fn update(&self, expected: GitOid, candidate: GitOid) -> Result<()> {
        let mut child = Reap(
            self.store
                .command()
                .args(["update-ref", "--stdin"])
                .stderr(Stdio::null())
                .spawn()?,
        );
        let mut input = child
            .0
            .stdin
            .take()
            .ok_or_else(|| invalid("Git ref stdin unavailable"))?;
        let output = child
            .0
            .stdout
            .take()
            .ok_or_else(|| invalid("Git ref stdout unavailable"))?;
        let mut output = BufReader::new(output);
        let result = (|| -> Result<()> {
            write!(
                input,
                "start\noption no-deref\nupdate {} {} {}\nprepare\n",
                self.branch,
                candidate.hex(),
                expected.hex()
            )?;
            expect_line(&mut output, b"start: ok\n")?;
            expect_line(&mut output, b"prepare: ok\n")?;
            // no-deref alone would replace a symref resolving to the old OID.
            // With the named ref locked, reject that case before commit.
            self.require_tip(expected)?;
            input.write_all(b"commit\n")?;
            expect_line(&mut output, b"commit: ok\n")?;
            Ok(())
        })();
        // EOF aborts an explicit transaction that never received commit. Wait
        // for Git to clean up the lock; a lost reply is not a rollback claim.
        drop(input);
        let status = child.0.wait()?;
        result?;
        if !status.success() || output.read(&mut [0; 1])? != 0 {
            return Err(invalid("Git ref transaction did not acknowledge commit"));
        }
        Ok(())
    }
}

impl GitStore {
    pub(crate) fn verify_fast_forward(&self, expected: GitOid, candidate: GitOid) -> Result<()> {
        if expected == candidate {
            return Err(invalid(
                "Git push requires a distinct fast-forward candidate",
            ));
        }
        self.connected(candidate)?;
        let (_, status) = self.run_status(
            &[
                "merge-base",
                "--is-ancestor",
                &expected.hex(),
                &candidate.hex(),
            ],
            &[],
            |r| {
                if r.read(&mut [0; 1])? == 0 {
                    Ok(())
                } else {
                    Err(invalid("unexpected Git ancestor output"))
                }
            },
        )?;
        if !status.success() {
            return Err(invalid(
                "Git push candidate is not a proven fast-forward of the expected tip",
            ));
        }
        Ok(())
    }

    fn connected(&self, candidate: GitOid) -> Result<()> {
        self.small(
            &[
                "rev-list",
                "--objects",
                "--quiet",
                "--missing=error",
                &candidate.hex(),
                "--",
            ],
            &[],
            0,
        )
        .map_err(|_| invalid("Git push requires a complete candidate object graph"))?;
        Ok(())
    }
}

fn parse_oid(bytes: &[u8]) -> Result<GitOid> {
    std::str::from_utf8(bytes)
        .map_err(|_| invalid("Git branch OID framing"))?
        .parse()
}

fn expect_line(reader: &mut impl BufRead, expected: &[u8]) -> Result<()> {
    let mut bytes = Vec::new();
    reader
        .take(expected.len() as u64 + 1)
        .read_until(b'\n', &mut bytes)?;
    if bytes != expected {
        return Err(invalid(
            "Git ref transaction refused or returned an invalid acknowledgement",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Kind;

    #[test]
    fn prepared_transaction_does_not_replace_or_follow_a_symbolic_branch() {
        let target = StagedGit::init().unwrap();
        let store = &target.store;
        let tree = parse_oid(&store.small(&["mktree"], &[], 41).unwrap()[..40]).unwrap();
        let identity = "Author <author@example.test> 1700000000 +0000";
        let commit = |parent: String| {
            let data = format!(
                "tree {}\n{parent}author {identity}\ncommitter {identity}\n\nmessage\n",
                tree.hex()
            );
            store.hash(Kind::Commit, data.as_bytes(), true).unwrap()
        };
        let old = commit(String::new());
        let candidate = commit(format!("parent {}\n", old.hex()));
        store
            .small(&["update-ref", "refs/heads/main", &old.hex()], &[], 0)
            .unwrap();
        let alias = "refs/heads/alias";
        store
            .small(&["symbolic-ref", alias, "refs/heads/main"], &[], 0)
            .unwrap();
        let endpoint = BarePush {
            store: GitStore::open(&store.git_dir).unwrap(),
            branch: alias.to_owned(),
        };
        // Exercise the locked check directly, as if the alias appeared after
        // initial preflight and before update-ref acquired the branch lock.
        let refused = endpoint.update(old, candidate).unwrap_err();
        assert!(refused.to_string().contains("symbolic branch"), "{refused}");
        assert_eq!(
            store.small(&["symbolic-ref", alias], &[], 100).unwrap(),
            b"refs/heads/main\n"
        );
        assert_eq!(
            store
                .small(&["rev-parse", "refs/heads/main"], &[], 41)
                .unwrap(),
            format!("{}\n", old.hex()).as_bytes()
        );
        // The abandoned transaction must not leave a stale Git lock.
        store
            .small(&["symbolic-ref", "--delete", alias], &[], 0)
            .unwrap();
    }
}
