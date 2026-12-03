//! Publication to a locally trusted bare SHA-1 repository. A prepared Git
//! reference transaction holds the no-dereference lock while we check ref type.
use super::{GitOid, GitPlan, GitStore, GitUpstream, PlannedObjects, Reap, StagedGit, invalid};
use crate::repository::Result;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    process::Stdio,
};

pub(crate) struct BarePush {
    pub(super) store: GitStore,
    reference: String,
}

pub(crate) struct BareTag(BarePush);

impl BareTag {
    pub(crate) fn open(
        git_dir: &std::path::Path,
        name: &crate::repository::RefName,
    ) -> Result<Self> {
        if !name.is_tag() {
            return Err(invalid(
                "Git tag exchange requires an exact tags/NAME label",
            ));
        }
        let mut store = GitStore::open_bare(git_dir)?;
        store.require_local_objects()?;
        store.require_absent(
            &["worktrees", "shallow"],
            "Git tag exchange requires a non-shallow bare repository without linked worktrees",
        )?;
        let reference = format!("refs/{}", name.as_str());
        store
            .small(&["check-ref-format", &reference], &[], 0)
            .map_err(|_| invalid("invalid Git lightweight tag name"))?;
        store.sync_writes = true;
        Ok(Self(BarePush { store, reference }))
    }

    pub(crate) fn store(&self) -> &GitStore {
        &self.0.store
    }

    pub(crate) fn require_tip(&self, expected: GitOid) -> Result<()> {
        match self.0.tip()? {
            Some(actual) if actual == expected => Ok(()),
            Some(actual) => Err(crate::repository::Error::StaleGitTip { expected, actual }),
            None => Err(invalid("no such Git tag")),
        }
    }

    pub(crate) fn create(&self, plan: &GitPlan, commit: GitOid) -> Result<()> {
        self.0.require_absent_ref()?;
        plan.write(&self.0.store)?;
        self.0.store.connected(commit)?;
        self.0.update(None, commit)
    }
}

impl BarePush {
    pub(crate) fn open(upstream: &GitUpstream) -> Result<Self> {
        let mut store = upstream.open_bare()?;
        store.require_local_objects()?;
        store.require_absent(
            &["worktrees", "shallow"],
            "Git push requires a non-shallow bare repository without linked worktrees",
        )?;
        store.sync_writes = true;
        Ok(Self {
            store,
            reference: upstream.branch().to_owned(),
        })
    }

    /// Borrow exact objects the receiver already owns. Write only the absent
    /// subset to the isolated scratch store before attaching the alternate.
    /// Publication still checks all recipient slots again after the intent.
    pub(crate) fn verify_native_candidate(
        &self,
        scratch: StagedGit,
        plan: &GitPlan,
        base: GitOid,
        candidate: GitOid,
        create: bool,
    ) -> Result<()> {
        let objects = plan.usable_objects()?;
        let missing = objects.preflight(&self.store)?;
        objects.install_missing(&scratch.store, &missing)?;
        self.store.with_alternate(scratch, |store| {
            if create {
                store.verify_based_on(base, candidate)
            } else {
                store.verify_fast_forward(base, candidate)
            }
        })
    }

