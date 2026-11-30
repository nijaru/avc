//! Move a branch into a newly materialized worktree at a pinned Git fast-forward.
use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitBranchUpdate {
    pub branch: BranchName,
    pub upstream: RefName,
    pub upstream_generation: u64,
    pub previous: Id,
    pub revision: Id,
    pub commit: crate::git::GitOid,
    pub destination: Vec<u8>,
    pub arrival: bool,
    destination_argument: Vec<u8>,
}

pub(super) fn read_update(
    connection: &Connection,
    key: &str,
    arrival: bool,
    branch: &str,
) -> Result<GitBranchUpdate> {
    type Stored = (String, i64, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>);
    let (name, generation, from, to, oid, destination, destination_argument): Stored = connection.query_row(
        "SELECT u.upstream, u.generation, d.after_revision, a.after_revision, r.git_commit, w.project, u.destination_argument
         FROM git_branch_updates u
         JOIN operations d ON d.request_key = u.departure
         JOIN operations a ON a.request_key = u.arrival
         JOIN worktrees w ON w.worktree = a.worktree
         JOIN operations r ON r.ref_name = u.upstream AND r.after_ref_generation = u.generation
         JOIN operations b ON b.ref_name = u.upstream AND b.after_ref_generation = 1 AND b.kind = 'track-git'
         WHERE ((?2 AND u.arrival = ?1) OR (NOT ?2 AND u.departure = ?1))
           AND d.kind = 'git-update-depart' AND a.kind = 'git-update-arrive'
           AND d.branch_name = ?3 AND a.branch_name = ?3 AND d.worktree != a.worktree
           AND d.before_revision = d.after_revision AND a.before_revision = a.after_revision
           AND d.before_root = d.after_root AND a.before_root = a.after_root
           AND w.worktree > 1 AND a.before_generation = 0 AND a.after_generation = 1
           AND d.after_generation = d.before_generation + 1 AND d.after_revision != a.after_revision
           AND r.kind IN ('track-git', 'refresh-git') AND r.after_ref_revision = a.after_revision",
        params![key, arrival, branch],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
    ).optional()?.ok_or_else(|| invalid("invalid paired Git branch update receipt"))?;
    let previous = Id::from_bytes(&from)?;
    let revision = Id::from_bytes(&to)?;
    if previous.kind != crate::REVISION_KIND || revision.kind != crate::REVISION_KIND {
        return Err(invalid("Git branch update requires revision IDs"));
    }
    if [&destination, &destination_argument]
        .into_iter()
        .any(|path| !path.starts_with(b"/") || path.contains(&0) || path.len() > 65536)
    {
        return Err(invalid("invalid Git branch update destination"));
    }
    Ok(GitBranchUpdate {
        branch: branch.parse()?,
        upstream: name.parse()?,
        upstream_generation: u64::try_from(generation)
            .map_err(|_| invalid("invalid Git observation generation"))?,
        previous,
        revision,
        commit: crate::git::GitOid::from_bytes(&oid)?,
        destination,
        arrival,
        destination_argument,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct PreparedUpdate<'a> {
    pub revision: Id,
    from: Selection,
    branch: BranchName,
    upstream: &'a RefName,
    observed: TrackedGit,
    key: &'a str,
    destination_argument: &'a Path,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl<'a> PreparedUpdate<'a> {
    pub(super) fn replay(
        repo: &Repository,
        name: &RefName,
        key: &str,
        destination_argument: &Path,
    ) -> Result<Option<SelectionReceipt>> {
        check_request_key(key)?;
        let Some(prior) = repo.selection_receipt(key)? else {
            return Ok(None);
        };
        if matches!(&prior.operation, Operation::GitBranchUpdate(update)
            if !update.arrival && &update.upstream == name
                && update.destination_argument == destination_argument.as_os_str().as_encoded_bytes())
        {
            Ok(Some(prior))
        } else {
            Err(Error::RequestKeyReuse(key.to_owned()))
        }
    }

    pub(super) fn prepare(
        repo: &Repository,
        upstream: &'a RefName,
        key: &'a str,
        https: &crate::git::GitHttpsOptions,
        destination_argument: &'a Path,
    ) -> Result<Self> {
        let tx = repo.connection.unchecked_transaction()?;
        let from = selection(&tx, repo.worktree)?;
        let branch = branch::attached(&tx, repo.worktree)?
            .ok_or_else(|| invalid("git update requires an attached local branch"))?;
        let observed = references::read_upstream(&tx, upstream)?
            .ok_or_else(|| Error::NotGitUpstream(upstream.clone()))?;
        tx.commit()?;
        let previous = from
            .revision
            .ok_or_else(|| invalid("git update requires an authored revision"))?;
        history::require_clean_selection(&repo.connection, from)?;
        let old = repo.git_origin(previous)?.ok_or_else(|| invalid(
            "git update only advances an imported Git snapshot; replay local commits explicitly",
        ))?;
        let revision = observed.tip.revision;
        let new = repo
            .git_origin(revision)?
            .ok_or_else(|| invalid("upstream tip has no verified Git origin"))?;
        if observed.commit != new.commit {
            return Err(invalid("upstream observation differs from its Git origin"));
        }
        let target = repo.revision(revision)?.root;
        for (origin, root) in [(&old, from.root), (&new, target)] {
            let commit = crate::git::GitCommit::decode(origin.commit, origin.raw_commit.clone())?;
            if commit.tree != origin.tree
                || commit.parents != origin.parents
                || Object::Revision(git_bridge::anchor(&commit, root)).id()? != origin.revision
            {
                return Err(invalid(
                    "Git origin does not match the retained import anchor",
                ));
            }
        }
        repo.load_roots([from.root, target])?;
        if previous == revision {
            return Err(invalid(
                "branch already selects the observed Git snapshot; fetch first to see newer commits",
            ));
        }
        crate::git::verify_upstream_advance(&observed.upstream, old.commit, new.commit, https)?;
        Ok(Self {
            revision,
            from,
            branch,
            upstream,
            observed,
            key,
            destination_argument,
        })
    }

    pub(super) fn finish(
        self,
        repo: &mut Repository,
        worktree: i64,
        initial: Selection,
        destination: &Path,
        primary: &Path,
        database: [u8; 16],
    ) -> Result<SelectionReceipt> {
        let tx = repo
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if selection_receipt(&tx, self.key, repo.worktree)?.is_some() {
            return Err(Error::RequestKeyReuse(self.key.to_owned()));
        }
        let current = selection(&tx, repo.worktree)?;
        if current != self.from {
            return Err(Error::Stale {
                expected: self.from.generation,
                actual: current.generation,
            });
        }
        if references::read_upstream(&tx, self.upstream)?.as_ref() != Some(&self.observed) {
            return Err(invalid(
                "upstream observation changed; inspect the detached output before trying again",
            ));
        }
        if initial.revision != Some(self.revision)
            || initial.generation != 0
            || selection(&tx, worktree)? != initial
            || branch::attached(&tx, worktree)?.is_some()
        {
            return Err(invalid(
                "new worktree changed before the branch could be attached",
            ));
        }
        // Check visibility after waiting for the SQLite writer lock. Never
        // attach a branch to a moved directory or to a link to a different DB.
        let visible = OpenTarget::resolve(destination)?;
        if visible.primary != primary
            || worktree::database_identity(primary)? != database
            || visible.worktree(&tx)? != worktree
            || worktree == repo.worktree
        {
            return Err(invalid(
                "published directory no longer names the created worktree and store",
            ));
        }
        if tx.execute(
            "UPDATE branches SET worktree = ?1 WHERE name = ?2 AND worktree = ?3",
            params![worktree, self.branch.as_str(), repo.worktree],
        )? != 1
        {
            return Err(invalid("source worktree no longer owns the branch"));
        }
        let arrival_key: String = tx.query_row(
            "SELECT 'git-arrive-' || lower(hex(randomblob(16)))",
            [],
            |r| r.get(0),
        )?;
        let mut after = self.from;
        for (owner, before, kind, key) in [
            (repo.worktree, self.from, "git-update-depart", self.key),
            (worktree, initial, "git-update-arrive", arrival_key.as_str()),
        ] {
            let generation =
                i64::try_from(before.generation).map_err(|_| Error::Limit("generation"))?;
            let next = generation
                .checked_add(1)
                .ok_or(Error::Limit("generation exhausted"))?;
            let changed = tx.execute(
                "UPDATE selection SET generation = ?1 WHERE worktree = ?2 AND generation = ?3",
                params![next, owner, generation],
            )?;
            if changed != 1 {
                return Err(invalid("Git branch update selection CAS invariant"));
            }
            let id = before
                .revision
                .ok_or_else(|| invalid("Git branch update lost authored revision"))?
                .to_bytes()?;
            let root = before.root.to_bytes()?;
            tx.execute(
                "INSERT INTO operations (request_key, kind, before_root, after_root, before_generation, after_generation, before_revision, after_revision, worktree, branch_name)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6, ?6, ?7, ?8)",
                params![key, kind, root.as_slice(), generation, next, id.as_slice(), owner, self.branch.as_str()],
            )?;
            if owner == repo.worktree {
                after.generation = next as u64;
            }
        }
        tx.execute(
            "INSERT INTO git_branch_updates (departure, arrival, upstream, generation, destination_argument) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                self.key,
                arrival_key,
                self.upstream.as_str(),
                self.observed.tip.generation as i64,
                self.destination_argument.as_os_str().as_encoded_bytes(),
            ],
        )?;
        let operation =
            Operation::GitBranchUpdate(read_update(&tx, self.key, false, self.branch.as_str())?);
        tx.commit()?;
        Ok(SelectionReceipt {
            request_key: self.key.to_owned(),
            operation,
            before: self.from,
            after,
        })
    }
}
