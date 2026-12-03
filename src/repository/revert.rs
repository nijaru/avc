//! Prepare the inverse of a specific authored change as saved source.
use super::*;

impl Repository {
    /// Reverse one exact single-parent native revision reachable from the
    /// selected head, preserving unrelated later changes. The result is saved
    /// source, possibly with typed conflicts, not an authored revision.
    pub fn revert_source(
        &mut self,
        target: Id,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        if let Some(prior) = self.selection_receipt(request_key)? {
            return reconcile(prior, expected_generation, target);
        }
        let current = self.status()?;
        if current.generation != expected_generation {
            if let Some(prior) = self.selection_receipt(request_key)? {
                return reconcile(prior, expected_generation, target);
            }
            return Err(Error::Stale {
                expected: expected_generation,
                actual: current.generation,
            });
        }
        if target.kind != crate::REVISION_KIND {
            return Err(invalid(
                "source revert requires an exact authored revision ID",
            ));
        }
        let head = current
            .revision
            .ok_or_else(|| invalid("source revert requires an authored head"))?;
        history::require_clean_selection(&self.connection, current)?;
        let reached = self.verify_graph(
            [head],
            Limits {
                bytes: usize::MAX,
                ..limits()
            },
            |_| Ok(None),
        )?;
        if !reached.contains(&target) {
            return Err(invalid(
                "revert target is not in the selected head's native ancestry",
            ));
        }
        let changed = self.revision(target)?;
        let [parent] = changed.parents.as_slice() else {
            return Err(invalid(
                "source revert requires one native parent; roots and merges are not supported",
            ));
        };
        let original = self.revision(*parent)?;
        // Swap the authored change's before/after roles, not the current
        // snapshot's role. Current changes since target remain on the left.
        let composed = source_merge::compose_source(
            self,
            [changed.root, current.root, original.root],
            source_limits(),
        )?;
        let root = composed.merged.root;
        if root == current.root {
            return Err(invalid(
                "reverted change would leave the selected source unchanged",
            ));
        }
        let mut objects = StagedObjects::default();
        composed.stage(&self.connection, &mut objects)?;
        self.publish_with(
            expected_generation,
            request_key,
            Mutation::RevertSource { root, target },
            move |tx| objects.install(tx),
        )
    }
}

pub(super) fn reconcile(
    prior: SelectionReceipt,
    generation: u64,
    target: Id,
) -> Result<SelectionReceipt> {
    if prior.before.generation != generation
        || prior.operation != (Operation::RevertSource { target })
    {
        return Err(Error::RequestKeyReuse(prior.request_key));
    }
    Ok(prior)
}
