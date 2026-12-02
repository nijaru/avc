use super::*;

pub(in crate::repository::branch_switch) enum Request<'a> {
    Save(&'a CaptureScope),
    Apply(&'a str),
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
            (Operation::ShelfApply { source: saved, .. }, Request::Apply(source)) => {
                saved == source
            }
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
                let mut engine = ctx.repo.load_roots([base_root, from.root, saved.root])?;
                let retained = engine.objects().map(|(id, _)| id).collect();
                let merged = engine.merge(
                    base_root,
                    from.root,
                    saved.root,
                    crate::engine::MergeBudget::default(),
                )?;
                if merged.unresolved {
                    return Err(invalid(
                        "shelf conflicts with changes committed since it was saved; no files changed",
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
                return Err(invalid(
                    if scope.mode() == crate::capture::CaptureMode::Tracked {
                        "no modified tracked paths to shelve"
                    } else {
                        "no changes to shelve in the selected paths"
                    },
                ));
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

fn prepare_shelf_objects(
    repo: &Repository,
    engine: &Engine,
    retained: &BTreeSet<Id>,
    owning: BTreeSet<Id>,
) -> Result<Vec<(Id, Vec<u8>)>> {
    if owning.iter().any(|id| id.kind == crate::CONFLICT_KIND) {
        return Err(invalid("shelf source contains unresolved conflicts"));
    }
    let records = owning
        .difference(retained)
        .map(|&id| Ok((id, encode_bounded(engine.object(id)?)?)))
        .collect::<Result<_>>()?;
    repo.prepare_objects(records)
}