    pub(super) fn verify_staged_fast_forward(
        &self,
        scratch: StagedGit,
        expected: GitOid,
        candidate: GitOid,
    ) -> Result<()> {
        self.store.with_alternate(scratch, |store| {
            store.verify_fast_forward(expected, candidate)
        })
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
                &self.reference,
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
        if refname != self.reference.as_bytes() {
            return Ok(None);
        }
        if !symref.is_empty() {
            return Err(invalid(if self.reference.starts_with("refs/tags/") {
                "Git tag exchange refuses a symbolic tag"
            } else {
                "Git push refuses a symbolic branch"
            }));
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
        expected: Option<GitOid>,
        candidate: GitOid,
    ) -> Result<()> {
        self.install_and_update(expected, candidate, |store| plan.write(store))
    }

    pub(super) fn publish_objects(
        &self,
        plan: &PlannedObjects,
        expected: GitOid,
        candidate: GitOid,
    ) -> Result<()> {
        self.install_and_update(Some(expected), candidate, |store| plan.write(store))
    }

    fn install_and_update(
        &self,
        expected: Option<GitOid>,
        candidate: GitOid,
        install: impl FnOnce(&GitStore) -> Result<()>,
    ) -> Result<()> {
        match expected {
            Some(expected) => self.require_tip(expected)?,
            None => self.require_absent_ref()?,
        }
        install(&self.store)?;
        // Confirm dependencies against the actual recipient after installing
        // the plan, not only against the working scratch store.
        self.store.connected(candidate)?;
        self.update(expected, candidate)
    }

    pub(crate) fn require_absent_ref(&self) -> Result<()> {
        let tag = self.reference.starts_with("refs/tags/");
        if self.tip()?.is_some() {
            return Err(invalid(if tag {
                "Git tag already exists; nothing was published"
            } else {
                "Git branch already exists; nothing was published"
            }));
        }
        // for-each-ref can omit a dangling symref. Check its type separately,
        // including again with the named target locked before commit.
        let status = self
            .store
            .command()
            .args([
                "symbolic-ref",
                "--quiet",
                "--no-recurse",
                "--",
                &self.reference,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.code() != Some(1) {
            return Err(invalid(if tag {
                "Git tag is symbolic or its absence could not be verified"
            } else {
                "Git branch is symbolic or its absence could not be verified"
            }));
        }
        Ok(())
    }

    fn update(&self, expected: Option<GitOid>, candidate: GitOid) -> Result<()> {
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
        let mut commit_sent = false;
        let result = (|| -> Result<()> {
            input.write_all(b"start\noption no-deref\n")?;
            if let Some(expected) = expected {
                writeln!(
                    input,
                    "update {} {} {}",
                    self.reference,
                    candidate.hex(),
                    expected.hex()
                )?;
            } else {
                writeln!(input, "create {} {}", self.reference, candidate.hex())?;
            }
            input.write_all(b"prepare\n")?;
            expect_line(&mut output, b"start: ok\n")?;
            expect_line(&mut output, b"prepare: ok\n")?;
            // With the named ref locked, reject symbolic aliases before commit.
            match expected {
                Some(expected) => self.require_tip(expected)?,
                None => self.require_absent_ref()?,
            }
            commit_sent = true;
            input.write_all(b"commit\n")?;
            expect_line(&mut output, b"commit: ok\n")?;
            Ok(())
        })();
        // EOF aborts an explicit transaction that never received commit. Wait
        // for Git to clean up the lock; a lost reply is not a rollback claim.
        drop(input);
        let status = child.0.wait();
        let acknowledged = result.and_then(|()| {
            if !status?.success() || output.read(&mut [0; 1])? != 0 {
                return Err(invalid("Git ref transaction did not acknowledge commit"));
            }
            Ok(())
        });
        acknowledged.map_err(|err| {
            if commit_sent {
                invalid(&format!(
                    "Git publication unconfirmed; inspect the exact target ref before retrying: {err}"
                ))
            } else {
                err
            }
        })
    }
}

/// Read ancestry without installing objects in or writing refs to the peer.
/// A pull can fill in the history of its own earlier verified shallow fetch.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Copy)]
pub(crate) struct GitHistorySource<'a> {
    https: &'a super::GitHttpsOptions,
    snapshot: Option<&'a super::GitSnapshot>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl<'a> GitHistorySource<'a> {
    pub(crate) fn fresh(https: &'a super::GitHttpsOptions) -> Self {
        Self {
            https,
            snapshot: None,
        }
    }

    pub(crate) fn for_observation(
        https: &'a super::GitHttpsOptions,
        snapshot: Option<&'a super::GitSnapshot>,
    ) -> Self {
        Self { https, snapshot }
    }

    pub(crate) fn verify_advance(
        self,
        upstream: &GitUpstream,
        previous: GitOid,
        next: GitOid,
    ) -> Result<()> {
        self.inspect_ancestry(upstream, next, |ancestry| {
            if previous == next || !ancestry.contains(&previous) {
                return Err(invalid(
                    "observed tip is not a proven fast-forward of the branch's Git base",
                ));
            }
            Ok(())
        })
    }

    pub(crate) fn inspect_ancestry<T>(
        self,
        upstream: &GitUpstream,
        next: GitOid,
        evaluate: impl FnOnce(&std::collections::BTreeSet<GitOid>) -> Result<T>,
    ) -> Result<T> {
        self.with_store(upstream, next, |store| {
            let ancestry = store.verified_ancestry(next)?;
            let accepted = evaluate(&ancestry)?;
            // Hashing the parent walk does not check the availability of trees
            // and blobs. Also prove connectivity before exposing the result.
            store.connected(next)?;
            Ok(accepted)
        })
    }

    pub(crate) fn with_store<T>(
        self,
        upstream: &GitUpstream,
        next: GitOid,
        inspect: impl FnOnce(&GitStore) -> Result<T>,
    ) -> Result<T> {
        if let Some(snapshot) = self.snapshot {
            return inspect(snapshot.deepen(upstream, next, self.https)?);
        }
        if upstream.is_https() {
            let staged = StagedGit::fetch(upstream, next, self.https, true)?;
            return inspect(&staged.store);
        }
        if !self.https.is_empty() {
            return Err(invalid(
                "HTTPS options cannot be used with a local Git endpoint",
            ));
        }
        let peer = BarePush::open(upstream)?;
        let actual = peer
            .tip()?
            .ok_or_else(|| invalid("upstream branch is missing"))?;
        if actual != next {
            return Err(crate::repository::Error::StaleGitTip {
                expected: next,
                actual,
            });
        }
        peer.store.with_alternate(StagedGit::init()?, inspect)
    }
}

impl GitStore {
    pub(crate) fn open_connected_export(git_dir: &std::path::Path) -> Result<Self> {
        let store = Self::open_bare(git_dir)?;
        store.require_connected_export_target()?;
        Ok(store)
    }

    fn require_connected_export_target(&self) -> Result<()> {
        self.require_local_objects()?;
        self.require_absent(
            &["worktrees", "shallow"],
            "connected Git export requires a non-shallow bare repository without linked worktrees",
        )
    }

    pub(crate) fn write_connected_export(&self, plan: &GitPlan, commit: GitOid) -> Result<()> {
        let connected = |store: &Self| {
            store.connected(commit).map_err(|_| {
                invalid("connected Git export requires all prior Git history in the target; populate it from a complete Git repository")
            })
        };
        let objects = plan.usable_objects()?;
        let missing = objects.preflight(self)?;
        if !missing.is_empty() {
            let scratch = StagedGit::init()?;
            objects.install_missing(&scratch.store, &missing)?;
            self.with_alternate(scratch, connected)?;
            self.require_connected_export_target()?;
            objects.install_missing(self, &missing)?;
        }
        connected(self)
    }

    /// Consume the private store once it borrows target objects. Callers only
    /// inspect it afterward: Git writers can freshen mtimes in an alternate.
    fn with_alternate<T>(
        &self,
        scratch: StagedGit,
        inspect: impl FnOnce(&GitStore) -> Result<T>,
    ) -> Result<T> {
        let objects = self.git_dir.join("objects");
        let path = objects
            .to_str()
            .filter(|p| !p.contains(['\n', '\r']))
            .ok_or_else(|| invalid("Git object directory cannot be represented as an alternate"))?;
        fs::write(
            scratch.store.git_dir.join("objects/info/alternates"),
            format!("{path}\n"),
        )?;
        inspect(&scratch.store)
    }

    // Inherited Git settings are already isolated. Reject on-disk sharing
    // too, so writes to a separate receiver cannot populate the sender's ODB.
    pub(super) fn require_local_objects(&self) -> Result<()> {
        self.require_absent(
            &["commondir", "objects/info/alternates"],
            "Git publication requires standalone object storage without alternates",
        )?;
        if !fs::symlink_metadata(self.git_dir.join("objects"))?.is_dir() {
            return Err(invalid("Git publication requires a local object directory"));
        }
        Ok(())
    }

    fn require_absent(&self, paths: &[&str], message: &str) -> Result<()> {
        for path in paths {
            match fs::symlink_metadata(self.git_dir.join(path)) {
                Ok(_) => return Err(invalid(message)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    pub(crate) fn verify_fast_forward(&self, expected: GitOid, candidate: GitOid) -> Result<()> {
        if expected == candidate {
            return Err(invalid(
                "Git push requires a distinct fast-forward candidate",
            ));
        }
        self.verify_based_on(expected, candidate)
    }

    pub(crate) fn verify_based_on(&self, expected: GitOid, candidate: GitOid) -> Result<()> {
        self.connected(candidate)?;
        if expected == candidate {
            return Ok(());
        }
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
                "Git candidate is not a proven fast-forward of the expected tip",
            ));
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn verified_ancestry(
        &self,
        tip: GitOid,
    ) -> Result<std::collections::BTreeSet<GitOid>> {
        use super::{
            Budget, Kind, MAX_CLOSURE_BYTES, MAX_OBJECTS, hash_object, header_oid,
            read_object_frame, require_batch_eof,
        };
        use std::collections::BTreeSet;

        // Git's merge-base and rev-list don't rehash the commits they walk.
        // Read only the reachable commit slots and trust a parent edge only
        // after the exact payload has passed collision-detecting SHA-1.
        let (ancestry, status) = self.run_io(
            &["cat-file", "--batch", "--no-use-mailmap"],
            |mut stdin, mut stdout| {
                let mut seen = BTreeSet::from([tip]);
                let mut pending = vec![tip];
                let mut budget = Budget::default();
                while let Some(oid) = pending.pop() {
                    writeln!(stdin, "{}", oid.hex())?;
                    let raw = read_object_frame(
                        &mut stdout,
                        oid,
                        Kind::Commit,
                        MAX_CLOSURE_BYTES - budget.bytes,
                    )?
                    .ok_or_else(|| invalid("upstream Git ancestry has a missing commit"))?;
                    budget.add(raw.len(), Kind::Commit.byte_limit())?;
                    if hash_object(Kind::Commit, &raw)? != oid {
                        return Err(invalid("upstream Git ancestry has a commit hash mismatch"));
                    }
                    // Git follows the contiguous parent headers after tree.
                    // Historical author identities and messages remain opaque.
                    let mut lines = raw.split(|&b| b == b'\n');
                    header_oid(
                        lines
                            .next()
                            .and_then(|line| line.strip_prefix(b"tree "))
                            .ok_or_else(|| invalid("upstream commit lacks its tree header"))?,
                    )?;
                    for bytes in lines.map_while(|line| line.strip_prefix(b"parent ")) {
                        let parent = header_oid(bytes)?;
                        if seen.insert(parent) {
                            if seen.len() > MAX_OBJECTS {
                                return Err(crate::repository::Error::Limit(
                                    "upstream Git ancestry commits",
                                ));
                            }
                            pending.push(parent);
                        }
                    }
                }
                drop(stdin);
                require_batch_eof(&mut stdout)?;
                Ok(seen)
            },
        )?;
        if !status.success() {
            return Err(invalid("Git ancestry read failed"));
        }
        Ok(ancestry)
    }

    pub(crate) fn connected(&self, candidate: GitOid) -> Result<()> {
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

    fn commit(store: &GitStore, parent: Option<GitOid>, message: &str) -> GitOid {
        let tree = parse_oid(&store.small(&["mktree"], &[], 41).unwrap()[..40]).unwrap();
        let parent = parent.map_or_else(String::new, |oid| format!("parent {}\n", oid.hex()));
        let identity = "Author <author@example.test> 1700000000 +0000";
        let data = format!(
            "tree {}\n{parent}author {identity}\ncommitter {identity}\n\n{message}\n",
            tree.hex()
        );
        store.hash(Kind::Commit, data.as_bytes(), true).unwrap()
    }

    #[test]
    fn tag_create_loses_to_a_name_created_after_preflight() {
        let target = StagedGit::init().unwrap();
        let store = &target.store;
        let older = commit(store, None, "already published");
        let candidate = commit(store, Some(older), "later candidate");
        let name = "tags/v1".parse().unwrap();
        let tag = BareTag::open(&store.git_dir, &name).unwrap();
        tag.0.require_absent_ref().unwrap();
        let reference = "refs/tags/v1";
        store
            .small(&["update-ref", reference, &older.hex()], &[], 0)
            .unwrap();
        assert!(tag.0.update(None, candidate).is_err());
        assert_eq!(tag.0.tip().unwrap(), Some(older));
        store
            .small(&["update-ref", "-d", reference, &older.hex()], &[], 0)
            .unwrap();
        store
            .small(&["symbolic-ref", reference, "refs/heads/missing"], &[], 0)
            .unwrap();
        assert!(tag.0.update(None, candidate).is_err());
        assert_eq!(
            store.small(&["symbolic-ref", reference], &[], 128).unwrap(),
            b"refs/heads/missing\n"
        );
    }

    #[test]
    fn ref_update_refuses_a_move_after_preflight() {
        let target = StagedGit::init().unwrap();
        let store = &target.store;
        let old = commit(store, None, "base");
        let candidate = commit(store, Some(old), "candidate");
        let other = commit(store, Some(old), "concurrent update");
        let branch = "refs/heads/main";
        store
            .small(&["update-ref", branch, &old.hex()], &[], 0)
            .unwrap();
        let endpoint = BarePush {
            store: GitStore::open(&store.git_dir).unwrap(),
            reference: branch.to_owned(),
        };
        endpoint.require_tip(old).unwrap();
        store
            .small(&["update-ref", branch, &other.hex(), &old.hex()], &[], 0)
            .unwrap();
        let refused = endpoint.update(Some(old), candidate).unwrap_err();
        assert!(
            refused.to_string().contains("transaction refused"),
            "{refused}"
        );
        assert_eq!(endpoint.tip().unwrap(), Some(other));
        // A failed prepare leaves no lock behind.
        store
            .small(&["update-ref", "-d", branch, &other.hex()], &[], 0)
            .unwrap();
    }

    #[test]
    fn prepared_transaction_does_not_replace_or_follow_a_symbolic_branch() {
        let target = StagedGit::init().unwrap();
        let store = &target.store;
        let old = commit(store, None, "base");
        let candidate = commit(store, Some(old), "candidate");
        store
            .small(&["update-ref", "refs/heads/main", &old.hex()], &[], 0)
            .unwrap();
        let alias = "refs/heads/alias";
        store
            .small(&["symbolic-ref", alias, "refs/heads/main"], &[], 0)
            .unwrap();
        let endpoint = BarePush {
            store: GitStore::open(&store.git_dir).unwrap(),
            reference: alias.to_owned(),
        };
        // Exercise the locked check directly, as if the alias appeared after
        // initial preflight and before update-ref acquired the branch lock.
        let refused = endpoint.update(Some(old), candidate).unwrap_err();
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
