//! Move a branch into a newly materialized worktree at a pinned Git advance.
use super::*;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::git::GitHistorySource;

// Bound local workspace replay independently of imported Git successors.
use restack::{MAX_WORKSPACE_REPLAY as MAX_REPLAY, MAX_WORKSPACE_SCOPE as MAX_REPLAY_SCOPE};

/// Reachability of an exact native revision's Git projection at one checked
/// upstream observation. Not proof of native ancestry or a lease on the ref.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GitContainment {
    pub projected: crate::git::GitOid,
    pub observed: RefValue,
    pub tip: crate::git::GitOid,
    pub contained: bool,
}

impl Repository {
    /// Check whether an exact authored revision projects to a commit reachable
    /// from a named upstream's last recorded Git observation. The endpoint
    /// must still serve that exact tip. Neither store's refs or files change.
    pub fn git_contains(
        project: &Path,
        revision: Id,
        upstream: &RefName,
        https: &crate::git::GitHttpsOptions,
    ) -> Result<GitContainment> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if revision.kind != crate::REVISION_KIND {
                return Err(invalid("git contains requires an exact revision ID"));
            }
            let repo = Self::open_for_inspection(project)?;
            // One snapshot reads the immutable binding and current observation;
            // all later checks use those exact IDs, not another name lookup.
            let observed = references::read_upstream(&repo.connection, upstream)?
                .ok_or_else(|| Error::NotGitUpstream(upstream.clone()))?;
            checked_observation(&repo, &observed)?;
            let scratch = crate::git::StagedGit::init()?;
            let projected = repo.git_projection(&scratch.store, revision)?.commit;
            drop(scratch);
            drop(repo);
            let contained = GitHistorySource::fresh(https).inspect_ancestry(
                &observed.upstream,
                observed.commit,
                |ancestry| Ok(ancestry.contains(&projected)),
            )?;
            Ok(GitContainment {
                projected,
                observed: observed.tip,
                tip: observed.commit,
                contained,
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, revision, upstream, https);
            Err(invalid("git contains requires Linux or macOS"))
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitUpdateMode<'a> {
    Advance,
    Rebase,
    Merge { author: &'a str, message: &'a str },
    MergeRebase { author: &'a str, message: &'a str },
}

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
    pub merge_parent: Option<Id>,
    destination_argument: Vec<u8>,
}

pub(super) fn read_update(
    connection: &Connection,
    key: &str,
    arrival: bool,
    branch: &str,
) -> Result<GitBranchUpdate> {
    let (name, generation, from, to, observed, oid, destination, destination_argument, replay, merged, root) = connection.query_row(
        "SELECT u.upstream, u.generation, d.after_revision, a.after_revision, r.after_ref_revision, r.git_commit, w.project, u.destination_argument, u.replay_scope, u.merged, a.after_root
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
            row.get::<_, Vec<u8>>(6)?, row.get::<_, Vec<u8>>(7)?, row.get::<_, Option<Vec<u8>>>(8)?,
            row.get::<_, bool>(9)?, row.get::<_, Vec<u8>>(10)?)),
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
    let commit = crate::git::GitOid::from_bytes(&oid)?;
    let (replay, merge_parent) = match (replay, merged) {
        (Some(bytes), merged) => {
            if bytes.len() > MAX_REPLAY_SCOPE {
                return Err(invalid("Git update replay scope exceeds its limit"));
            }
            let scope = RestackScope::decode(bytes)?;
            let rewrites = scope.rewrites();
            if scope.base() == observed
                || rewrites.last().map(|pair| (pair.before, pair.after))
                    != Some((previous, revision))
                || rewrites.iter().any(|pair| pair.before == pair.after)
            {
                return Err(invalid(
                    "Git update replay scope does not match its receipt",
                ));
            }
            if merged {
                let integrated = history::read_revision(connection, scope.onto())?;
                let incoming = history::read_revision(connection, observed)?;
                if integrated.parents != [scope.base(), observed]
                    || integrated.root != incoming.root
                    || !incoming.parents.is_empty()
                {
                    return Err(invalid(
                        "Git update merge-and-replay does not match its receipt",
                    ));
                }
            } else if scope.onto() != observed {
                verify_linked_corridor(connection, scope.base(), scope.onto(), observed, commit)?;
            }
            restack::verify_replay_lineage(connection, &scope, Id::from_bytes(&root)?)?;
            (
                Some(Box::new(GitUpdateReplay {
                    base: scope.base(),
                    onto: scope.onto(),
                    rewrites: rewrites.to_vec(),
                })),
                merged.then_some(observed),
            )
        }
        (None, true) => {
            let integrated = history::read_revision(connection, revision)?;
            let incoming = history::read_revision(connection, observed)?;
            if previous == observed
                || integrated.parents != [previous, observed]
                || integrated.root != incoming.root
                || integrated.root != Id::from_bytes(&root)?
                || !incoming.parents.is_empty()
            {
                return Err(invalid("Git update merge does not match its receipt"));
            }
            (None, Some(observed))
        }
        (None, false) => {
            if observed != revision {
                let imported_root =
                    verify_linked_corridor(connection, previous, revision, observed, commit)?;
                if imported_root != Id::from_bytes(&root)? {
                    return Err(invalid("Git branch update does not match its observation"));
                }
            }
            (None, None)
        }
    };
    Ok(GitBranchUpdate {
        branch: branch.parse()?,
        upstream: name.parse()?,
        upstream_generation: u64::try_from(generation)
            .map_err(|_| invalid("invalid Git observation generation"))?,
        previous,
        revision,
        commit,
        destination,
        arrival,
        replay,
        merge_parent,
        destination_argument,
    })
}

