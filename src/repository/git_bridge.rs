//! Git translation. Origin records are retained authority about a foreign
//! boundary; generated export mappings are deterministic derived data, not refs.
use super::{
    references::{RefLease, RefUpdate},
    *,
};
use crate::{
    Revision,
    engine::DecodedObject,
    git::{BareTag, GitCommit, GitHttpsOptions, GitOid, GitPlan, GitStore, GitUpstream, StagedGit},
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod clone;
mod origin_spool;
pub(super) use origin_spool::{OriginSpool, StagedOrigins};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Repository {
    pub fn clone_git(
        _: &GitUpstream,
        _: Option<GitOid>,
        _: &GitHttpsOptions,
        _: &Path,
    ) -> Result<(Selection, GitOid)> {
        Err(invalid(
            "Git clone requires Linux or macOS no-replace directory rename",
        ))
    }
}

/// Exact foreign boundary of a deterministic, zero-native-parent import anchor.
/// `parents` are foreign OIDs, not native ancestry or a promise of availability.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitOrigin {
    pub revision: Id,
    pub commit: GitOid,
    pub tree: GitOid,
    pub parents: Vec<GitOid>,
    pub raw_commit: Vec<u8>,
}

impl Repository {
    /// Import one exact local SHA-1 Git commit into an untouched native store.
    /// Identity is the exact algorithm-tagged Git commit, not a mutable ref or
    /// directory name. An acknowledged retry needs no surviving foreign store.
    pub fn import_git(
        &mut self,
        git_dir: &Path,
        commit: GitOid,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        if let Some(prior) = self.selection_receipt(request_key)? {
            return self.reconcile_git_import(prior, commit);
        }
        if self.status()?.generation != 0 {
            if let Some(prior) = self.selection_receipt(request_key)? {
                return self.reconcile_git_import(prior, commit);
            }
            return Err(Error::NotEmpty);
        }
        let prepared = self.prepare_git_anchor(&GitStore::open(git_dir)?, commit)?;
        prepared.select(self, request_key)
    }

    /// Import a directly referenced SHA-1 commit under the same immutable
    /// native tag name. Annotated or symbolic Git tags are not substituted.
    pub fn import_git_tag(
        &mut self,
        git_dir: &Path,
        name: &RefName,
        commit: GitOid,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.fetch_git_from(
            name,
            0,
            request_key,
            RefOperation::ImportGitTag { commit },
            |repo| {
                let tag = BareTag::open(git_dir, name)?;
                tag.require_tip(commit)?;
                let prepared = repo.prepare_git_anchor(tag.store(), commit)?;
                tag.require_tip(commit)?;
                Ok(prepared)
            },
        )
    }

    /// Export an immutable native tag as a new direct Git tag in a trusted
    /// local bare repository. Existing refs, including symbolic ones, are
    /// never replaced. An uncertain result can be inspected at that exact ref.
    pub fn export_git_tag(&self, git_dir: &Path, name: &RefName) -> Result<GitOid> {
        self.ensure_idle()?;
        let tag = BareTag::open(git_dir, name)?;
        let revision = self
            .reference(name)?
            .ok_or_else(|| invalid("no such native tag"))?
            .revision;
        let prepared = self.prepare_git_export(tag.store(), revision)?;
        tag.create(&prepared.plan, prepared.commit)?;
        Ok(prepared.commit)
    }

    /// Admit one exact local Git tip under a native name's generation, without
    /// advancing the selected source/head. The directory supplies bytes, not
    /// identity or an upstream binding. Retry needs only the exact request.
    pub fn fetch_git(
        &mut self,
        git_dir: &Path,
        commit: GitOid,
        name: &RefName,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.fetch_git_from(
            name,
            expected_generation,
            request_key,
            RefOperation::FetchGit { commit },
            |repo| repo.prepare_git_anchor(&GitStore::open(git_dir)?, commit),
        )
    }

