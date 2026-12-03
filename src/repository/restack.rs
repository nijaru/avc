//! Atomic replay of an explicit nonempty linear descendant range.
use super::{
    source_inventory::verify_sources,
    source_merge::{SourceRows, compose_sources},
    *,
};

pub(super) const MAX_WORKSPACE_REPLAY: usize = 64;
pub(super) const MAX_WORKSPACE_SCOPE: usize = 110 + 66 * MAX_WORKSPACE_REPLAY;

#[derive(Clone, Copy)]
enum ReplayMode<'a> {
    Saved,
    Git,
    GitHere,
    Here,
    Checkpoint(Option<Resolution<'a>>),
}

#[derive(Clone, Copy)]
pub(super) struct Resolution<'a> {
    pub checkpoint: &'a ReplayCheckpoint,
    pub root: Id,
}

/// A non-authored stop between two steps. Only the verified, resolved prefix
/// is represented by revisions; the candidate is a source root, not a commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplayCheckpoint {
    pub base: Id,
    pub onto: Id,
    pub prefix: Vec<RevisionRewrite>,
    pub blocked: Id,
}

impl ReplayCheckpoint {
    pub(super) fn verify_continuation(
        &self,
        connection: &Connection,
        base: Id,
        onto: Id,
        rewrites: &[RevisionRewrite],
        resolved_root: Id,
    ) -> Result<()> {
        if self.base != base || self.onto != onto || !rewrites.starts_with(&self.prefix) {
            return Err(invalid("replay continuation changed its verified prefix"));
        }
        let resolved = rewrites
            .get(self.prefix.len())
            .ok_or_else(|| invalid("replay skipped its blocked step"))?;
        if resolved.before != self.blocked
            || history::read_revision(connection, resolved.after)?.root != resolved_root
        {
            return Err(invalid(
                "replay continuation does not match its resolved step",
            ));
        }
        Ok(())
    }
}

pub(super) fn verify_checkpoint(
    connection: &Connection,
    checkpoint: &ReplayCheckpoint,
    head: Id,
) -> Result<()> {
    verify_prefix(
        connection,
        checkpoint.base,
        checkpoint.onto,
        &checkpoint.prefix,
    )?;
    let expected = checkpoint
        .prefix
        .last()
        .map_or(checkpoint.base, |pair| pair.before);
    let mut cursor = head;
    for _ in checkpoint.prefix.len()..MAX_WORKSPACE_REPLAY {
        let revision = history::read_revision(connection, cursor)?;
        let [parent] = revision.parents.as_slice() else {
            return Err(invalid("replay checkpoint not in a linear range"));
        };
        if revision.git_origin.is_some() {
            return Err(invalid("replay checkpoint crosses a Git import"));
        }
        if cursor == checkpoint.blocked {
            return if *parent == expected {
                Ok(())
            } else {
                Err(invalid("replay checkpoint parent mismatch"))
            };
        }
        cursor = *parent;
    }
    Err(invalid("replay checkpoint outside selected range"))
}

pub(super) enum ReplayProgress {
    Complete(PreparedRestack),
    Blocked {
        checkpoint: ReplayCheckpoint,
        candidate: Id,
        objects: StagedObjects,
    },
}

impl ReplayProgress {
    fn complete(self) -> Result<PreparedRestack> {
        match self {
            Self::Complete(value) => Ok(value),
            Self::Blocked { .. } => Err(invalid("unexpected replay checkpoint")),
        }
    }
}

pub(super) struct PreparedRestack {
    pub root: Id,
    pub tip: Id,
    pub scope: RestackScope,
    pub objects: StagedObjects,
}

