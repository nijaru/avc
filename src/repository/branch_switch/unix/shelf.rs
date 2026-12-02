use super::*;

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
    let (engine, plan, records) = match request {
        Request::Apply(source) => {
            let (saved, base_root) = super::super::shelf::read_shelf(&ctx.repo.connection, source)?;
            if saved.state == ShelfState::Pending {
                return Err(invalid("finish or abort the pending shelf save first"));
            }
            let (engine, root, records) = if saved.base == base {
                let engine = ctx.repo.load_roots([from.root, saved.root])?;
                (engine, saved.root, Vec::new())
            } else {
                if !history::owns_revision(&ctx.repo.connection, base, saved.base)? {
                    return Err(invalid(
                        "the current revision does not descend from the shelf's exact authored base",
                    ));
                }
                let (engine, retained, merged) = compose(&ctx.repo, from, base_root, saved.root)?;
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
                let owning = engine.verify_bounded_roots(
                    [from.root, merged.root],
                    limits(),
                    MAX_OBJECT_BYTES,
                )?;
                let records = prepare_shelf_objects(&ctx.repo, &engine, &retained, owning)?;
                (engine, merged.root, records)
            };
            (
                engine,
                ShelfPlan::Apply {
                    source: saved.key,
                    root,
                },
                records,
            )
        }
        Request::Finish(_) => unreachable!("handled before requiring an authored selection"),
        Request::Save(scope) => {
            let mut engine = ctx.repo.load_root(from.root)?;
            let retained: BTreeSet<_> = engine.objects().map(|(id, _)| id).collect();
            let (observed, owning) = crate::capture::observe_reversible(
                &mut engine,
                from.root,
                &ctx.directory,
                scope.paths(),
                scope.mode(),
            )?;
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
            let records = prepare_shelf_objects(&ctx.repo, &engine, &retained, owning)?;
            (
                engine,
                ShelfPlan::Save {
                    root: observed.root,
                    scope: scope.shelf_scope(),
                },
                records,
            )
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
        Admission::Shelf {
            engine,
            plan,
            records,
        },
    )
}

fn compose(
    repo: &Repository,
    from: Selection,
    base: Id,
    shelf: Id,
) -> Result<(Engine, BTreeSet<Id>, crate::engine::Merged)> {
    let mut engine = repo.load_roots([base, from.root, shelf])?;
    let retained = engine.objects().map(|(id, _)| id).collect();
    let merged = engine.merge(
        base,
        from.root,
        shelf,
        crate::engine::MergeBudget::default(),
    )?;
    Ok((engine, retained, merged))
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
    let (engine, retained, merged) = compose(&ctx.repo, from, base, shelf.root)?;
    if !merged.unresolved {
        return Err(invalid(
            "shelf is conflict-free; use shelf apply KEY without --prepare",
        ));
    }
    let owning =
        engine.verify_bounded_roots([from.root, merged.root], limits(), MAX_OBJECT_BYTES)?;
    let records = new_records(&ctx.repo, &engine, &retained, owning)?;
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
    let engine = ctx.repo.load_roots([basis, from.root])?;
    if engine
        .objects()
        .any(|(id, _)| id.kind == crate::CONFLICT_KIND)
    {
        return Err(invalid(
            "resolve all saved shelf conflicts before finishing",
        ));
    }
    // A surviving resolution does not repair damage to the retained inputs.
    let (saved, base) = super::super::shelf::read_shelf(&ctx.repo.connection, &source)?;
    ctx.repo.verify_graph(
        [base, saved.root, draft.after.root, from.root],
        limits(),
        |_| Ok(None),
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
        Admission::Shelf {
            engine,
            plan: ShelfPlan::Apply {
                source,
                root: from.root,
            },
            records: Vec::new(),
        },
    )
}

fn prepare_shelf_objects(
    repo: &Repository,
    engine: &Engine,
    retained: &BTreeSet<Id>,
    owning: BTreeSet<Id>,
) -> Result<Vec<(Id, Vec<u8>)>> {
    if owning.iter().any(|id| id.kind == crate::CONFLICT_KIND) {
        return Err(invalid("shelf source contains unresolved conflicts"));
    }
    new_records(repo, engine, retained, owning)
}

fn new_records(
    repo: &Repository,
    engine: &Engine,
    retained: &BTreeSet<Id>,
    owning: BTreeSet<Id>,
) -> Result<Vec<(Id, Vec<u8>)>> {
    let records = owning
        .difference(retained)
        .map(|&id| Ok((id, encode_bounded(engine.object(id)?)?)))
        .collect::<Result<_>>()?;
    repo.prepare_objects(records)
}
