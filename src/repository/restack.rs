//! Atomic replay of an explicit nonempty linear descendant range.
use super::*;

pub(super) const MAX_WORKSPACE_REPLAY: usize = 64;
pub(super) const MAX_WORKSPACE_SCOPE: usize = 110 + 66 * MAX_WORKSPACE_REPLAY;

#[derive(Clone, Copy)]
enum ReplayMode {
    Saved,
    Git,
    Here,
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
        )
    }

    pub(super) fn prepare_git_restack_with(
        &self,
        head: Id,
        base: Id,
        onto: Id,
        objects: StagedObjects,
    ) -> Result<PreparedRestack> {
        self.prepare_restack_with_mode(head, base, onto, ReplayMode::Git, objects)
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
        self.prepare_restack_with_mode(head, base, onto, ReplayMode::Here, StagedObjects::default())
    }

    fn prepare_restack_with_mode(
        &self,
        head: Id,
        base: Id,
        onto: Id,
        mode: ReplayMode,
        mut objects: StagedObjects,
    ) -> Result<PreparedRestack> {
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
            if matches!(mode, ReplayMode::Here) {
                if range.len() == MAX_WORKSPACE_REPLAY {
                    return Err(Error::Limit("restack --here revisions (64)"));
                }
                if revision.git_origin.is_some() {
                    return Err(invalid("restack --here cannot replay an exact Git import"));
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
        let mut root = target_revision(&mut objects, onto)?.root;
        let mut tip = onto;
        let mut rewrites = Vec::with_capacity(range.len());
        for (before, comparison) in range {
            let original = self.revision(before)?;
            let roots = [comparison, root, original.root];
            // Buffer only this step's source union. Earlier rewritten source
            // remains available through scratch, not through a new protected root.
            let mut scratch = self.load_roots_with(roots, |id| objects.read(id))?;
            let (rewritten, unresolved) =
                rebase::replay(&mut scratch, original, comparison, tip, root)?;
            if unresolved {
                match mode {
                    ReplayMode::Saved => (),
                    ReplayMode::Git => {
                        return Err(invalid(&format!(
                            "git update would conflict when replaying {before}; no working directory installed"
                        )));
                    }
                    ReplayMode::Here => {
                        return Err(invalid(&format!(
                            "restack --here would conflict when replaying {before}; no live files or branch changed"
                        )));
                    }
                }
            }
            let next_root = rewritten.root;
            let object = Object::Revision(rewritten);
            let after = object.id()?;
            for id in scratch.verify_bounded_closure(next_root, limits(), MAX_OBJECT_BYTES)? {
                objects.stage(&self.connection, id, &encode_bounded(scratch.object(id)?)?)?;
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
        Ok(PreparedRestack {
            root,
            tip,
            scope,
            objects,
        })
    }
}

pub(super) fn verify_replay_lineage(
    connection: &Connection,
    scope: &RestackScope,
    root: Id,
) -> Result<()> {
    let mut previous = scope.base();
    let mut rewritten = scope.onto();
    let mut arrived = None;
    for pair in scope.rewrites() {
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
        arrived = Some(after.root);
    }
    if arrived != Some(root) {
        return Err(invalid("Git update replay root does not match its receipt"));
    }
    Ok(())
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