impl Repository {
    /// Replay BASE's selected linear descendants onto ONTO, oldest first.
    /// BASE is excluded. Preserves every ChangeId and authored field, including
    /// empty changes. Does not discover other descendants, move refs or touch files.
    pub fn restack(
        &mut self,
        base: Id,
        onto: Id,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        if let Some(prior) = self.selection_receipt(request_key)? {
            return reconcile(prior, expected_generation, base, onto);
        }
        let current = self.status()?;
        if current.generation != expected_generation {
            if let Some(prior) = self.selection_receipt(request_key)? {
                return reconcile(prior, expected_generation, base, onto);
            }
            return Err(Error::Stale {
                expected: expected_generation,
                actual: current.generation,
            });
        }
        let head = current
            .revision
            .ok_or_else(|| invalid("restack requires an authored head"))?;
        history::require_clean_selection(&self.connection, current)?;
        let PreparedRestack {
            root,
            tip,
            scope,
            mut objects,
        } = self.prepare_restack(head, base, onto, false, None)?;
        self.publish_with(
            expected_generation,
            request_key,
            Mutation::Restack {
                root,
                revision: tip,
                scope: &scope,
            },
            move |tx| objects.install(tx),
        )
    }

    pub(super) fn prepare_restack(
        &self,
        head: Id,
        base: Id,
        onto: Id,
        require_resolved: bool,
        pending_base: Option<&(Id, Vec<u8>)>,
    ) -> Result<PreparedRestack> {
        if pending_base.is_some_and(|(id, _)| *id != onto) {
            return Err(invalid(
                "provisional replay base does not match the selected target",
            ));
        }
        // A mixed Git update may replay onto an integration revision that must
        // not enter the repository until the new worktree is registered.
        let mut objects = StagedObjects::default();
        if let Some((id, payload)) = pending_base {
            Object::decode(*id, payload)?;
            objects.stage(&self.connection, *id, payload)?;
        }
        self.prepare_restack_with_mode(
            head,
            base,
            onto,
            if require_resolved {
                ReplayMode::Git
            } else {
                ReplayMode::Saved
            },
            objects,
        )?
        .complete()
    }

    pub(super) fn prepare_git_restack_with(
        &self,
        head: Id,
        base: Id,
        onto: Id,
        objects: StagedObjects,
    ) -> Result<PreparedRestack> {
        self.prepare_restack_with_mode(head, base, onto, ReplayMode::GitHere, objects)?
            .complete()
    }

    pub(super) fn prepare_replay_until_conflict(
        &self,
        head: Id,
        base: Id,
        onto: Id,
        objects: StagedObjects,
        resolution: Option<Resolution<'_>>,
    ) -> Result<ReplayProgress> {
        if base == onto {
            return Err(invalid(
                "a replay draft requires a different replacement parent",
            ));
        }
        self.prepare_restack_with_mode(
            head,
            base,
            onto,
            ReplayMode::Checkpoint(resolution),
            objects,
        )
    }

    pub(super) fn prepare_restack_here(
        &self,
        head: Id,
        base: Id,
        onto: Id,
    ) -> Result<PreparedRestack> {
        if base == onto {
            return Err(invalid(
                "restack --here requires a different replacement parent",
            ));
        }
        self.prepare_restack_with_mode(
            head,
            base,
            onto,
            ReplayMode::Here,
            StagedObjects::default(),
        )?
        .complete()
    }