// A linked receipt records the exact native endpoints and observation. The
// original admission checked the Git projection of `base`; offline recovery
// authenticates the retained corridor, not the remote or a later observation.
fn verify_linked_corridor(
    connection: &Connection,
    base: Id,
    onto: Id,
    observed: Id,
    commit: crate::git::GitOid,
) -> Result<Id> {
    let mismatch = || invalid("Git branch update does not match its observation");
    let claims = OriginScope::load(connection)?;
    let read = |id| checked_origin(connection, id, claims.as_ref())?.ok_or_else(mismatch);
    let (anchor, original) = read(observed)?;
    if !anchor.parents.is_empty() || original.oid != commit {
        return Err(mismatch());
    }
    let base_oid = verify_corridor(base, onto, &anchor, &original, read, mismatch)?;
    if let Some((_, parent)) = checked_origin(connection, base, claims.as_ref())?
        && parent.oid != base_oid
    {
        return Err(mismatch());
    }
    Ok(anchor.root)
}

/// How a replay builds on the observed Git snapshot rather than using it directly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitReplayBase {
    Corridor(crate::git::GitOid),
    Integration,
}

impl GitReplayBase {
    pub(super) fn decode(raw: &[u8]) -> Result<Self> {
        if raw == [2] {
            Ok(Self::Integration)
        } else {
            Ok(Self::Corridor(crate::git::GitOid::from_bytes(raw)?))
        }
    }

    pub(super) fn encode(self) -> Vec<u8> {
        match self {
            Self::Corridor(oid) => oid.to_bytes().to_vec(),
            Self::Integration => vec![2],
        }
    }
}

/// Verify how the replay landed on the pinned snapshot. Preparation checked
/// the Git ancestry and projection; recovery checks the retained witnesses.
pub(super) fn verify_replay_observation(
    connection: &Connection,
    base: Id,
    onto: Id,
    pinned: Id,
    git_base: Option<GitReplayBase>,
) -> Result<()> {
    let mismatch = || invalid("workspace replay does not match its Git observation");
    let Some(git_base) = git_base else {
        return if onto == pinned {
            Ok(())
        } else {
            Err(mismatch())
        };
    };
    if onto == pinned {
        return Err(mismatch());
    }
    let claims = OriginScope::load(connection)?;
    let read = |id| checked_origin(connection, id, claims.as_ref())?.ok_or_else(mismatch);
    let (observed, original) = read(pinned)?;
    if !observed.parents.is_empty() {
        return Err(mismatch());
    }
    let GitReplayBase::Corridor(base_oid) = git_base else {
        let integration = history::read_revision(connection, onto)?;
        let shared = history::read_revision(connection, base)?;
        return if shared.git_origin.is_none()
            && integration.git_origin.is_none()
            && integration.parents == [base, pinned]
            && integration.root == observed.root
        {
            Ok(())
        } else {
            Err(mismatch())
        };
    };
    if verify_corridor(base, onto, &observed, &original, read, mismatch)? != base_oid {
        return Err(mismatch());
    }
    Ok(())
}

fn checked_origin(
    connection: &Connection,
    id: Id,
    scope: Option<&OriginScope>,
) -> Result<Option<(Revision, crate::git::GitCommit)>> {
    let revision = history::read_revision(connection, id)?;
    let Some(origin) = git_bridge::read_origin(connection, id, &revision, scope)? else {
        return Ok(None);
    };
    let original = crate::git::GitCommit::decode(origin.commit, origin.raw_commit)?;
    if original.tree != origin.tree || original.parents != origin.parents {
        return Err(invalid(
            "retained Git origin differs from its original commit",
        ));
    }
    git_bridge::verify_imported_revision(id, &revision, &original)?;
    Ok(Some((revision, original)))
}