    /// Stage one fully qualified branch from an explicit HTTPS or trusted local
    /// bare endpoint. The fetched tip must match `commit`. The endpoint and
    /// branch are not recorded as provenance or used during receipt recovery.
    pub fn fetch_git_remote(
        &mut self,
        remote: &str,
        branch: &str,
        commit: GitOid,
        name: &RefName,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.fetch_git_from(
            name,
            expected_generation,
            request_key,
            RefOperation::FetchGit { commit },
            |repo| {
                repo.prepare_remote_anchor(
                    &GitUpstream::new(remote, branch)?,
                    commit,
                    &GitHttpsOptions::default(),
                )
            },
        )
    }

    /// Ad hoc fetch with per-invocation HTTPS settings, not part of its receipt.
    pub fn fetch_git_remote_with_https(
        &mut self,
        upstream: &GitUpstream,
        commit: GitOid,
        name: &RefName,
        expected_generation: u64,
        request_key: &str,
        https: &GitHttpsOptions,
    ) -> Result<RefReceipt> {
        self.fetch_git_from(
            name,
            expected_generation,
            request_key,
            RefOperation::FetchGit { commit },
            |repo| repo.prepare_remote_anchor(upstream, commit, https),
        )
    }

    /// Create a name bound to an exact endpoint and branch, together with its
    /// first verified observation. An existing native or tracked name refuses.
    pub fn track_git(
        &mut self,
        name: &RefName,
        upstream: &GitUpstream,
        commit: GitOid,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.track_git_with_https(
            name,
            upstream,
            commit,
            request_key,
            &GitHttpsOptions::default(),
        )
    }

    pub fn track_git_with_https(
        &mut self,
        name: &RefName,
        upstream: &GitUpstream,
        commit: GitOid,
        request_key: &str,
        https: &GitHttpsOptions,
    ) -> Result<RefReceipt> {
        self.fetch_git_from(
            name,
            0,
            request_key,
            RefOperation::TrackGit {
                commit,
                upstream: upstream.clone(),
            },
            |repo| repo.prepare_remote_anchor(upstream, commit, https),
        )
    }

    /// Fetch a pinned tip from this name's immutable binding. The user chooses
    /// the OID; this neither infers a fast-forward nor updates the Git branch.
    pub fn refresh_git(
        &mut self,
        name: &RefName,
        expected_generation: u64,
        commit: GitOid,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.refresh_git_with_https(
            name,
            expected_generation,
            commit,
            request_key,
            &GitHttpsOptions::default(),
        )
    }

    pub fn refresh_git_with_https(
        &mut self,
        name: &RefName,
        expected_generation: u64,
        commit: GitOid,
        request_key: &str,
        https: &GitHttpsOptions,
    ) -> Result<RefReceipt> {
        self.fetch_git_from(
            name,
            expected_generation,
            request_key,
            RefOperation::RefreshGit { commit },
            |repo| {
                let tracked = repo
                    .git_upstream(name)?
                    .ok_or_else(|| Error::NotGitUpstream(name.clone()))?;
                repo.prepare_remote_anchor(&tracked.upstream, commit, https)
            },
        )
    }

    /// Observe the configured branch without a caller-supplied Git pin. This
    /// starts a new observation: use a new key, or look up the existing receipt.
    /// A concurrent refresh invalidates the generation read before fetching.
    pub fn observe_git_upstream(
        &mut self,
        name: &RefName,
        request_key: &str,
        https: &GitHttpsOptions,
    ) -> Result<RefReceipt> {
        let (receipt, _) = self.observe_git_with_snapshot(name, request_key, https)?;
        Ok(receipt)
    }

