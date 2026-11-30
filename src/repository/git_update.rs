//! Move a branch into a newly materialized worktree at a pinned Git advance.
use super::*;

// Bounds both the native range walk and the remote ancestry probes.
const MAX_REPLAY: usize = 64;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitUpdateReplay {
    pub base: Id,
    pub onto: Id,
    pub rewrites: Vec<RevisionRewrite>,
}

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
    pub replay: Option<Box<GitUpdateReplay>>,
    destination_argument: Vec<u8>,
}

pub(super) fn read_update(
    connection: &Connection,
    key: &str,
    arrival: bool,
    branch: &str,
) -> Result<GitBranchUpdate> {
    let (name, generation, from, to, observed, oid, destination, destination_argument, replay) = connection.query_row(
        "SELECT u.upstream, u.generation, d.after_revision, a.after_revision, r.after_ref_revision, r.git_commit, w.project, u.destination_argument, u.replay_scope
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
           AND r.kind IN ('track-git', 'refresh-git')",
        params![key, arrival, branch],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, Vec<u8>>(2)?,
            row.get::<_, Vec<u8>>(3)?, row.get::<_, Vec<u8>>(4)?, row.get::<_, Vec<u8>>(5)?,
            row.get::<_, Vec<u8>>(6)?, row.get::<_, Vec<u8>>(7)?, row.get::<_, Option<Vec<u8>>>(8)?)),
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
    let observed = Id::from_bytes(&observed)?;
    let replay = match replay {
        Some(bytes) => {
            if bytes.len() > 110 + 66 * MAX_REPLAY {
                return Err(invalid("Git update replay scope exceeds its limit"));
            }
            let scope = RestackScope::decode(bytes)?;
            let rewrites = scope.rewrites();
            if scope.onto() != observed
                || scope.base() == observed
                || rewrites.last().map(|pair| (pair.before, pair.after))
                    != Some((previous, revision))
                || rewrites.iter().any(|pair| pair.before == pair.after)
            {
                return Err(invalid(
                    "Git update replay scope does not match its receipt",
                ));
            }
            Some(Box::new(GitUpdateReplay {
                base: scope.base(),
                onto: observed,
                rewrites: rewrites.to_vec(),
            }))
        }
        None if observed == revision => None,
        None => return Err(invalid("Git branch update does not match its observation")),
    };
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
        replay,
        destination_argument,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct PreparedUpdate<'a> {
    pub revision: Id,
    pub root: Id,
    pub objects: Vec<(Id, Vec<u8>)>,
    scope: Option<RestackScope>,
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
        rebase: bool,
    ) -> Result<Option<SelectionReceipt>> {
        check_request_key(key)?;
        let Some(prior) = repo.selection_receipt(key)? else {
            return Ok(None);
        };
        if matches!(&prior.operation, Operation::GitBranchUpdate(update)
            if !update.arrival && &update.upstream == name && update.replay.is_some() == rebase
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
        rebase: bool,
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
        let (base, old) = find_base(repo, previous, rebase)?;
        let revision = observed.tip.revision;
        let new = repo
            .git_origin(revision)?
            .ok_or_else(|| invalid("upstream tip has no verified Git origin"))?;
        if observed.commit != new.commit {
            return Err(invalid("upstream observation differs from its Git origin"));
        }
        let base_root = repo.revision(base)?.root;
        let target = repo.revision(revision)?.root;
        let engine = repo.load_roots([base_root, target])?;
        for (origin, root) in [(&old, base_root), (&new, target)] {
            let commit = crate::git::GitCommit::decode(origin.commit, origin.raw_commit.clone())?;
            if commit.tree != origin.tree
                || commit.parents != origin.parents
                || Object::Revision(git_bridge::anchor(&commit, root)).id()? != origin.revision
            {
                return Err(invalid(
                    "Git origin does not match the retained import anchor",
                ));
            }
            crate::git::GitPlan::new().original(&engine, root, &commit)?;
        }
        drop(engine);
        if base == revision {
            return Err(invalid(
                "branch is already based on the observed Git snapshot; fetch first to see newer commits",
            ));
        }
        let local = if rebase {
            let scratch = crate::git::StagedGit::init()?;
            repo.prepare_git_export(&scratch.store, previous)
                .map_err(|error| {
                    invalid(&format!(
                        "cannot verify the local commits' Git projections: {error}"
                    ))
                })?
                .translations
                .into_values()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        crate::git::verify_upstream_advance(
            &observed.upstream,
            old.commit,
            new.commit,
            &local,
            https,
        )?;
        let (revision, root, scope, objects) = if rebase {
            let prepared = repo.prepare_restack(previous, base, revision, true)?;
            (
                prepared.tip,
                prepared.root,
                Some(prepared.scope),
                prepared.objects,
            )
        } else {
            (revision, target, None, Vec::new())
        };
        Ok(Self {
            revision,
            root,
            objects,
            scope,
            from,
            branch,
            upstream,
            observed,
            key,
            destination_argument,
        })
    }

    pub(super) fn load_source(&self, repo: &Repository) -> Result<Engine> {
        if self.objects.is_empty() {
            return repo.load_root(self.root);
        }
        let prepared: BTreeMap<_, _> = self
            .objects
            .iter()
            .map(|(id, bytes)| (*id, bytes))
            .collect();
        let records = collect_closure([self.root], |id| match prepared.get(&id) {
            Some(bytes) => Ok((*bytes).clone()),
            None => repo.read_object(id),
        })?;
        let mut engine = Engine::new();
        engine.import(records, self.root, limits())?;
        Ok(engine)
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
            "INSERT INTO git_branch_updates (departure, arrival, upstream, generation, destination_argument, replay_scope) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                self.key,
                arrival_key,
                self.upstream.as_str(),
                self.observed.tip.generation as i64,
                self.destination_argument.as_os_str().as_encoded_bytes(),
                self.scope.as_ref().map(RestackScope::bytes),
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn find_base(repo: &Repository, head: Id, rebase: bool) -> Result<(Id, GitOrigin)> {
    let mut id = head;
    for _ in 0..=MAX_REPLAY {
        if let Some(origin) = repo.git_origin(id)? {
            if id == head && rebase {
                return Err(invalid("no local commits to replay; omit --rebase"));
            }
            return Ok((id, origin));
        }
        if !rebase {
            return Err(invalid(
                "git update only advances an imported Git snapshot by default; use --rebase to replay local commits",
            ));
        }
        let revision = repo.revision(id)?;
        let [parent] = revision.parents.as_slice() else {
            return Err(invalid(
                "git update --rebase needs a linear range from an imported Git snapshot",
            ));
        };
        id = *parent;
    }
    Err(Error::Limit("git update --rebase local commits (64)"))
}