fn verify_corridor(
    base: Id,
    onto: Id,
    observed: &Revision,
    original: &crate::git::GitCommit,
    read: impl Fn(Id) -> Result<(Revision, crate::git::GitCommit)>,
    mismatch: impl Fn() -> Error,
) -> Result<crate::git::GitOid> {
    let mut expected = original.oid;
    let mut cursor = onto;
    let mut bytes = crate::git::MAX_LINEAR_COMMIT_BYTES;
    for index in 0..crate::git::MAX_LINEAR_SUCCESSORS {
        let (revision, commit) = read(cursor)?;
        bytes = bytes
            .checked_sub(commit.raw.len() as u64)
            .ok_or_else(&mismatch)?;
        if expected != commit.oid
            || (index == 0 && (*original != commit || observed.root != revision.root))
        {
            return Err(mismatch());
        }
        let ([parent], [parent_oid]) = (revision.parents.as_slice(), commit.parents.as_slice())
        else {
            return Err(mismatch());
        };
        if *parent == base {
            return Ok(*parent_oid);
        }
        cursor = *parent;
        expected = *parent_oid;
    }
    Err(mismatch())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct PreparedUpdate<'a> {
    pub revision: Id,
    pub root: Id,
    objects: StagedObjects,
    origins: Option<git_bridge::StagedOrigins>,
    scope: Option<RestackScope>,
    merged: bool,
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
        mode: GitUpdateMode<'_>,
    ) -> Result<Option<SelectionReceipt>> {
        check_request_key(key)?;
        let Some(prior) = repo.selection_receipt(key)? else {
            return Ok(None);
        };
        let reuse = || Error::RequestKeyReuse(key.to_owned());
        let Operation::GitBranchUpdate(update) = &prior.operation else {
            return Err(reuse());
        };
        if update.arrival
            || &update.upstream != name
            || update.destination_argument != destination_argument.as_os_str().as_encoded_bytes()
        {
            return Err(reuse());
        }
        let same_mode = match (mode, update.replay.as_deref(), update.merge_parent) {
            (GitUpdateMode::Advance, None, None) | (GitUpdateMode::Rebase, Some(_), None) => true,
            (GitUpdateMode::Merge { author, message }, None, Some(_)) => {
                let revision = repo.revision(update.revision)?;
                revision.author == author && revision.message == message
            }
            (GitUpdateMode::MergeRebase { author, message }, Some(replay), Some(_)) => {
                let merge = repo.revision(replay.onto)?;
                merge.author == author && merge.message == message
            }
            _ => false,
        };
        if !same_mode {
            return Err(reuse());
        }
        Ok(Some(prior))
    }

    pub(super) fn prepare(
        repo: &Repository,
        upstream: &'a RefName,
        key: &'a str,
        https: &crate::git::GitHttpsOptions,
        destination_argument: &'a Path,
        mode: GitUpdateMode<'_>,
    ) -> Result<Self> {
        let (from, branch, observed) = read_basis(repo, upstream)?;
        let previous = from
            .revision
            .ok_or_else(|| invalid("git update requires an authored revision"))?;
        let source = GitHistorySource::fresh(https);
        let (revision, root, scope, objects, origins) = match mode {
            GitUpdateMode::Merge { author, message } => {
                let PreparedIntegration { object, root } =
                    prepare_merge(repo, from, &observed, source, author, message)?;
                let mut objects = StagedObjects::default();
                objects.stage(&repo.connection, object.0, &object.1)?;
                (object.0, root, None, objects, None)
            }
            GitUpdateMode::MergeRebase { author, message } => {
                let prepared =
                    prepare_mixed_update(repo, from, previous, &observed, source, author, message)?;
                (
                    prepared.tip,
                    prepared.root,
                    Some(prepared.scope),
                    prepared.objects,
                    None,
                )
            }
            GitUpdateMode::Rebase => {
                let PreparedReplayHere {
                    replay, origins, ..
                } = prepare_rebase_here(repo, previous, &observed, source)?;
                (
                    replay.tip,
                    replay.root,
                    Some(replay.scope),
                    replay.objects,
                    origins,
                )
            }
            GitUpdateMode::Advance => {
                let AdvanceHere { revision, root, objects, origins } =
                    prepare_advance_here(repo, previous, &observed, source)?.ok_or_else(|| {
                        invalid("branch is already based on the observed Git snapshot; fetch first to see newer commits")
                    })?;
                (revision, root, None, objects, origins)
            }
        };
        Ok(Self {
            revision,
            root,
            objects,
            origins,
            scope,
            merged: matches!(
                mode,
                GitUpdateMode::Merge { .. } | GitUpdateMode::MergeRebase { .. }
            ),
            from,
            branch,
            upstream,
            observed,
            key,
            destination_argument,
        })
    }

    pub(super) fn restore_source_at(
        &self,
        repo: &Repository,
        parent: &File,
        name: &std::ffi::OsStr,
    ) -> Result<()> {
        if self.objects.ids().next().is_none() {
            return retained_materialize::restore_retained_at(repo, self.root, parent, name);
        }
        retained_materialize::restore_staged_at(repo, self.root, &self.objects, parent, name)
    }

    pub(super) fn install_objects(&mut self, tx: &Connection) -> Result<()> {
        install_continuation(tx, &mut self.objects, &mut self.origins)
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
        branch_switch::require_no_pending(&tx, Some(repo.worktree))?;
        branch_switch::require_no_pending(&tx, Some(worktree))?;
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
            "INSERT INTO git_branch_updates (departure, arrival, upstream, generation, destination_argument, replay_scope, merged) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                self.key,
                arrival_key,
                self.upstream.as_str(),
                self.observed.tip.generation as i64,
                self.destination_argument.as_os_str().as_encoded_bytes(),
                self.scope.as_ref().map(RestackScope::bytes),
                self.merged,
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
pub(super) fn read_basis(
    repo: &Repository,
    upstream: &RefName,
) -> Result<(Selection, BranchName, TrackedGit)> {
    let tx = repo.connection.unchecked_transaction()?;
    branch_switch::require_no_draft(&tx, repo.worktree)?;
    let from = selection(&tx, repo.worktree)?;
    let branch = branch::attached(&tx, repo.worktree)?
        .ok_or_else(|| invalid("git update requires an attached local branch"))?;
    let observed = references::read_upstream(&tx, upstream)?
        .ok_or_else(|| Error::NotGitUpstream(upstream.clone()))?;
    tx.commit()?;
    history::require_clean_selection(&repo.connection, from)?;
    Ok((from, branch, observed))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct AdvanceHere {
    pub revision: Id,
    pub root: Id,
    objects: StagedObjects,
    origins: Option<git_bridge::StagedOrigins>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl AdvanceHere {
    pub(super) fn install(mut self, tx: &Connection) -> Result<()> {
        install_continuation(tx, &mut self.objects, &mut self.origins)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn prepare_advance_here(
    repo: &Repository,
    previous: Id,
    observed: &TrackedGit,
    source: GitHistorySource<'_>,
) -> Result<Option<AdvanceHere>> {
    let before = repo.revision(previous)?;
    if before.git_origin.is_some()
        && repo
            .git_origin(previous)?
            .is_some_and(|origin| origin.commit == observed.commit)
    {
        // The same original commit may have distinct native IDs as an anchor
        // and a sealed continuation. Verify both source and parent custody.
        checked_observation(repo, observed)?;
        repo.verify_authored_history(previous)?;
        return Ok(None);
    }
    // Keep the existing snapshot-only fast-forward for zero-parent anchors.
    if before.git_origin.is_some() && before.parents.is_empty() {
        let (revision, root) = prepare_snapshot_advance(repo, previous, observed, source)?;
        return Ok(Some(AdvanceHere {
            revision,
            root,
            objects: StagedObjects::default(),
            origins: None,
        }));
    }
    let (root, original) = checked_observation(repo, observed)?;
    source.with_store(&observed.upstream, observed.commit, |store| {
        // Never infer the projection from a trailer, cache, or branch mapping.
        let base = repo.git_projection(store, previous)?.commit;
        if base == original.oid {
            return Ok(None);
        }
        stage_continuation(repo, store, previous, base, original, root).map(Some)
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn checked_observation(
    repo: &Repository,
    observed: &TrackedGit,
) -> Result<(Id, crate::git::GitCommit)> {
    let pinned = observed.tip.revision;
    let tip = repo.revision(pinned)?;
    let origin = repo
        .git_origin(pinned)?
        .ok_or_else(|| invalid("upstream tip has no verified Git origin"))?;
    let original = crate::git::GitCommit::decode(observed.commit, origin.raw_commit)?;
    if origin.commit != observed.commit
        || origin.tree != original.tree
        || origin.parents != original.parents
        || !tip.parents.is_empty()
    {
        return Err(invalid("upstream observation differs from its Git anchor"));
    }
    git_bridge::verify_imported_revision(pinned, &tip, &original)?;
    let tree = with_verified_source_objects(repo, tip.root, |load| {
        crate::git::GitTreeHasher::new().verified_tree(load, tip.root, false)
    })?;
    if tree != original.tree {
        return Err(invalid(
            "upstream observation source differs from its original Git tree",
        ));
    }

    Ok((tip.root, original))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn stage_continuation(
    repo: &Repository,
    store: &crate::git::GitStore,
    parent: Id,
    base: crate::git::GitOid,
    original: crate::git::GitCommit,
    root: Id,
) -> Result<AdvanceHere> {
    let mut staging = Continuation {
        repo,
        parent,
        objects: StagedObjects::default(),
        origins: git_bridge::OriginSpool::default(),
        seen: BTreeSet::new(),
    };
    store.import_linear(base, &original, root, &mut staging)?;
    Ok(AdvanceHere {
        revision: staging.parent,
        root,
        objects: staging.objects,
        origins: staging.origins.finish()?,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Continuation<'a> {
    repo: &'a Repository,
    parent: Id,
    objects: StagedObjects,
    origins: git_bridge::OriginSpool,
    seen: BTreeSet<Id>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Continuation<'_> {
    fn stage_object(&mut self, id: Id, object: &Object) -> Result<()> {
        // Count all exact native candidates, not just currently missing rows.
        if self.seen.insert(id) && self.seen.len() > MAX_OBJECTS {
            return Err(Error::Limit("linear Git update objects"));
        }
        self.objects.stage_object(&self.repo.connection, id, object)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl crate::git::LinearSink for Continuation<'_> {
    fn stage(
        &mut self,
        commit: crate::git::GitCommit,
        root: Id,
        source: Option<&Engine>,
    ) -> Result<()> {
        if let Some(source) = source {
            for (id, object) in source.objects() {
                self.stage_object(id, object)?;
            }
        }
        let object = Object::Revision(git_bridge::imported_revision(
            &commit,
            root,
            Some(self.parent),
        ));
        let id = object.id()?;
        self.stage_object(id, &object)?;
        self.origins.add(id, commit.oid, &commit.raw)?;
        self.parent = id;
        Ok(())
    }

    fn blob(&mut self, id: Id) -> Result<Vec<u8>> {
        match self.objects.read(id)? {
            Some(bytes) => Ok(bytes),
            None => self.repo.read_object(id),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn install_continuation(
    tx: &Connection,
    objects: &mut StagedObjects,
    origins: &mut Option<git_bridge::StagedOrigins>,
) -> Result<()> {
    let missing = origins
        .as_mut()
        .map(|origins| origins.missing(tx))
        .transpose()?;
    objects.install(tx)?;
    if let (Some(origins), Some(missing)) = (origins, missing) {
        origins.install(tx, missing)?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct PreparedReplayHere {
    pub replay: restack::PreparedRestack,
    pub origins: Option<git_bridge::StagedOrigins>,
    pub git_base: Option<GitReplayBase>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl PreparedReplayHere {
    fn qualify(
        repo: &Repository,
        store: &crate::git::GitStore,
        mut replay: restack::PreparedRestack,
        mut origins: Option<git_bridge::StagedOrigins>,
        git_base: Option<GitReplayBase>,
    ) -> Result<Self> {
        repo.qualify_git_replay(store, replay.tip, &mut replay.objects, &mut origins)?;
        Ok(Self {
            replay,
            origins,
            git_base,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct PreparedReplayCheckpoint {
    pub checkpoint: restack::ReplayCheckpoint,
    pub candidate: Id,
    pub objects: StagedObjects,
    pub origins: Option<git_bridge::StagedOrigins>,
    pub git_base: Option<GitReplayBase>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl PreparedReplayCheckpoint {
    pub(super) fn qualify(
        mut self,
        repo: &Repository,
        store: &crate::git::GitStore,
    ) -> Result<Self> {
        let tip = self
            .checkpoint
            .prefix
            .last()
            .map_or(self.checkpoint.onto, |pair| pair.after);
        repo.qualify_git_replay(store, tip, &mut self.objects, &mut self.origins)?;
        Ok(self)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn prepare_rebase_here(
    repo: &Repository,
    previous: Id,
    observed: &TrackedGit,
    source: GitHistorySource<'_>,
) -> Result<PreparedReplayHere> {
    with_projected_replay_base(repo, previous, observed, source, |store, shared| {
        shared.require_divergence(previous)?;
        replay_here(repo, previous, observed, store, shared)
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) enum GitPullUpdate {
    Advance(AdvanceHere),
    Replay(PreparedReplayHere),
    Merge(PreparedIntegration),
    Checkpoint(PreparedReplayCheckpoint),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn prepare_pull_replay_here(
    repo: &Repository,
    previous: Id,
    observed: &TrackedGit,
    source: GitHistorySource<'_>,
    save_conflicts: bool,
) -> Result<Option<GitPullUpdate>> {
    let head = repo.revision(previous)?;
    if head.git_origin.is_some() && head.parents.is_empty() {
        return Ok(
            prepare_advance_here(repo, previous, observed, source)?.map(GitPullUpdate::Advance)
        );
    }
    with_projected_replay_base(repo, previous, observed, source, |store, shared| {
        if shared.projected == observed.commit {
            // No unpublished revision needs to be replayed on an older tip.
            return Ok(None);
        }
        if shared.base == previous {
            return stage_continuation(
                repo,
                store,
                previous,
                shared.projected,
                shared.original,
                shared.root,
            )
            .map(GitPullUpdate::Advance)
            .map(Some);
        }
        if save_conflicts {
            let base = shared.base;
            shared
                .stage(repo, store, observed)?
                .plan_with_conflicts(repo, store, previous, base)
                .map(Some)
        } else {
            replay_here(repo, previous, observed, store, shared)
                .map(GitPullUpdate::Replay)
                .map(Some)
        }
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn replay_here(
    repo: &Repository,
    previous: Id,
    observed: &TrackedGit,
    store: &crate::git::GitStore,
    shared: ProjectedReplayBase,
) -> Result<PreparedReplayHere> {
    let base = shared.base;
    let ReplayStart {
        onto,
        objects,
        origins,
        git_base,
    } = shared.stage(repo, store, observed)?;
    let replay = repo.prepare_git_restack_with(previous, base, onto, objects)?;
    PreparedReplayHere::qualify(repo, store, replay, origins, git_base)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn with_replay_base<T>(
    repo: &Repository,
    previous: Id,
    observed: &TrackedGit,
    https: &crate::git::GitHttpsOptions,
    run: impl FnOnce(
        &crate::git::GitStore,
        Id,
        Id,
        StagedObjects,
        Option<git_bridge::StagedOrigins>,
        Option<GitReplayBase>,
    ) -> Result<T>,
) -> Result<T> {
    with_projected_replay_base(
        repo,
        previous,
        observed,
        GitHistorySource::fresh(https),
        |store, shared| {
            shared.require_divergence(previous)?;
            let base = shared.base;
            let start = shared.stage(repo, store, observed)?;
            run(
                store,
                base,
                start.onto,
                start.objects,
                start.origins,
                start.git_base,
            )
        },
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct ReplayStart {
    onto: Id,
    objects: StagedObjects,
    origins: Option<git_bridge::StagedOrigins>,
    git_base: Option<GitReplayBase>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ReplayStart {
    fn plan_with_conflicts(
        self,
        repo: &Repository,
        store: &crate::git::GitStore,
        head: Id,
        base: Id,
    ) -> Result<GitPullUpdate> {
        let Self {
            onto,
            objects,
            origins,
            git_base,
        } = self;
        match repo.prepare_replay_until_conflict(head, base, onto, objects, None)? {
            restack::ReplayProgress::Complete(replay) => {
                PreparedReplayHere::qualify(repo, store, replay, origins, git_base)
                    .map(GitPullUpdate::Replay)
            }
            restack::ReplayProgress::Blocked {
                checkpoint,
                candidate,
                objects,
            } => PreparedReplayCheckpoint {
                checkpoint,
                candidate,
                objects,
                origins,
                git_base,
            }
            .qualify(repo, store)
            .map(GitPullUpdate::Checkpoint),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct ProjectedReplayBase {
    base: Id,
    projected: crate::git::GitOid,
    anchor: bool,
    root: Id,
    original: crate::git::GitCommit,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ProjectedReplayBase {
    fn require_divergence(&self, previous: Id) -> Result<()> {
        if self.base == previous {
            return Err(invalid(
                "upstream already contains the branch head; omit --rebase",
            ));
        }
        if self.projected == self.original.oid {
            return Err(invalid(
                "upstream already matches the shared base; push or fetch a newer tip",
            ));
        }
        Ok(())
    }

    fn stage(
        self,
        repo: &Repository,
        store: &crate::git::GitStore,
        observed: &TrackedGit,
    ) -> Result<ReplayStart> {
        store.connected(observed.commit)?;
        if self.anchor {
            // Keep snapshot-only replay above an imported anchor, including
            // Git merges whose full source history AVC does not own.
            return Ok(ReplayStart {
                onto: observed.tip.revision,
                objects: StagedObjects::default(),
                origins: None,
                git_base: None,
            });
        }
        let continuation = stage_continuation(
            repo,
            store,
            self.base,
            self.projected,
            self.original,
            self.root,
        )?;
        Ok(ReplayStart {
            onto: continuation.revision,
            objects: continuation.objects,
            origins: continuation.origins,
            git_base: Some(GitReplayBase::Corridor(self.projected)),
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn with_projected_replay_base<T>(
    repo: &Repository,
    previous: Id,
    observed: &TrackedGit,
    source: GitHistorySource<'_>,
    run: impl FnOnce(&crate::git::GitStore, ProjectedReplayBase) -> Result<T>,
) -> Result<T> {
    let (root, original) = checked_observation(repo, observed)?;
    source.with_store(&observed.upstream, observed.commit, |store| {
        let projection = repo.git_projection(store, previous)?;
        let (base, projected, anchor) = if projection.commit == original.oid {
            // The exact projection already equals the pinned, checked tip.
            (previous, projection.commit, false)
        } else {
            let ancestry = store.verified_ancestry(observed.commit)?;
            shared_replay_base(repo, previous, &projection.translations, &ancestry)?
        };
        run(
            store,
            ProjectedReplayBase {
                base,
                projected,
                anchor,
                root,
                original,
            },
        )
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn shared_replay_base(
    repo: &Repository,
    mut id: Id,
    translations: &BTreeMap<Id, crate::git::GitOid>,
    ancestry: &BTreeSet<crate::git::GitOid>,
) -> Result<(Id, crate::git::GitOid, bool)> {
    for _ in 0..=MAX_REPLAY {
        let revision = repo.revision(id)?;
        let projection = if revision.git_origin.is_some() {
            repo.git_origin(id)?
                .ok_or_else(|| invalid("missing required Git origin"))?
                .commit
        } else {
            translations
                .get(&id)
                .copied()
                .ok_or_else(|| invalid("missing verified Git projection"))?
        };
        if ancestry.contains(&projection) {
            return Ok((
                id,
                projection,
                revision.git_origin.is_some() && revision.parents.is_empty(),
            ));
        }
        let [parent] = revision.parents.as_slice() else {
            return Err(invalid(
                "observed tip is not a proven fast-forward of a shared Git base",
            ));
        };
        if revision.git_origin.is_some() {
            return Err(invalid(
                "observed Git history does not retain the branch's imported continuation",
            ));
        }
        id = *parent;
    }
    Err(Error::Limit("git update unpublished commits (64)"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn prepare_snapshot_advance(
    repo: &Repository,
    previous: Id,
    observed: &TrackedGit,
    source: GitHistorySource<'_>,
) -> Result<(Id, Id)> {
    let old = repo
        .git_origin(previous)?
        .ok_or_else(|| invalid("branch head has no verified Git origin"))?;
    let revision = observed.tip.revision;
    let new = repo
        .git_origin(revision)?
        .ok_or_else(|| invalid("upstream tip has no verified Git origin"))?;
    if observed.commit != new.commit {
        return Err(invalid("upstream observation differs from its Git origin"));
    }
    let base_root = repo.revision(previous)?.root;
    let target = repo.revision(revision)?.root;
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
        with_verified_source_objects(repo, root, |mut load| {
            crate::git::GitPlan::source_projection().plan_original_loaded(&mut load, root, &commit)
        })?;
    }
    source.verify_advance(&observed.upstream, old.commit, new.commit)?;
    Ok((revision, target))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn with_verified_source_objects<T>(
    repo: &Repository,
    root: Id,
    check: impl FnOnce(&mut dyn FnMut(Id) -> Result<Object>) -> Result<T>,
) -> Result<T> {
    use crate::engine::{DecodedObject, verify_graph_records};

    repo.ensure_idle()?;
    let tx = repo.connection.unchecked_transaction()?;
    let checked = {
        let mut row = tx.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        verify_graph_records([root], limits(), MAX_OBJECT_BYTES, |id| {
            read_graph_record(&mut row, id)
        })?;
        // The same snapshot supplies exact objects to the Git proof without
        // loading unrelated bodies into a buffered Engine.
        let mut load = |id| {
            query_payload(&mut row, id, |raw| {
                Ok(DecodedObject::decode(id, raw)?.into_object())
            })?
            .ok_or(Error::MissingObject(id))
        };
        check(&mut load)?
    };
    tx.commit()?;
    Ok(checked)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct PreparedIntegration {
    pub object: (Id, Vec<u8>),
    pub root: Id,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn prepare_merge(
    repo: &Repository,
    from: Selection,
    observed: &TrackedGit,
    source: GitHistorySource<'_>,
    author: &str,
    message: &str,
) -> Result<PreparedIntegration> {
    let previous = merge_head(from)?;
    if is_snapshot_anchor(repo, previous)? {
        return Err(invalid("head is an imported Git snapshot; omit --merge"));
    }
    plan_integration(repo, from, observed, source, author, message, false)?.ok_or_else(|| {
        invalid("upstream already matches the branch head; fetch first to see newer commits")
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn prepare_pull_merge(
    repo: &Repository,
    from: Selection,
    observed: &TrackedGit,
    source: GitHistorySource<'_>,
    author: &str,
    message: &str,
) -> Result<Option<GitPullUpdate>> {
    history::validate_authoring(author, message)?;
    crate::git::validate_commit_metadata(author, message)?;
    let previous = merge_head(from)?;
    if is_snapshot_anchor(repo, previous)? {
        return Ok(
            prepare_advance_here(repo, previous, observed, source)?.map(GitPullUpdate::Advance)
        );
    }
    Ok(
        plan_integration(repo, from, observed, source, author, message, true)?
            .map(GitPullUpdate::Merge),
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn merge_head(from: Selection) -> Result<Id> {
    from.revision
        .ok_or_else(|| invalid("git update requires an authored revision"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_snapshot_anchor(repo: &Repository, previous: Id) -> Result<bool> {
    let before = repo.revision(previous)?;
    Ok(before.git_origin.is_some() && before.parents.is_empty())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn plan_integration(
    repo: &Repository,
    from: Selection,
    observed: &TrackedGit,
    source: GitHistorySource<'_>,
    author: &str,
    message: &str,
    allow_contained: bool,
) -> Result<Option<PreparedIntegration>> {
    let ((revision, bytes), root) = prepare_integration(repo, from, observed, author, message)?;
    // Preflight the actual merge, including both histories and the new
    // metadata, without writing Git objects or updating export mappings.
    let scratch = crate::git::StagedGit::init()?;
    let mut previous_projection = None;
    let projected = repo.qualify_git_projection(
        &scratch.store,
        revision,
        |id| {
            if id == revision {
                Ok(bytes.clone())
            } else {
                repo.read_object(id)
            }
        },
        |parents| {
            let [old, incoming] = parents else {
                return Err(invalid("Git integration requires two projected parents"));
            };
            if *incoming != observed.commit {
                return Err(invalid(
                    "Git integration projection does not match the observed tip",
                ));
            }
            previous_projection = Some(*old);
            Ok(old != incoming)
        },
    )?;
    if projected.is_none() {
        return Ok(None);
    }
    drop(projected);
    let old = previous_projection.ok_or_else(|| invalid("missing Git integration projection"))?;
    let contains_head =
        source.inspect_ancestry(&observed.upstream, observed.commit, |ancestry| {
            Ok(ancestry.contains(&old))
        })?;
    if !contains_head {
        // Check only exact owning reachability, never tree equality or a
        // presumed relationship to opaque parents. Both closures and Git
        // origins have already passed the candidate projection checks.
        if allow_contained
            && repo
                .verify_graph(
                    [merge_head(from)?],
                    Limits {
                        bytes: usize::MAX,
                        ..limits()
                    },
                    |_| Ok(None),
                )?
                .contains(&observed.tip.revision)
        {
            return Ok(None);
        }
        return Err(invalid(
            "observed tip is not a proven fast-forward of the branch's Git base",
        ));
    }
    Ok(Some(PreparedIntegration {
        object: (revision, bytes),
        root,
    }))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn prepare_integration(
    repo: &Repository,
    from: Selection,
    observed: &TrackedGit,
    author: &str,
    message: &str,
) -> Result<((Id, Vec<u8>), Id)> {
    let incoming = observed.tip.revision;
    let origin = repo
        .git_origin(incoming)?
        .ok_or_else(|| invalid("upstream tip has no verified Git origin"))?;
    if observed.commit != origin.commit {
        return Err(invalid("upstream observation differs from its Git origin"));
    }
    history::validate_authoring(author, message)?;
    let root = repo.revision(incoming)?.root;
    let object = history::prepare(
        &repo.connection,
        Selection { root, ..from },
        author,
        message,
        Authoring::Merge { parent: incoming },
    )?;
    Ok((object, root))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn prepare_mixed_update(
    repo: &Repository,
    from: Selection,
    previous: Id,
    observed: &TrackedGit,
    source: GitHistorySource<'_>,
    author: &str,
    message: &str,
) -> Result<super::restack::PreparedRestack> {
    let (scratch, base, integration) =
        mixed_replay_base(repo, from, observed, source, author, message)?;
    plan_mixed_replay(repo, &scratch.store, previous, base, integration)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn prepare_pull_merge_replay(
    repo: &Repository,
    from: Selection,
    observed: &TrackedGit,
    source: GitHistorySource<'_>,
    author: &str,
    message: &str,
    save_conflicts: bool,
) -> Result<Option<GitPullUpdate>> {
    use GitPullUpdate::{Advance, Merge, Replay};
    history::validate_authoring(author, message)?;
    crate::git::validate_commit_metadata(author, message)?;
    let previous = merge_head(from)?;
    if is_snapshot_anchor(repo, previous)? {
        return Ok(prepare_advance_here(repo, previous, observed, source)?.map(Advance));
    }
    checked_observation(repo, observed)?;
    let scratch = crate::git::StagedGit::init()?;
    let git_bridge::GitProjection {
        commit: head,
        translations,
    } = repo.git_projection(&scratch.store, previous)?;
    if head == observed.commit {
        return Ok(None);
    }
    let base = source.inspect_ancestry(&observed.upstream, observed.commit, |ancestry| {
        if ancestry.contains(&head) {
            return Ok(Some(previous));
        }
        // The local history was fully projected above. Inspect only its
        // exact parent edges for a previously integrated anchor.
        if history::owns_revision(&repo.connection, previous, observed.tip.revision)? {
            return Ok(None);
        }
        let (base, oid) = shared_native_base(repo, previous, &translations, ancestry)?;
        Ok((oid != observed.commit).then_some(base))
    })?;
    let Some(base) = base else { return Ok(None) };
    let (object, root) = prepare_integration(
        repo,
        Selection {
            revision: Some(base),
            ..from
        },
        observed,
        author,
        message,
    )?;
    if base == previous {
        // The previous head and incoming tree were independently projected
        // above. Qualify the new merge and its exact two parents as well.
        let (tip, raw) = &object;
        repo.qualify_git_projection(
            &scratch.store,
            *tip,
            |id| {
                if id == *tip {
                    Ok(raw.clone())
                } else {
                    repo.read_object(id)
                }
            },
            |parents| {
                if parents != [head, observed.commit] {
                    return Err(invalid("Git integration projected different parents"));
                }
                Ok(true)
            },
        )?
        .ok_or_else(|| invalid("Git projection stopped before the integration tip"))?;
        return Ok(Some(Merge(PreparedIntegration { object, root })));
    }
    if save_conflicts {
        let (onto, payload) = object;
        let mut objects = StagedObjects::default();
        objects.stage(&repo.connection, onto, &payload)?;
        return ReplayStart {
            onto,
            objects,
            origins: None,
            git_base: Some(GitReplayBase::Integration),
        }
        .plan_with_conflicts(repo, &scratch.store, previous, base)
        .map(Some);
    }
    Ok(Some(Replay(PreparedReplayHere {
        replay: plan_mixed_replay(repo, &scratch.store, previous, base, object)?,
        origins: None,
        git_base: Some(GitReplayBase::Integration),
    })))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn plan_mixed_replay(
    repo: &Repository,
    store: &crate::git::GitStore,
    previous: Id,
    base: Id,
    integration: (Id, Vec<u8>),
) -> Result<super::restack::PreparedRestack> {
    let mut output =
        repo.prepare_restack(previous, base, integration.0, true, Some(&integration))?;
    // Check the actual replayed graph, not a projection of the old suffix.
    // Neither merge preparation nor preflight admits any object or writes Git.
    repo.qualify_git_projection(
        store,
        output.tip,
        |id| match output.objects.read(id)? {
            Some(bytes) => Ok(bytes),
            None => repo.read_object(id),
        },
        |_| Ok(true),
    )?
    .ok_or_else(|| invalid("Git projection stopped before the replay tip"))?;
    Ok(output)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn mixed_replay_base(
    repo: &Repository,
    from: Selection,
    observed: &TrackedGit,
    source: GitHistorySource<'_>,
    author: &str,
    message: &str,
) -> Result<(crate::git::StagedGit, Id, (Id, Vec<u8>))> {
    let previous = from
        .revision
        .ok_or_else(|| invalid("Git integration requires an authored revision"))?;
    let scratch = crate::git::StagedGit::init()?;
    let translated = repo.git_projection(&scratch.store, previous)?.translations;
    let (base, oid) = source.inspect_ancestry(&observed.upstream, observed.commit, |ancestry| {
        shared_native_base(repo, previous, &translated, ancestry)
    })?;
    if base == previous {
        return Err(invalid(
            "upstream already contains the native head; use only --merge",
        ));
    }
    if oid == observed.commit {
        return Err(invalid(
            "upstream already matches the shared prefix; push the unpublished commits or fetch a newer tip",
        ));
    }
    let boundary = Selection {
        revision: Some(base),
        ..from
    };
    let (integration, _) = prepare_integration(repo, boundary, observed, author, message)?;
    Ok((scratch, base, integration))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn shared_native_base(
    repo: &Repository,
    head: Id,
    projected: &BTreeMap<Id, crate::git::GitOid>,
    upstream: &BTreeSet<crate::git::GitOid>,
) -> Result<(Id, crate::git::GitOid)> {
    let mut id = head;
    for _ in 0..=MAX_REPLAY {
        let Some(oid) = projected.get(&id) else {
            // Origin anchors are not native authored revisions and are never
            // returned from the export planner's translations map.
            return Err(invalid(
                "upstream contains no shared native prefix; use only --rebase",
            ));
        };
        if upstream.contains(oid) {
            return Ok((id, *oid));
        }
        let revision = repo.revision(id)?;
        let [parent] = revision.parents.as_slice() else {
            return Err(invalid(
                "unpublished commits must form a linear suffix above the shared prefix",
            ));
        };
        id = *parent;
    }
    Err(Error::Limit("git update unpublished commits (64)"))
}