    pub(super) fn observe_git_with_snapshot(
        &mut self,
        name: &RefName,
        request_key: &str,
        https: &GitHttpsOptions,
    ) -> Result<(RefReceipt, Option<crate::git::GitSnapshot>)> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        if self.receipt(request_key)?.is_some() {
            return Err(Error::RequestKeyReuse(request_key.to_owned()));
        }
        let tracked = self
            .git_upstream(name)?
            .ok_or_else(|| Error::NotGitUpstream(name.clone()))?;
        let reuse = tracked.upstream.is_https();
        let snapshot = crate::git::GitSnapshot::fetch(tracked.upstream, https)?;
        let commit = snapshot.commit;
        let receipt = self.fetch_git_from(
            name,
            tracked.tip.generation,
            request_key,
            RefOperation::RefreshGit { commit },
            |repo| repo.prepare_git_anchor(snapshot.store(), commit),
        )?;
        Ok((receipt, reuse.then_some(snapshot)))
    }

    fn fetch_git_from(
        &mut self,
        name: &RefName,
        expected_generation: u64,
        request_key: &str,
        operation: RefOperation,
        prepare: impl FnOnce(&Self) -> Result<PreparedAnchor>,
    ) -> Result<RefReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        let update = RefUpdate {
            name,
            lease: RefLease::Generation(expected_generation),
            key: request_key,
            operation,
        };
        if let Some(prior) = update.recover_committed(&self.connection)? {
            return Ok(prior);
        }
        let prepared = update
            .check_before(&self.connection)
            .and_then(|_| prepare(self));
        let mut prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                // A concurrent identical request can win while we check the
                // lease or read Git. Reconcile before returning that failure.
                return match update.recover_committed(&self.connection)? {
                    Some(prior) => Ok(prior),
                    None => Err(error),
                };
            }
        };
        self.publish_reference(update, |tx| {
            prepared.install(tx)?;
            Ok(prepared.origin.revision)
        })
    }

    fn prepare_remote_anchor(
        &self,
        upstream: &GitUpstream,
        commit: GitOid,
        https: &GitHttpsOptions,
    ) -> Result<PreparedAnchor> {
        let staged = StagedGit::fetch(upstream, commit, https, false)?;
        self.prepare_git_anchor(&staged.store, commit)
    }

    fn prepare_git_anchor(&self, git: &GitStore, commit: GitOid) -> Result<PreparedAnchor> {
        let foreign = git.read_commit(commit)?;
        let mut objects = staged_objects::StagedObjects::default();
        let (root, mut snapshot) = git.stage_source(foreign.tree, |id, object| {
            objects.stage_object(&self.connection, id, object)
        })?;
        let revision = snapshot.anchor(anchor(&foreign, root))?;
        let (_, metadata) = snapshot.finish(revision, source_limits(), MAX_BLOB_BYTES)?;
        for (id, object) in metadata {
            objects.stage_object(&self.connection, id, &object)?;
        }
        let origin = GitOrigin {
            revision,
            commit,
            tree: foreign.tree,
            parents: foreign.parents,
            raw_commit: foreign.raw,
        };
        Ok(PreparedAnchor {
            root,
            origin,
            objects,
        })
    }

    pub(super) fn reconcile_git_import(
        &self,
        prior: SelectionReceipt,
        commit: GitOid,
    ) -> Result<SelectionReceipt> {
        if prior.before.generation != 0 || prior.operation != (Operation::ImportGit { commit }) {
            return Err(Error::RequestKeyReuse(prior.request_key));
        }
        // The receipt contains the complete request identity. Recover the ACK
        // independently of later storage health; origin inspection/export still
        // refuses damaged records instead of repairing or rebinding them.
        Ok(prior)
    }

    /// Read retained boundary metadata, not physical Git availability. Checks
    /// its checksum and binding to the immutable native anchor.
    pub fn git_origin(&self, revision: Id) -> Result<Option<GitOrigin>> {
        self.ensure_idle()?;
        let native = history::read_revision(&self.connection, revision)?;
        if native.git_origin.is_none() {
            return Ok(None);
        }
        let scope = OriginScope::load(&self.connection)?;
        read_origin(&self.connection, revision, &native, scope.as_ref())
    }

    /// Inspect every known Git boundary in an exact native history graph.
    /// Bounds metadata traversal without loading all historical file bytes.
    pub fn git_origins(&self, revision: Id) -> Result<Vec<GitOrigin>> {
        self.ensure_idle()?;
        history::read_revision(&self.connection, revision)?;
        let scope = OriginScope::load(&self.connection)?;
        let mut seen = BTreeSet::new();
        let mut pending = vec![revision];
        let mut origins = Vec::new();
        let mut bytes = 0;
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            if seen.len() > MAX_OBJECTS {
                return Err(Error::Limit("history records"));
            }
            let payload = self.read_object(id)?;
            budget(&mut bytes, payload.len())?;
            let Object::Revision(value) = Object::decode(id, &payload)? else {
                return Err(invalid("Git origin traversal requires revisions"));
            };
            if let Some(origin) = read_origin(&self.connection, id, &value, scope.as_ref())? {
                budget(&mut bytes, origin.raw_commit.len())?;
                origins.push(origin);
            }
            pending.extend(value.parents);
        }
        Ok(origins)
    }

    /// Export an exact authored native graph as local candidate Git objects.
    /// Parentless native history exports as Git roots. Known import anchors
    /// instead require their retained exact origins; missing boundary metadata
    /// never falls back to native-root translation. All representability and
    /// mapping checks precede Git writes. Later I/O failure can leave unreferenced
    /// immutable objects;
    /// neither native selection nor any Git ref/index/worktree is changed.
    pub fn export_git(&mut self, git_dir: &Path, revision: Id) -> Result<GitOid> {
        self.export_git_objects(git_dir, revision, false)
    }

    /// Export to a standalone, non-shallow bare target and require the exact
    /// Git candidate to be connected there. Does not move a Git ref.
    pub fn export_git_connected(&mut self, git_dir: &Path, revision: Id) -> Result<GitOid> {
        self.export_git_objects(git_dir, revision, true)
    }

    fn export_git_objects(
        &mut self,
        git_dir: &Path,
        revision: Id,
        connected: bool,
    ) -> Result<GitOid> {
        self.ensure_idle()?;
        let git = if connected {
            GitStore::open_connected_export(git_dir)?
        } else {
            GitStore::open(git_dir)?
        };
        let prepared = self.prepare_git_export(&git, revision)?;
        if connected {
            git.write_connected_export(&prepared.plan, prepared.commit)?;
        } else {
            prepared.plan.write(&git)?;
        }
        // This transaction owns only a rebuildable mapping. Git objects were
        // installed first; no cross-store atomic/ref-publication claim is made.
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (id, translated) in prepared.translations {
            check_export_mapping(&tx, id, translated)?;
            tx.execute(
                "INSERT OR IGNORE INTO git_exports VALUES (?1, 1, 1, ?2)",
                params![id.to_bytes()?.as_slice(), translated.to_bytes().as_slice()],
            )?;
        }
        tx.commit()?;
        durability_fence(&self.connection)?;
        Ok(prepared.commit)
    }

    pub(super) fn prepare_git_export(
        &self,
        git: &GitStore,
        revision: Id,
    ) -> Result<PreparedExport> {
        let (plan, projection) =
            self.project_retained_history(git, revision, GitPlan::history())?;
        Ok(PreparedExport {
            plan,
            commit: projection.commit,
            translations: projection.translations,
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn git_projection(&self, git: &GitStore, revision: Id) -> Result<GitProjection> {
        self.project_retained_history(git, revision, GitPlan::history_projection())
            .map(|(_, projection)| projection)
    }

    fn project_retained_history(
        &self,
        git: &GitStore,
        revision: Id,
        plan: GitPlan,
    ) -> Result<(GitPlan, GitProjection)> {
        let mut row = self
            .connection
            .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        self.project_git_history(
            git,
            revision,
            plan,
            |id| {
                query_payload(&mut row, id, |raw| Ok(DecodedObject::decode(id, raw)?))?
                    .ok_or(Error::MissingObject(id))
            },
            |_| Ok(None),
            |_| Ok(true),
        )?
        .ok_or_else(|| invalid("Git export unexpectedly stopped before projecting the tip"))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn qualify_git_projection(
        &self,
        git: &GitStore,
        revision: Id,
        mut read: impl FnMut(Id) -> Result<Vec<u8>>,
        project_tip: impl FnMut(&[GitOid]) -> Result<bool>,
    ) -> Result<Option<GitProjection>> {
        self.project_git_history(
            git,
            revision,
            GitPlan::history_projection(),
            |id| Ok(DecodedObject::decode(id, &read(id)?)?),
            |_| Ok(None),
            project_tip,
        )
        .map(|result| result.map(|(_, projection)| projection))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn qualify_git_replay(
        &self,
        git: &GitStore,
        revision: Id,
        objects: &mut StagedObjects,
        origins: &mut Option<StagedOrigins>,
    ) -> Result<()> {
        let mut row = self
            .connection
            .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        self.project_git_history(
            git,
            revision,
            GitPlan::history_projection(),
            |id| match objects.read(id)? {
                Some(bytes) => Ok(DecodedObject::decode(id, &bytes)?),
                None => query_payload(&mut row, id, |raw| {
                    let object = DecodedObject::decode(id, raw)?;
                    // A staged dependency cannot stand in for a missing
                    // dependency of a retained object.
                    check_object_dependencies(&self.connection, object.object())?;
                    Ok(object)
                })?
                .ok_or(Error::MissingObject(id)),
            },
            |id| match origins.as_mut() {
                Some(origins) => origins.optional_commit(id),
                None => Ok(None),
            },
            |_| Ok(true),
        )?
        .map(|_| ())
        .ok_or_else(|| invalid("Git replay unexpectedly stopped before projecting the tip"))
    }

    fn project_git_history(
        &self,
        git: &GitStore,
        revision: Id,
        mut plan: GitPlan,
        mut load: impl FnMut(Id) -> Result<DecodedObject>,
        mut staged_origin: impl FnMut(Id) -> Result<Option<GitCommit>>,
        mut project_tip: impl FnMut(&[GitOid]) -> Result<bool>,
    ) -> Result<Option<(GitPlan, GitProjection)>> {
        if revision.kind != crate::REVISION_KIND {
            return Err(invalid("Git export requires a revision"));
        }
        // The exact same immutable loader (including any provisional overlay)
        // must serve both contextual verification and projection. A cached
        // Git OID proves neither native custody nor Git object admission.
        crate::engine::verify_decoded(
            [revision],
            Limits {
                bytes: usize::MAX,
                ..limits()
            },
            MAX_BLOB_BYTES,
            &mut load,
        )?;
        let mut load = |id| load(id).map(DecodedObject::into_object);
        let scope = OriginScope::load(&self.connection)?;
        let mut mapped = BTreeMap::new();
        let mut translations = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let mut pending = vec![(revision, false)];
        while let Some((id, finish)) = pending.pop() {
            let Object::Revision(value) = load(id)? else {
                return Err(invalid("Git export requires a revision"));
            };
            if finish {
                let parents = value
                    .parents
                    .iter()
                    .map(|id| {
                        mapped
                            .get(id)
                            .copied()
                            .ok_or_else(|| invalid("unmapped Git parent"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                if id == revision && !project_tip(&parents)? {
                    // Both parents are already projected. Qualify the plan
                    // even if their projections coincide and there is no tip
                    // to author (Git cannot encode duplicate parents).
                    plan.verify_syntax(git)?;
                    return Ok(None);
                }
                let original = if let Some(original) = staged_origin(id)? {
                    Some(original)
                } else if let Some(origin) =
                    read_origin(&self.connection, id, &value, scope.as_ref())?
                {
                    let original = GitCommit::decode(origin.commit, origin.raw_commit)?;
                    if original.tree != origin.tree || original.parents != origin.parents {
                        return Err(invalid(
                            "retained Git origin fields do not match original commit",
                        ));
                    }
                    Some(original)
                } else {
                    None
                };
                let oid = if let Some(original) = original {
                    verify_imported_revision(id, &value, &original)?;
                    verify_projected_parents(&value, &original.parents, &parents)?;
                    plan.plan_original_loaded(&mut load, value.root, &original)?
                } else {
                    let oid = plan.plan_commit(git, id, &value, &parents)?;
                    check_export_mapping(&self.connection, id, oid)?;
                    translations.insert(id, oid);
                    oid
                };
                mapped.insert(id, oid);
            } else if seen.insert(id) {
                if value.git_origin.is_none() {
                    // Check source even when a prior export cached its OID.
                    plan.plan_tree_loaded(&mut load, value.root)?;
                }
                pending.push((id, true));
                pending.extend(value.parents.iter().map(|id| (*id, false)));
            }
        }
        let commit = mapped
            .get(&revision)
            .copied()
            .ok_or_else(|| invalid("missing Git candidate"))?;
        plan.verify_syntax(git)?;
        Ok(Some((
            plan,
            GitProjection {
                commit,
                translations,
            },
        )))
    }
}

pub(super) struct PreparedExport {
    pub plan: GitPlan,
    pub commit: GitOid,
    pub translations: BTreeMap<Id, GitOid>,
}

pub(super) struct GitProjection {
    pub commit: GitOid,
    pub translations: BTreeMap<Id, GitOid>,
}

struct PreparedAnchor {
    root: Id,
    origin: GitOrigin,
    objects: staged_objects::StagedObjects,
}

impl PreparedAnchor {
    fn select(self, repo: &mut Repository, key: &str) -> Result<SelectionReceipt> {
        let Self {
            root,
            origin,
            mut objects,
        } = self;
        repo.publish_with(
            0,
            key,
            Mutation::ImportGit {
                root,
                origin: &origin,
            },
            |tx| Self::install_anchor(tx, &origin, &mut objects),
        )
    }

    fn install(&mut self, tx: &Connection) -> Result<()> {
        Self::install_anchor(tx, &self.origin, &mut self.objects)
    }

    fn install_anchor(
        tx: &Connection,
        origin: &GitOrigin,
        objects: &mut staged_objects::StagedObjects,
    ) -> Result<()> {
        // Decide origin custody before adding anything. A preexisting
        // revision must already have its exact original Git evidence.
        let missing = origin_missing(tx, origin)?;
        objects.install(tx)?;
        if missing {
            insert_origin(tx, origin)?;
        }
        Ok(())
    }
}

fn change(commit: GitOid) -> [u8; 16] {
    let bytes = commit.to_bytes();
    let mut hash = blake3::Hasher::new();
    hash.update(b"AVC-GIT-ANCHOR\0v1\0");
    hash.update(&[bytes[0], 20]);
    hash.update(&bytes[1..]);
    let mut change = [0; 16];
    change.copy_from_slice(&hash.finalize().as_bytes()[..16]);
    change
}
pub(super) fn anchor(commit: &GitCommit, root: Id) -> Revision {
    imported_revision(commit, root, None)
}

pub(super) fn imported_revision(commit: &GitCommit, root: Id, parent: Option<Id>) -> Revision {
    Revision {
        root,
        parents: parent.into_iter().collect(),
        change: change(commit.oid),
        author: commit.author.clone(),
        message: commit.message.clone(),
        time_ns: commit.time_ns,
        timezone_minutes: commit.timezone_minutes,
        git_origin: Some(*blake3::hash(&commit.raw).as_bytes()),
    }
}
pub(super) fn verify_imported_revision(
    id: Id,
    native: &Revision,
    commit: &GitCommit,
) -> Result<()> {
    if Object::Revision(imported_revision(
        commit,
        native.root,
        native.parents.first().copied(),
    ))
    .id()?
        != id
    {
        return Err(invalid(
            "Git origin does not match original source/revision",
        ));
    }
    Ok(())
}

pub(super) fn verify_projected_parents(
    native: &Revision,
    original: &[GitOid],
    projected: &[GitOid],
) -> Result<()> {
    if !native.parents.is_empty() && original != projected {
        return Err(invalid(
            "Git continuation requires the exact projected sole parent",
        ));
    }
    Ok(())
}

fn parent_bytes(origin: &GitOrigin) -> Vec<u8> {
    origin
        .parents
        .iter()
        .flat_map(|oid| oid.to_bytes())
        .collect()
}
fn checksum(origin: &GitOrigin) -> Result<[u8; 32]> {
    let mut hash = blake3::Hasher::new();
    hash.update(b"AVC-GIT-ORIGIN\0v1\0");
    hash.update(&origin.revision.to_bytes()?);
    hash.update(&origin.commit.to_bytes());
    hash.update(&origin.tree.to_bytes());
    hash.update(&(origin.parents.len() as u64).to_le_bytes());
    hash.update(&parent_bytes(origin));
    hash.update(&origin.raw_commit);
    Ok(*hash.finalize().as_bytes())
}
/// Admission holds the writer lock: origin custody and native objects become
/// visible together, and an existing typed revision must already own its proof.
// Call before installing any new native objects, under the writer lock.
pub(super) fn origin_missing(connection: &Connection, origin: &GitOrigin) -> Result<bool> {
    if read_object_optional(connection, origin.revision)?.is_none() {
        return Ok(true);
    }
    if read_origin_record(connection, origin.revision)?.as_ref() != Some(origin) {
        return Err(invalid(
            "missing retained Git origin or mismatched origin evidence",
        ));
    }
    Ok(false)
}

pub(super) fn insert_origin(connection: &Connection, origin: &GitOrigin) -> Result<()> {
    let native = history::read_revision(connection, origin.revision)?;
    check_origin_binding(&native, origin)?;
    connection.execute(
        "INSERT INTO git_origins VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            origin.revision.to_bytes()?.as_slice(),
            origin.commit.to_bytes().as_slice(),
            origin.tree.to_bytes().as_slice(),
            parent_bytes(origin),
            &origin.raw_commit,
            checksum(origin)?.as_slice()
        ],
    )?;
    Ok(())
}
pub(super) fn read_origin(
    connection: &Connection,
    revision: Id,
    native: &Revision,
    scope: Option<&OriginScope>,
) -> Result<Option<GitOrigin>> {
    let Some(digest) = native.git_origin else {
        return Ok(None);
    };
    let origin = read_origin_record(connection, revision)?
        .ok_or_else(|| invalid("missing retained Git origin"))?;
    check_origin_binding(native, &origin)?;
    if let Some((commit, declared_digest)) = scope.map(|s| s.claim(revision)).transpose()?.flatten()
        && (origin.commit != commit || digest != declared_digest)
    {
        return Err(invalid(
            "retained Git origin differs from history import scope",
        ));
    }
    Ok(Some(origin))
}

fn check_origin_binding(native: &Revision, origin: &GitOrigin) -> Result<()> {
    if native.git_origin != Some(*blake3::hash(&origin.raw_commit).as_bytes())
        || (!native.parents.is_empty() && origin.parents.len() != 1)
        || native.change != change(origin.commit)
    {
        return Err(invalid(
            "Git origin is not bound to a native import revision",
        ));
    }
    Ok(())
}

fn read_origin_record(connection: &Connection, revision: Id) -> Result<Option<GitOrigin>> {
    type StoredOrigin = (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>);
    let row: Option<StoredOrigin> = connection.query_row(
        "SELECT commit_oid, tree_oid, parents, raw_commit, checksum FROM git_origins WHERE revision = ?1",
        [revision.to_bytes()?.as_slice()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    ).optional()?;
    row.map(|(commit, tree, parents, raw_commit, digest)| {
        if parents.len() % 21 != 0 || parents.len() > 16 * 21 || raw_commit.len() > MAX_OBJECT_BYTES
        {
            return Err(invalid("Git origin bounds"));
        }
        let origin = GitOrigin {
            revision,
            commit: GitOid::from_bytes(&commit)?,
            tree: GitOid::from_bytes(&tree)?,
            parents: parents
                .as_chunks::<21>()
                .0
                .iter()
                .map(|bytes| GitOid::from_bytes(bytes))
                .collect::<Result<_>>()?,
            raw_commit,
        };
        if checksum(&origin)?.as_slice() != digest {
            return Err(invalid("Git origin checksum"));
        }
        Ok(origin)
    })
    .transpose()
}
fn check_export_mapping(connection: &Connection, revision: Id, oid: GitOid) -> Result<()> {
    let existing: Option<Vec<u8>> = connection.query_row(
        "SELECT commit_oid FROM git_exports WHERE revision = ?1 AND algorithm = 1 AND policy = 1",
        [revision.to_bytes()?.as_slice()], |r| r.get(0)).optional()?;
    if let Some(existing) = existing
        && GitOid::from_bytes(&existing)? != oid
    {
        return Err(invalid(
            "retained Git export mapping disagrees with deterministic translation",
        ));
    }
    Ok(())
}
