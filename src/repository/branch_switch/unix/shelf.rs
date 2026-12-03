use super::*;
use crate::repository::capture::ScopedObservation;

pub(in crate::repository::branch_switch) enum Request<'a> {
    Save(&'a CaptureScope),
    Apply(&'a str),
    Finish(&'a str),
}

pub(in crate::repository::branch_switch) fn run(
    project: &Path,
    key: &str,
    request: Request<'_>,
) -> Result<SelectionReceipt> {
    check_key(key)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        let same = match (&prior.operation, request) {
            (Operation::ShelfSave { scope, .. }, Request::Save(wanted)) => {
                *scope == wanted.shelf_scope()
            }
            (
                Operation::ShelfApply {
                    source: saved,
                    preparation: None,
                    ..
                },
                Request::Apply(source),
            ) => saved == source,
            (
                Operation::ShelfApply {
                    preparation: Some(saved),
                    ..
                },
                Request::Finish(preparation),
            ) => saved == preparation,
            _ => false,
        };
        return if same {
            Ok(prior)
        } else {
            Err(Error::RequestKeyReuse(key.to_owned()))
        };
    }
    prepare_shelf(&mut ctx, key, request)?.apply(&mut ctx)
}

pub(super) fn prepare_shelf(
    ctx: &mut Context,
    key: &str,
    request: Request<'_>,
) -> Result<Prepared> {
    require_no_pending(&ctx.repo.connection, Some(ctx.repo.worktree))?;
    if let Request::Finish(preparation) = request {
        return prepare_finish(ctx, preparation, key);
    }
    require_no_draft(&ctx.repo.connection, ctx.repo.worktree)?;
    let (from, branch) = ctx.repo.branch_context()?;
    let target = branch.ok_or_else(|| invalid("attach a branch before shelving"))?;
    let base = switch_revision(from)?;
    history::require_clean_selection(&ctx.repo.connection, from)?;
    let admission = match request {
        Request::Apply(source) => {
            let (saved, base_root) = super::super::shelf::read_shelf(&ctx.repo.connection, source)?;
            if saved.state == ShelfState::Pending {
                return Err(invalid("finish or abort the pending shelf save first"));
            }
            if saved.base == base {
                Admission::RetainedShelfApply {
                    source: saved.key,
                    root: saved.root,
                }
            } else {
                if !history::owns_revision(&ctx.repo.connection, base, saved.base)? {
                    return Err(invalid(
                        "the current revision does not descend from the shelf's exact authored base",
                    ));
                }
                let composition = delta::compose_source(
                    &ctx.repo,
                    [base_root, from.root, saved.root],
                    source_limits(),
                )?;
                let merged = composition.merged;
                if merged.unresolved {
                    return Err(invalid(
                        "shelf conflicts with changes committed since it was saved; use shelf apply KEY --prepare (no files changed)",
                    ));
                }
                if merged.root == from.root {
                    return Err(invalid(
                        "the current revision already contains the shelved changes",
                    ));
                }
                Admission::CheckedShelfApply {
                    files: composition.for_move(&ctx.repo)?,
                    source: saved.key,
                }
            }
        }
        Request::Finish(_) => unreachable!("handled before requiring an authored selection"),
        Request::Save(scope) => {
            let mut objects = StagedObjects::default();
            let ScopedObservation {
                observed,
                view,
                owning,
            } = ctx
                .repo
                .observe_changed_payloads(from.root, scope, |directory, id, bytes| {
                    objects.stage_observed(&ctx.repo.connection, directory, id, &bytes)
                })?;
            if observed.root == from.root {
                use crate::capture::CaptureMode;
                return Err(invalid(match scope.mode() {
                    CaptureMode::Tracked => "no modified tracked paths to shelve",
                    CaptureMode::IncludeUntracked => {
                        "no tracked or non-ignored new changes to shelve"
                    }
                    _ => "no changes to shelve in the selected paths",
                }));
            }
            if owning.iter().any(|id| id.kind == crate::CONFLICT_KIND) {
                return Err(invalid("shelf source contains unresolved conflicts"));
            }
            objects.retain_owning(&owning);
            for (id, object) in view
                .observed_metadata()
                .filter(|(id, _)| owning.contains(id))
            {
                objects.stage_observed(
                    &ctx.repo.connection,
                    &ctx.directory,
                    id,
                    &encode_bounded(object)?,
                )?;
            }
            Admission::ShelfSave {
                root: observed.root,
                scope: scope.shelf_scope(),
                objects,
            }
        }
    };
    prepare_move(
        ctx,
        key,
        MoveSpec {
            from,
            to: next(from, base, from.root)?,
            previous: Some(target.clone()),
            target,
            upstream: None,
            preparation: None,
        },
        admission,
    )
}

pub(in crate::repository::branch_switch) fn draft(
    project: &Path,
    source: &str,
    key: &str,
) -> Result<SelectionReceipt> {
    check_key(key)?;
    check_key(source)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        return if matches!(&prior.operation, Operation::ShelfPrepare { source: saved, .. } if saved == source)
        {
            Ok(prior)
        } else {
            Err(Error::RequestKeyReuse(key.to_owned()))
        };
    }
    require_no_pending(&ctx.repo.connection, Some(ctx.repo.worktree))?;
    require_no_draft(&ctx.repo.connection, ctx.repo.worktree)?;
    let (from, attached) = ctx.repo.branch_context()?;
    let name = attached.ok_or_else(|| invalid("attach a branch before applying a shelf"))?;
    history::require_clean_selection(&ctx.repo.connection, from)?;
    let (shelf, base) = require_shelf_descendant(&ctx.repo.connection, source, from)?;
    let composition =
        delta::compose_source(&ctx.repo, [base, from.root, shelf.root], source_limits())?;
    let merged = composition.merged;
    if !merged.unresolved {
        return Err(invalid(
            "shelf is conflict-free; use shelf apply KEY without --prepare",
        ));
    }
    let records = composition.for_draft(&ctx.repo)?;
    ctx.guard(&ctx.repo.connection)?;
    ctx.repo.publish(
        from.generation,
        key,
        records,
        Mutation::ShelfPrepare {
            name: &name,
            source,
            root: merged.root,
        },
    )
}

fn prepare_finish(ctx: &mut Context, preparation: &str, key: &str) -> Result<Prepared> {
    check_key(preparation)?;
    let from = ctx.repo.status()?;
    let draft = require_draft(
        &ctx.repo.connection,
        ctx.repo.worktree,
        preparation,
        from,
        Some(DraftKind::Shelf),
    )?;
    let Operation::ShelfPrepare { name, source } = draft.operation else {
        return Err(invalid("not a shelf preparation"));
    };
    let basis = draft.before.root;
    if from.root == basis {
        return Err(invalid(
            "resolution has no live changes; cancel the shelf preparation instead",
        ));
    }
    let (saved, base) = super::super::shelf::read_shelf(&ctx.repo.connection, &source)?;
    let files = delta::finish_retained_move(
        &ctx.repo,
        [basis, from.root, base, saved.root, draft.after.root],
        source_limits(),
        "resolve all saved shelf conflicts before finishing",
    )?;
    prepare_move(
        ctx,
        key,
        MoveSpec {
            from,
            to: next(from, switch_revision(from)?, basis)?,
            previous: Some(name.clone()),
            target: name,
            upstream: None,
            preparation: Some(preparation.to_owned()),
        },
        Admission::CheckedShelfApply { source, files },
    )
}
