//! Replay one authored change. All preparation is outside the publication lock;
//! the existing selection CAS and typed receipt own its atomic visibility.
use super::*;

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
        let mut revision = self.revision(head)?;
        if revision.git_origin.is_some() {
            return Err(invalid(
                "cannot replay an exact Git import as an authored change",
            ));
        }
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
        let base = match comparison {
            Some(parent) => parent.root,
            // Initialization retains the canonical empty map. Read it like
            // any owning input rather than masking a damaged stored row.
            None => Engine::new().empty()?,
        };
        let composed = source_merge::compose_source(
            self,
            [base, target_root, revision.root],
            source_limits(),
        )?;
        let mut objects = StagedObjects::default();
        composed.stage(&self.connection, &mut objects)?;
        let root = composed.merged.root;
        revision.root = root;
        revision.parents = vec![onto];
        let object = Object::Revision(revision);
        let id = object.id()?;
        objects.stage_object(&self.connection, id, &object)?;
        // The new revision owns the target ancestry. Verify the graph with
        // only newly admitted records overlaid on retained history.
        self.verify_graph([id], history_limits, |id| {
            objects
                .read(id)?
                .map(|raw| {
                    Object::decode(id, &raw)
                        .map(Cow::Owned)
                        .map_err(Error::from)
                })
                .transpose()
        })?;
        self.publish_with(
            expected_generation,
            request_key,
            Mutation::Rebase {
                onto,
                root,
                revision: id,
            },
            move |tx| objects.install(tx),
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