    fn prepare_restack_with_mode(
        &self,
        head: Id,
        base: Id,
        onto: Id,
        mode: ReplayMode<'_>,
        mut objects: StagedObjects,
    ) -> Result<ReplayProgress> {
        if base.kind != crate::REVISION_KIND || onto.kind != crate::REVISION_KIND {
            return Err(invalid("restack base and target must be revision IDs"));
        }
        let history_limits = Limits {
            bytes: usize::MAX,
            ..limits()
        };
        let decode_staged = |objects: &mut StagedObjects, id| -> Result<_> {
            objects
                .read(id)?
                .map(|payload| Ok(Object::decode(id, &payload)?))
                .transpose()
        };
        self.verify_graph([head, onto], history_limits, |id| {
            Ok(decode_staged(&mut objects, id)?.map(Cow::Owned))
        })?;
        let target_revision = |objects: &mut StagedObjects, id| {
            if let Some(decoded) = decode_staged(objects, id)? {
                let Object::Revision(revision) = decoded else {
                    return Err(invalid("restack target must be a revision"));
                };
                Ok(revision)
            } else {
                self.revision(id)
            }
        };
        let mut range = Vec::new();
        let mut changes = BTreeSet::new();
        let mut cursor = head;
        // Stop at BASE before inspecting its parents: a merge or import anchor
        // is a valid boundary, but must never be flattened inside the range.
        while cursor != base {
            let revision = self.revision(cursor)?;
            if matches!(
                mode,
                ReplayMode::Here | ReplayMode::GitHere | ReplayMode::Checkpoint(_)
            ) {
                if range.len() == MAX_WORKSPACE_REPLAY {
                    return Err(Error::Limit("workspace replay revisions (64)"));
                }
                if revision.git_origin.is_some() {
                    return Err(invalid(
                        "workspace replay cannot rewrite an exact Git import",
                    ));
                }
            }
            let [parent] = revision.parents.as_slice() else {
                return Err(invalid(
                    "restack requires a linear range reaching its exact base",
                ));
            };
            if !changes.insert(revision.change) {
                return Err(invalid("restack range contains a repeated ChangeId"));
            }
            range.push((cursor, self.revision(*parent)?.root));
            cursor = *parent;
        }
        if range.is_empty() {
            return Err(invalid("restack requires a nonempty descendant range"));
        }
        range.reverse();
        let mut pending = vec![onto];
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let target = target_revision(&mut objects, id)?;
            if changes.contains(&target.change) {
                return Err(invalid(
                    "restack target native ancestry already contains a range ChangeId",
                ));
            }
            pending.extend(target.parents);
        }
        let mut tip = onto;
        let mut rewrites = Vec::with_capacity(range.len());
        let mut resolved = None;
        if let ReplayMode::Checkpoint(Some(resolution)) = mode {
            let checkpoint = resolution.checkpoint;
            let n = checkpoint.prefix.len();
            if checkpoint.base != base
                || checkpoint.onto != onto
                || range.get(n).map(|(id, _)| *id) != Some(checkpoint.blocked)
                || !checkpoint
                    .prefix
                    .iter()
                    .zip(&range)
                    .all(|(pair, (id, _))| pair.before == *id)
            {
                return Err(invalid("replay checkpoint is outside its exact range"));
            }
            tip = verify_prefix(&self.connection, base, onto, &checkpoint.prefix)?;
            self.verify_graph([tip], history_limits, |_| Ok(None))?;
            rewrites.extend_from_slice(&checkpoint.prefix);
            resolved = Some(resolution.root);
        }
        // Every mode composes checked metadata and loads only the blobs
        // needed for a merge. Git projection is checked separately.
        let source_bounds = source_limits();
        let mut root = target_revision(&mut objects, tip)?.root;
        for (before, comparison) in range.into_iter().skip(rewrites.len()) {
            let mut rewritten = self.revision(before)?;
            let composition = if let Some(selected) = resolved.take() {
                let mut rows = SourceRows::new(self, None)?;
                let checked = verify_sources([selected], source_bounds, |id| rows.record(id))?;
                if checked.unresolved[0] {
                    return Err(invalid(
                        "resolve all conflicts before continuing the replay",
                    ));
                }
                rewritten.root = selected;
                None
            } else {
                if rewritten.git_origin.is_some() {
                    return Err(invalid(
                        "cannot replay an exact Git import as an authored change",
                    ));
                }
                let mut rows = SourceRows::new(self, Some(&mut objects))?;
                let composed =
                    compose_sources([comparison, root, rewritten.root], source_bounds, &mut rows)?;
                rewritten.root = composed.merged.root;
                Some(composed)
            };
            rewritten.parents = vec![tip];
            let next_root = rewritten.root;
            let unresolved = composition
                .as_ref()
                .is_some_and(|source| source.merged.unresolved);
            if unresolved {
                match mode {
                    ReplayMode::Saved => (),
                    ReplayMode::Git => {
                        return Err(invalid(&format!(
                            "git update would conflict when replaying {before}; no working directory installed"
                        )));
                    }
                    ReplayMode::GitHere => {
                        return Err(invalid(&format!(
                            "git update would conflict when replaying {before}; use avc --experimental git update --rebase --prepare --upstream NAME to resolve it without changing live files"
                        )));
                    }
                    ReplayMode::Here => {
                        return Err(invalid(&format!(
                            "would conflict when replaying {before}; use avc --experimental restack --here --prepare --base {base} --onto {onto} to resolve it without changing live files"
                        )));
                    }
                    ReplayMode::Checkpoint(_) => {
                        composition
                            .as_ref()
                            .expect("unresolved composed step")
                            .stage(&self.connection, &mut objects)?;
                        let reached =
                            self.verify_graph([tip, next_root], history_limits, |id| {
                                Ok(decode_staged(&mut objects, id)?.map(Cow::Owned))
                            })?;
                        if objects.ids().any(|id| !reached.contains(id)) {
                            return Err(invalid("unreachable replay checkpoint object"));
                        }
                        return Ok(ReplayProgress::Blocked {
                            checkpoint: ReplayCheckpoint {
                                base,
                                onto,
                                prefix: rewrites,
                                blocked: before,
                            },
                            candidate: next_root,
                            objects,
                        });
                    }
                }
            }
            let object = Object::Revision(rewritten);
            let after = object.id()?;
            if let Some(source) = composition {
                source.stage(&self.connection, &mut objects)?;
            }
            objects.stage(&self.connection, after, &encode_bounded(&object)?)?;
            rewrites.push(RevisionRewrite { before, after });
            root = next_root;
            tip = after;
        }
        let scope = RestackScope::new(base, onto, rewrites)?;
        let reached = self.verify_graph([tip], history_limits, |id| {
            Ok(decode_staged(&mut objects, id)?.map(Cow::Owned))
        })?;
        if objects.ids().any(|id| !reached.contains(id)) {
            return Err(invalid("unreachable replay object"));
        }
        Ok(ReplayProgress::Complete(PreparedRestack {
            root,
            tip,
            scope,
            objects,
        }))
    }
}

