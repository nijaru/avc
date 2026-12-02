//! Replay one authored change. All preparation is outside the publication lock;
//! the existing selection CAS and typed receipt own its atomic visibility.
use super::*;

/// Replay against the original comparison source, retaining all authored metadata.
/// Source-only scratch engines need not own the replacement parent revision.
pub(super) fn replay(
    engine: &mut Engine,
    mut revision: crate::Revision,
    base: Id,
    onto: Id,
    onto_root: Id,
) -> Result<(crate::Revision, bool)> {
    if revision.git_origin.is_some() {
        return Err(invalid(
            "cannot replay an exact Git import as an authored change",
        ));
    }
    let merged = engine.merge(
        base,
        onto_root,
        revision.root,
        crate::engine::MergeBudget::default(),
    )?;
    revision.root = merged.root;
    revision.parents = vec![onto];
    Ok((revision, merged.unresolved))
}

impl Repository {
    /// Replay the selected change onto an exact native revision. Requires clean
    /// selected source and at most one original parent. Preserves ChangeId and
    /// authored metadata; does not restack descendants or touch live files.
    pub fn rebase(
        &mut self,
        onto: Id,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        if let Some(prior) = self.selection_receipt(request_key)? {
            return self.reconcile_rebase(prior, expected_generation, onto);
        }
        let current = self.status()?;
        if current.generation != expected_generation {
            if let Some(prior) = self.selection_receipt(request_key)? {
                return self.reconcile_rebase(prior, expected_generation, onto);
            }
            return Err(Error::Stale {
                expected: expected_generation,
                actual: current.generation,
            });
        }
        if onto.kind != crate::REVISION_KIND {
            return Err(invalid("rebase target must be a revision ID"));
        }
        let head = current
            .revision
            .ok_or_else(|| invalid("rebase requires an authored head"))?;
        if self.git_origin(head)?.is_some() {
            return Err(invalid(
                "cannot rebase a foreign import anchor as a Git change; author a native child first",
            ));
        }
        let revision = self.revision(head)?;
        if current.root != revision.root {
            return Err(invalid("rebase refuses selected-but-uncommitted source"));
        }
        if revision.parents.len() > 1 {
            return Err(invalid(
                "single-change rebase requires at most one original parent",
            ));
        }
        let history_limits = Limits {
            bytes: usize::MAX,
            ..limits()
        };
        self.verify_graph([head, onto], history_limits, |_| Ok(None))?;
        let mut pending = vec![onto];
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let parent = self.revision(id)?;
            if parent.change == revision.change {
                return Err(invalid(
                    "rebase target ancestry already contains this ChangeId",
                ));
            }
            pending.extend(parent.parents);
        }
        let comparison = revision
            .parents
            .first()
            .map(|id| self.revision(*id))
            .transpose()?;
        let target_root = self.revision(onto)?.root;
        let mut engine = match &comparison {
            Some(parent) => self.load_roots([parent.root, target_root, revision.root])?,
            None => self.load_roots([target_root, revision.root])?,
        };
        let base = match comparison {
            Some(parent) => parent.root,
            None => engine.empty()?,
        };
        let (revision, _) = replay(&mut engine, revision, base, onto, target_root)?;
        let root = revision.root;
        let id = engine.store(Object::Revision(revision))?;
        // The new revision owns the entire target ancestry. Verify its exact
        // output graph, but admit only its source and the new revision record.
        let mut records = collect_closure([root], |id| encode_bounded(engine.object(id)?))?;
        self.verify_graph([id], history_limits, |id| match engine.object(id) {
            Ok(object) => Ok(Some(Cow::Borrowed(object))),
            Err(crate::Error::NeedObjects(_)) => Ok(None),
            Err(err) => Err(err.into()),
        })?;
        records.insert(id, encode_bounded(engine.object(id)?)?);
        let prepared = self.prepare_objects(records)?;
        self.publish(
            expected_generation,
            request_key,
            prepared,
            Mutation::Rebase {
                onto,
                root,
                revision: id,
            },
        )
    }

    pub(super) fn reconcile_rebase(
        &self,
        prior: SelectionReceipt,
        expected: u64,
        onto: Id,
    ) -> Result<SelectionReceipt> {
        if prior.before.generation != expected || prior.operation != (Operation::Rebase { onto }) {
            return Err(Error::RequestKeyReuse(prior.request_key));
        }
        let before = self.revision(
            prior
                .before
                .revision
                .ok_or_else(|| invalid("rebase receipt has no predecessor"))?,
        )?;
        let after = self.revision(
            prior
                .after
                .revision
                .ok_or_else(|| invalid("rebase receipt has no revision"))?,
        )?;
        if before.root != prior.before.root
            || after.root != prior.after.root
            || after.parents != [onto]
            || after.change != before.change
            || after.author != before.author
            || after.message != before.message
            || after.time_ns != before.time_ns
            || after.timezone_minutes != before.timezone_minutes
        {
            return Err(invalid("rebase receipt does not match its revisions"));
        }
        Ok(prior)
    }
}
