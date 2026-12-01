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
        let records = collect_closure([head], |id| self.read_object(id))?;
        if !records.contains_key(&target) {
            return Err(invalid(
                "revert target is not in the selected head's native ancestry",
            ));
        }
        let mut engine = Engine::new();
        engine.import_roots(records, [head], limits())?;
        let Object::Revision(changed) = engine.object(target)? else {
            return Err(invalid("revert target must be an authored revision"));
        };
        let [parent] = changed.parents.as_slice() else {
            return Err(invalid(
                "source revert requires one native parent; roots and merges are not supported",
            ));
        };
        let Object::Revision(original) = engine.object(*parent)? else {
            return Err(invalid("revert comparison parent must be a revision"));
        };
        // Swap the authored change's before/after roles, not the current
        // snapshot's role. Current changes since target remain on the left.
        let result = engine.merge(
            changed.root,
            current.root,
            original.root,
            crate::engine::MergeBudget::default(),
        )?;
        if result.root == current.root {
            return Err(invalid(
                "reverted change would leave the selected source unchanged",
            ));
        }
        let records = collect_closure([result.root], |id| encode_bounded(engine.object(id)?))?;
        engine.verify(result.root, limits())?;
        let prepared = self.prepare_objects(records)?;
        self.publish(
            expected_generation,
            request_key,
            prepared,
            Mutation::RevertSource {
                root: result.root,
                target,
            },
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