pub(super) fn verify_replay_lineage(
    connection: &Connection,
    scope: &RestackScope,
    root: Id,
) -> Result<()> {
    let tip = verify_prefix(connection, scope.base(), scope.onto(), scope.rewrites())?;
    if history::read_revision(connection, tip)?.root != root {
        return Err(invalid("workspace replay root does not match its receipt"));
    }
    Ok(())
}

fn verify_prefix(
    connection: &Connection,
    mut previous: Id,
    mut rewritten: Id,
    prefix: &[RevisionRewrite],
) -> Result<Id> {
    for pair in prefix {
        let before = history::read_revision(connection, pair.before)?;
        let after = history::read_revision(connection, pair.after)?;
        if before.parents != [previous]
            || after.parents != [rewritten]
            || before.git_origin.is_some()
            || after.git_origin.is_some()
            || before.change != after.change
            || before.author != after.author
            || before.message != after.message
            || before.time_ns != after.time_ns
            || before.timezone_minutes != after.timezone_minutes
        {
            return Err(invalid(
                "workspace replay lineage does not match its receipt",
            ));
        }
        previous = pair.before;
        rewritten = pair.after;
    }
    Ok(rewritten)
}

pub(super) fn reconcile(
    prior: SelectionReceipt,
    expected: u64,
    base: Id,
    onto: Id,
) -> Result<SelectionReceipt> {
    let matches = matches!(&prior.operation, Operation::Restack { base: retained_base, onto: retained_onto, .. }
        if *retained_base == base && *retained_onto == onto);
    if prior.before.generation != expected || !matches {
        return Err(Error::RequestKeyReuse(prior.request_key));
    }
    Ok(prior)
}
