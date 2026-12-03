use super::*;
use crate::{
    capture::workspace::{Binding, DeltaBudget, Destination, Identity, Stage, Workspace},
    engine::Difference,
    git::GitHistorySource,
};
use std::fmt::Write as _;

mod delta;
pub(super) mod restore;
pub(super) mod shelf;

#[cfg(test)]
mod tests;

struct Context {
    directory: PathBuf,
    primary: PathBuf,
    database: Identity,
    workspace: Workspace,
    repo: Repository,
}

impl Context {
    fn open(project: &Path) -> Result<Self> {
        let directory = project.canonicalize()?;
        let workspace = Workspace::lock(&directory)?;
        let target = OpenTarget::resolve(&directory)?;
        let primary = target.primary.clone();
        let database = worktree::database_identity(&primary)?;
        let repo = Repository::open_target(target)?;
        let ctx = Self {
            directory,
            primary,
            database,
            workspace,
            repo,
        };
        ctx.guard(&ctx.repo.connection)?;
        Ok(ctx)
    }

    fn guard(&self, connection: &Connection) -> Result<()> {
        guard(
            &self.workspace,
            &self.directory,
            &self.primary,
            self.database,
            connection,
            self.repo.worktree,
        )
    }

    fn physical_scope(&self) -> [Identity; 3] {
        let [root, admin] = self.workspace.ids();
        [root, admin, self.database]
    }

    fn physical(&self, stage: &Stage) -> [u8; 64] {
        let [root, admin, database] = self.physical_scope();
        *[root, admin, database, stage.id()]
            .as_flattened()
            .first_chunk::<64>()
            .expect("four identities")
    }

    fn pending_plan(&self) -> Result<Option<Plan>> {
        let Some(key) = self
            .repo
            .connection
            .query_row(
                "SELECT request_key FROM branch_switches WHERE worktree = ?1 AND state = 0",
                [self.repo.worktree],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let (plan, state) = Plan::read(&self.repo.connection, &key)?;
        if state != 0 {
            return Err(invalid("workspace move is no longer pending"));
        }
        if &plan.physical[..48] != self.physical_scope().as_flattened() {
            return Err(invalid(
                "pending switch belongs to a different physical worktree or store",
            ));
        }
        plan.require_context(&self.repo.connection)?;
        Ok(Some(plan))
    }

    fn pending(&self) -> Result<Plan> {
        let plan = self
            .pending_plan()?
            .ok_or_else(|| invalid("no pending branch switch in this directory"))?;
        durability_fence(&self.repo.connection)?;
        Ok(plan)
    }

    fn open_plan_stage(&self, plan: &Plan) -> Result<Stage> {
        let stage = self.workspace.open_stage(&stage_name(&plan.key))?;
        if plan.physical != self.physical(&stage) {
            return Err(invalid("switch escrow was replaced"));
        }
        Ok(stage)
    }
}

fn guard(
    workspace: &Workspace,
    directory: &Path,
    primary: &Path,
    database: Identity,
    connection: &Connection,
    owner: i64,
) -> Result<()> {
    workspace.guard()?;
    let visible = OpenTarget::resolve(directory)?;
    if visible.primary != primary
        || visible.worktree(connection)? != owner
        || worktree::database_identity(primary)? != database
    {
        return Err(invalid("branch switch worktree or store changed"));
    }
    Ok(())
}

fn stage_name(key: &str) -> String {
    format!("switch-{key}")
}

pub(super) fn start(
    project: &Path,
    target: &BranchName,
    key: &str,
) -> Result<Option<SelectionReceipt>> {
    check_key(key)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        if matches!(&prior.operation, Operation::BranchSwitch { name } if name == target) {
            return Ok(Some(prior));
        }
        return Err(Error::RequestKeyReuse(key.to_owned()));
    }
    require_no_pending(&ctx.repo.connection, Some(ctx.repo.worktree))?;
    require_no_draft(&ctx.repo.connection, ctx.repo.worktree)?;
    let (from, previous) = ctx.repo.branch_context()?;
    if previous.as_ref() == Some(target) {
        return Ok(None);
    }
    prepare(&mut ctx, target, key, from, previous)?
        .apply(&mut ctx)
        .map(Some)
}

pub(super) fn pin_native(project: &Path) -> Result<BranchAdvanceBasis> {
    pin_pull(&Context::open(project)?)
}

fn pin_pull(ctx: &Context) -> Result<BranchAdvanceBasis> {
    require_no_pending(&ctx.repo.connection, Some(ctx.repo.worktree))?;
    let (from, branch) = ctx.repo.branch_context()?;
    require_no_draft(&ctx.repo.connection, ctx.repo.worktree)?;
    let branch = branch.ok_or_else(|| invalid("attach a branch before pulling"))?;
    history::require_clean_selection(&ctx.repo.connection, from)?;
    Ok(BranchAdvanceBasis {
        physical: *ctx
            .physical_scope()
            .as_flattened()
            .first_chunk::<48>()
            .expect("three identities"),
        worktree: ctx.repo.worktree,
        from,
        branch,
    })
}

fn require_pull_basis(
    ctx: &Context,
    pin: &BranchAdvanceBasis,
    from: Selection,
    branch: Option<&BranchName>,
) -> Result<()> {
    require_pull_worktree(ctx, pin)?;
    if branch != Some(&pin.branch) || from != pin.from {
        return Err(invalid(
            "the branch or working directory changed during fetch; no branch advance was attempted",
        ));
    }
    Ok(())
}

fn require_pull_worktree(ctx: &Context, pin: &BranchAdvanceBasis) -> Result<()> {
    if ctx.physical_scope().as_flattened() != pin.physical || ctx.repo.worktree != pin.worktree {
        return Err(invalid("the working directory changed during fetch"));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum Integration<'a> {
    FastForward(Option<&'a BranchAdvanceBasis>),
    Merge {
        basis: &'a BranchAdvanceBasis,
        author: &'a str,
        message: &'a str,
        save_conflicts: bool,
    },
    Replay {
        basis: &'a BranchAdvanceBasis,
        save_conflicts: bool,
    },
}

impl<'a> Integration<'a> {
    fn basis(self) -> Option<&'a BranchAdvanceBasis> {
        match self {
            Self::FastForward(basis) => basis,
            Self::Merge { basis, .. } | Self::Replay { basis, .. } => Some(basis),
        }
    }
}

pub(super) fn advance_native(
    project: &Path,
    revision: Id,
    key: &str,
    integration: Integration<'_>,
) -> Result<Option<SelectionReceipt>> {
    check_key(key)?;
    if let Integration::Merge {
        author, message, ..
    } = integration
    {
        history::validate_authoring(author, message)?;
    }
    let basis = integration.basis();
    let mut ctx = Context::open(project)?;
    if let Some(pin) = basis {
        require_pull_worktree(&ctx, pin)?;
    }
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        if matches!(&prior.operation, Operation::BranchAdvance { name }
            if basis.is_none_or(|pin| pin.branch == *name && pin.from == prior.before))
            && prior.after.revision == Some(revision)
        {
            return Ok(Some(prior));
        }
        let matches = match integration {
            Integration::FastForward(_) => false,
            Integration::Merge {
                basis: pin,
                author,
                message,
                save_conflicts,
            } => {
                (save_conflicts
                    && matches!(&prior.operation, Operation::MergePrepare { name, parent, .. }
                        if *parent == revision && *name == pin.branch && prior.before == pin.from))
                    || matches_merge_receipt(&ctx, &prior, revision, author, message, basis)?
            }
            Integration::Replay {
                basis: pin,
                save_conflicts,
            } => matches_pull_replay_receipt(&ctx.repo, &prior, revision, pin, save_conflicts)?,
        };
        if matches {
            return Ok(Some(prior));
        }
        return Err(Error::RequestKeyReuse(key.to_owned()));
    }
    let prepared = match (prepare_native(&mut ctx, revision, key, basis), integration) {
        (
            Err(Error::NotFastForward),
            Integration::Merge {
                basis,
                author,
                message,
                save_conflicts,
            },
        ) => {
            let Some(candidate) = compose_merge(&ctx, revision, Some(basis))? else {
                return Ok(None);
            };
            if save_conflicts && candidate.source.merged.unresolved {
                return save_merge_draft(&mut ctx, candidate, key).map(Some);
            }
            Some(prepare_clean_merge(
                &mut ctx, candidate, key, author, message,
            )?)
        }
        (
            Err(Error::NotFastForward),
            Integration::Replay {
                basis: pin,
                save_conflicts,
            },
        ) => return pull_replay(&mut ctx, revision, key, pin, save_conflicts).map(Some),
        (result, _) => result?,
    };
    prepared.map(|move_| move_.apply(&mut ctx)).transpose()
}

fn matches_pull_replay_receipt(
    repo: &Repository,
    prior: &SelectionReceipt,
    revision: Id,
    pin: &BranchAdvanceBasis,
    save_conflicts: bool,
) -> Result<bool> {
    if pin.from != prior.before {
        return Ok(false);
    }
    let base = match &prior.operation {
        Operation::RestackHere {
            branch,
            base,
            onto,
            preparation: None,
            ..
        } if pin.branch == *branch && *onto == revision => *base,
        Operation::ReplayPrepare { name, draft }
            if save_conflicts
                && pin.branch == *name
                && draft.git.is_none()
                && draft.previous.is_none()
                && draft.checkpoint.onto == revision =>
        {
            draft.checkpoint.base
        }
        _ => return Ok(false),
    };
    Ok(base
        == repo
            .merge_base(switch_revision(pin.from)?, revision)?
            .revision)
}

fn pull_replay_basis(
    ctx: &Context,
    revision: Id,
    pin: &BranchAdvanceBasis,
) -> Result<(Selection, BranchName, Id)> {
    let (from, target) = restack_basis(&ctx.repo, None)?;
    require_pull_basis(ctx, pin, from, Some(&target))?;
    let base = ctx
        .repo
        .merge_base(switch_revision(from)?, revision)?
        .revision;
    Ok((from, target, base))
}

fn pull_replay(
    ctx: &mut Context,
    revision: Id,
    key: &str,
    pin: &BranchAdvanceBasis,
    save_conflicts: bool,
) -> Result<SelectionReceipt> {
    let (from, target, base) = pull_replay_basis(ctx, revision, pin)?;
    if !save_conflicts {
        return restack_at(ctx, from, target, base, revision, key)?.apply(ctx);
    }
    match ctx.repo.prepare_replay_until_conflict(
        switch_revision(from)?,
        base,
        revision,
        StagedObjects::default(),
        None,
    )? {
        restack::ReplayProgress::Complete(replay) => {
            prepare_replay_move(ctx, key, None, from, target, None, replay)?.apply(ctx)
        }
        restack::ReplayProgress::Blocked {
            checkpoint,
            candidate,
            objects,
        } => save_native_replay_checkpoint(ctx, from, &target, key, checkpoint, candidate, objects),
    }
}

fn prepare_native(
    ctx: &mut Context,
    revision: Id,
    key: &str,
    basis: Option<&BranchAdvanceBasis>,
) -> Result<Option<Prepared>> {
    require_no_pending(&ctx.repo.connection, Some(ctx.repo.worktree))?;
    let (from, branch) = ctx.repo.branch_context()?;
    require_no_draft(&ctx.repo.connection, ctx.repo.worktree)?;
    if let Some(pin) = basis {
        require_pull_basis(ctx, pin, from, branch.as_ref())?;
    }
    let target = branch.ok_or_else(|| invalid("attach a branch before advancing it"))?;
    if revision.kind != crate::REVISION_KIND {
        return Err(invalid("branch advance requires an exact revision ID"));
    }
    let current = switch_revision(from)?;
    if revision == current {
        return Ok(None);
    }
    history::require_clean_selection(&ctx.repo.connection, from)?;
    let mut graph_limits = limits();
    graph_limits.bytes = usize::MAX;
    let graph = ctx
        .repo
        .verify_graph([revision], graph_limits, |_| Ok(None))?;
    if !graph.contains(&current) {
        if basis.is_some()
            && ctx
                .repo
                .verify_graph([current], graph_limits, |_| Ok(None))?
                .contains(&revision)
        {
            return Ok(None);
        }
        return Err(Error::NotFastForward);
    }
    let to = next(from, revision, ctx.repo.revision(revision)?.root)?;
    prepare_move(
        ctx,
        key,
        MoveSpec {
            from,
            to,
            previous: Some(target.clone()),
            target,
            upstream: None,
            preparation: None,
        },
        Admission::Retained,
    )
    .map(Some)
}

pub(super) fn restack_native(
    project: &Path,
    base: Id,
    onto: Id,
    expected_generation: Option<u64>,
    key: &str,
) -> Result<SelectionReceipt> {
    check_key(key)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        if expected_generation.is_none_or(|expected| expected == prior.before.generation)
            && matches!(&prior.operation, Operation::RestackHere {
                base: old, onto: new, preparation: None, ..
            } if *old == base && *new == onto)
        {
            return Ok(prior);
        }
        return Err(Error::RequestKeyReuse(key.to_owned()));
    }
    prepare_restack(&mut ctx, base, onto, expected_generation, key)?.apply(&mut ctx)
}

fn prepare_restack(
    ctx: &mut Context,
    base: Id,
    onto: Id,
    expected_generation: Option<u64>,
    key: &str,
) -> Result<Prepared> {
    let (from, target) = restack_basis(&ctx.repo, expected_generation)?;
    restack_at(ctx, from, target, base, onto, key)
}

fn restack_at(
    ctx: &mut Context,
    from: Selection,
    target: BranchName,
    base: Id,
    onto: Id,
    key: &str,
) -> Result<Prepared> {
    let replay = ctx
        .repo
        .prepare_restack_here(switch_revision(from)?, base, onto)?;
    prepare_replay_move(ctx, key, None, from, target, None, replay)
}

fn restack_basis(
    repo: &Repository,
    expected_generation: Option<u64>,
) -> Result<(Selection, BranchName)> {
    require_no_pending(&repo.connection, Some(repo.worktree))?;
    let (from, attached) = repo.branch_context()?;
    require_no_draft(&repo.connection, repo.worktree)?;
    if let Some(expected) = expected_generation
        && from.generation != expected
    {
        return Err(Error::Stale {
            expected,
            actual: from.generation,
        });
    }
    let target = attached.ok_or_else(|| invalid("attach a branch before restacking it"))?;
    history::require_clean_selection(&repo.connection, from)?;
    Ok((from, target))
}

pub(super) fn draft_restack(
    project: &Path,
    base: Id,
    onto: Id,
    expected_generation: Option<u64>,
    key: &str,
) -> Result<SelectionReceipt> {
    check_key(key)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        return if matches!(&prior.operation, Operation::ReplayPrepare { draft, .. }
            if draft.git.is_none() && draft.previous.is_none() && draft.checkpoint.base == base && draft.checkpoint.onto == onto)
            && expected_generation.is_none_or(|expected| expected == prior.before.generation)
        {
            Ok(prior)
        } else {
            Err(Error::RequestKeyReuse(key.to_owned()))
        };
    }
    let (from, target) = restack_basis(&ctx.repo, expected_generation)?;
    let restack::ReplayProgress::Blocked {
        checkpoint,
        candidate,
        objects,
    } = ctx.repo.prepare_replay_until_conflict(
        switch_revision(from)?,
        base,
        onto,
        StagedObjects::default(),
        None,
    )?
    else {
        return Err(invalid("restack is conflict-free; omit --prepare"));
    };
    save_native_replay_checkpoint(&mut ctx, from, &target, key, checkpoint, candidate, objects)
}

fn save_native_replay_checkpoint(
    ctx: &mut Context,
    from: Selection,
    target: &BranchName,
    key: &str,
    checkpoint: restack::ReplayCheckpoint,
    candidate: Id,
    objects: StagedObjects,
) -> Result<SelectionReceipt> {
    let draft = ReplayDraft {
        git: None,
        checkpoint,
        previous: None,
    };
    publish_replay_checkpoint(
        ctx,
        from,
        target,
        key,
        &draft,
        candidate,
        Install::Replay(objects, None),
    )
}

pub(super) fn merge_native(
    project: &Path,
    parent: Id,
    author: &str,
    message: &str,
    key: &str,
) -> Result<Option<SelectionReceipt>> {
    check_key(key)?;
    history::validate_authoring(author, message)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        if matches_merge_receipt(&ctx, &prior, parent, author, message, None)? {
            return Ok(Some(prior));
        }
        return Err(Error::RequestKeyReuse(key.to_owned()));
    }
    let Some(candidate) = compose_merge(&ctx, parent, None)? else {
        return Ok(None);
    };
    prepare_clean_merge(&mut ctx, candidate, key, author, message)?
        .apply(&mut ctx)
        .map(Some)
}

fn matches_merge_receipt(
    ctx: &Context,
    prior: &SelectionReceipt,
    parent: Id,
    author: &str,
    message: &str,
    basis: Option<&BranchAdvanceBasis>,
) -> Result<bool> {
    if !matches!(&prior.operation,
        Operation::BranchMerge { name, parent: observed, preparation: None }
        if *observed == parent && basis.is_none_or(|pin| pin.branch == *name && pin.from == prior.before)
    ) {
        return Ok(false);
    }
    history::authoring_matches(
        &ctx.repo.connection,
        prior,
        author,
        message,
        Authoring::Merge { parent },
    )
}

pub(super) fn apply_change(
    project: &Path,
    change: ChangeEdit,
    author: &str,
    message: &str,
    key: &str,
) -> Result<SelectionReceipt> {
    check_key(key)?;
    history::validate_authoring(author, message)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        let recorded = match prior.operation {
            Operation::BranchPick {
                picked,
                preparation: None,
                ..
            } => Some(ChangeEdit::Pick(picked)),
            Operation::BranchRevert {
                reverted,
                preparation: None,
                ..
            } => Some(ChangeEdit::Revert(reverted)),
            _ => None,
        };
        if recorded == Some(change)
            && history::authoring_matches(
                &ctx.repo.connection,
                &prior,
                author,
                message,
                Authoring::Commit,
            )?
        {
            return Ok(prior);
        }
        return Err(Error::RequestKeyReuse(key.to_owned()));
    }
    prepare_change(&mut ctx, change, author, message, key)?.apply(&mut ctx)
}

fn prepare_change(
    ctx: &mut Context,
    change: ChangeEdit,
    author: &str,
    message: &str,
    key: &str,
) -> Result<Prepared> {
    let (candidate, unresolved) = compose_change(&ctx.repo, change)?;
    if unresolved {
        return Err(invalid(match change {
            ChangeEdit::Pick(_) => {
                "cherry-pick has conflicts; no selection or files changed. Use cherry-pick --prepare REVISION"
            }
            ChangeEdit::Revert(_) => {
                "revert has conflicts; no selection or files changed. Use revert --prepare REVISION"
            }
        }));
    }
    prepare_change_move(ctx, key, candidate, None, author, message)
}

fn compose_change(repo: &Repository, change: ChangeEdit) -> Result<(ChangeMove, bool)> {
    require_no_pending(&repo.connection, Some(repo.worktree))?;
    require_no_draft(&repo.connection, repo.worktree)?;
    let (from, branch) = repo.branch_context()?;
    let target = branch.ok_or_else(|| {
        invalid(match change {
            ChangeEdit::Pick(_) => "attach a branch before cherry-picking",
            ChangeEdit::Revert(_) => "attach a branch before reverting",
        })
    })?;
    let head = switch_revision(from)?;
    history::require_clean_selection(&repo.connection, from)?;
    let (parent_root, revision) = change.endpoints(&repo.connection, head)?;
    let (before, after) = if change.is_inverse() {
        (revision.root, parent_root)
    } else {
        (parent_root, revision.root)
    };
    let mut engine = repo.load_roots([before, from.root, after])?;
    let merged = engine.merge(
        before,
        from.root,
        after,
        crate::engine::MergeBudget::default(),
    )?;
    if merged.root == from.root {
        return Err(invalid(match change {
            ChangeEdit::Pick(_) => "cherry-pick would leave the source unchanged",
            ChangeEdit::Revert(_) => "revert would leave the source unchanged",
        }));
    }
    Ok((
        ChangeMove {
            from,
            target,
            edit: change,
            root: merged.root,
            engine,
        },
        merged.unresolved,
    ))
}

fn prepare_clean_merge(
    ctx: &mut Context,
    candidate: MergeCandidate,
    key: &str,
    author: &str,
    message: &str,
) -> Result<Prepared> {
    if candidate.source.merged.unresolved {
        return Err(invalid(
            "merge has unresolved conflicts; no files or selection changed. Use merge --prepare REVISION to save the candidate for resolution",
        ));
    }
    let files = candidate.source.for_move(&ctx.repo)?;
    prepare_checked_merge(ctx, key, candidate.here, files, None, author, message)
}

struct MergeCandidate {
    base: Id,
    here: MergeHere,
    source: delta::ComposedSource,
}

struct MergeHere {
    from: Selection,
    target: BranchName,
    parent: Id,
}

#[derive(Clone, Copy)]
enum MoveHistory {
    Merge(Id),
    Change(ChangeEdit),
}

struct ChangeMove {
    from: Selection,
    target: BranchName,
    edit: ChangeEdit,
    root: Id,
    engine: Engine,
}

fn history_limits() -> Limits {
    Limits {
        bytes: usize::MAX,
        ..limits()
    }
}

fn compose_merge(
    ctx: &Context,
    parent: Id,
    basis: Option<&BranchAdvanceBasis>,
) -> Result<Option<MergeCandidate>> {
    let repo = &ctx.repo;
    require_no_pending(&repo.connection, Some(repo.worktree))?;
    require_no_draft(&repo.connection, repo.worktree)?;
    let (from, branch) = repo.branch_context()?;
    if let Some(pin) = basis {
        require_pull_basis(ctx, pin, from, branch.as_ref())?;
    }
    let target = branch.ok_or_else(|| invalid("attach a branch before merging"))?;
    let head = switch_revision(from)?;
    history::require_clean_selection(&repo.connection, from)?;
    let base = repo.merge_base(head, parent)?;
    if base.revision == parent {
        repo.verify_graph([head], history_limits(), |_| Ok(None))?;
        return Ok(None);
    }
    if base.revision == head {
        return Err(invalid(
            "the requested revision is a fast-forward; use branch advance",
        ));
    }
    let source = delta::compose_source(repo, [base.root, from.root, base.right_root], limits())?;
    Ok(Some(MergeCandidate {
        base: base.revision,
        here: MergeHere {
            from,
            target,
            parent,
        },
        source,
    }))
}

pub(super) fn draft_merge(project: &Path, parent: Id, key: &str) -> Result<SelectionReceipt> {
    check_key(key)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        return match prior.operation {
            Operation::MergePrepare {
                parent: recorded, ..
            } if recorded == parent => Ok(prior),
            _ => Err(Error::RequestKeyReuse(key.to_owned())),
        };
    }
    let candidate = compose_merge(&ctx, parent, None)?
        .ok_or_else(|| invalid("branch already contains the requested revision"))?;
    if !candidate.source.merged.unresolved {
        return Err(invalid(
            "merge is conflict-free; use merge REVISION -m MESSAGE",
        ));
    }
    save_merge_draft(&mut ctx, candidate, key)
}

fn save_merge_draft(
    ctx: &mut Context,
    candidate: MergeCandidate,
    key: &str,
) -> Result<SelectionReceipt> {
    let MergeCandidate { base, here, source } = candidate;
    let root = source.merged.root;
    let records = source.for_draft(&ctx.repo)?;
    ctx.guard(&ctx.repo.connection)?;
    ctx.repo.publish(
        here.from.generation,
        key,
        records,
        Mutation::MergePrepare {
            name: &here.target,
            base,
            parent: here.parent,
            root,
        },
    )
}

pub(super) fn draft_change(
    project: &Path,
    edit: ChangeEdit,
    key: &str,
) -> Result<SelectionReceipt> {
    check_key(key)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        let recorded = match prior.operation {
            Operation::PickPrepare { picked, .. } => Some(ChangeEdit::Pick(picked)),
            Operation::RevertPrepare { reverted, .. } => Some(ChangeEdit::Revert(reverted)),
            _ => None,
        };
        return if recorded == Some(edit) {
            Ok(prior)
        } else {
            Err(Error::RequestKeyReuse(key.to_owned()))
        };
    }
    let (candidate, unresolved) = compose_change(&ctx.repo, edit)?;
    if !unresolved {
        return Err(invalid(match edit {
            ChangeEdit::Pick(_) => {
                "cherry-pick is conflict-free; use cherry-pick REVISION -m MESSAGE"
            }
            ChangeEdit::Revert(_) => "revert is conflict-free; use revert REVISION -m MESSAGE",
        }));
    }
    ctx.repo.verify_graph(
        [switch_revision(candidate.from)?, edit.revision()],
        history_limits(),
        |_| Ok(None),
    )?;
    save_change_draft(&mut ctx, candidate, key)
}

fn save_change_draft(
    ctx: &mut Context,
    movement: ChangeMove,
    key: &str,
) -> Result<SelectionReceipt> {
    let ChangeMove {
        from,
        target,
        root,
        engine,
        edit,
    } = movement;
    let records = collect_closure([root], |id| encode_bounded(engine.object(id)?))?;
    engine.verify(root, limits())?;
    let records = ctx.repo.prepare_objects(records)?;
    let mutation = Mutation::ChangePrepare {
        name: &target,
        edit,
        root,
    };
    ctx.guard(&ctx.repo.connection)?;
    ctx.repo.publish(from.generation, key, records, mutation)
}

pub(super) fn finish_draft(
    project: &Path,
    preparation: &str,
    author: &str,
    message: &str,
    key: &str,
    kind: DraftKind,
) -> Result<SelectionReceipt> {
    check_key(key)?;
    check_key(preparation)?;
    history::validate_authoring(author, message)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        let matching = match (&prior.operation, kind) {
            (
                Operation::BranchMerge {
                    parent,
                    preparation: Some(prepared),
                    ..
                },
                DraftKind::Merge,
            ) if prepared == preparation => Some(Authoring::Merge { parent: *parent }),
            (
                Operation::BranchPick {
                    preparation: Some(prepared),
                    ..
                },
                DraftKind::Pick,
            )
            | (
                Operation::BranchRevert {
                    preparation: Some(prepared),
                    ..
                },
                DraftKind::Revert,
            ) if prepared == preparation => Some(Authoring::Commit),
            _ => None,
        };
        if let Some(authoring) = matching
            && history::authoring_matches(&ctx.repo.connection, &prior, author, message, authoring)?
        {
            return Ok(prior);
        }
        return Err(Error::RequestKeyReuse(key.to_owned()));
    }
    prepare_resolution(&mut ctx, preparation, author, message, key, kind)?.apply(&mut ctx)
}

fn prepare_resolution(
    ctx: &mut Context,
    preparation: &str,
    author: &str,
    message: &str,
    key: &str,
    kind: DraftKind,
) -> Result<Prepared> {
    require_no_pending(&ctx.repo.connection, Some(ctx.repo.worktree))?;
    let from = ctx.repo.status()?;
    let draft = require_draft(
        &ctx.repo.connection,
        ctx.repo.worktree,
        preparation,
        from,
        Some(kind),
    )?;
    let (target, edit) = match draft.operation {
        Operation::MergePrepare { name, parent, .. } => {
            let files = delta::finish_retained_move(
                &ctx.repo,
                [draft.before.root, from.root, draft.after.root],
                limits(),
                "merge still has unresolved conflicts; inspect with avc show and resolve the saved source",
            )?;
            return prepare_checked_merge(
                ctx,
                key,
                MergeHere {
                    from,
                    target: name,
                    parent,
                },
                files,
                Some(preparation.to_owned()),
                author,
                message,
            );
        }
        Operation::PickPrepare { name, picked } => (name, ChangeEdit::Pick(picked)),
        Operation::RevertPrepare { name, reverted } => (name, ChangeEdit::Revert(reverted)),
        _ => return Err(invalid("invalid integration preparation kind")),
    };
    if from.root == draft.before.root {
        return Err(invalid(match edit {
            ChangeEdit::Pick(_) => {
                "cherry-pick would leave the source unchanged; use cherry-pick --cancel"
            }
            ChangeEdit::Revert(_) => "revert would leave the source unchanged; use revert --cancel",
        }));
    }
    let engine = ctx.repo.load_roots([draft.before.root, from.root])?;
    prepare_change_move(
        ctx,
        key,
        ChangeMove {
            from,
            target,
            edit,
            root: from.root,
            engine,
        },
        Some(preparation.to_owned()),
        author,
        message,
    )
}

fn prepare_checked_merge(
    ctx: &mut Context,
    key: &str,
    here: MergeHere,
    files: delta::CheckedMove,
    preparation: Option<String>,
    author: &str,
    message: &str,
) -> Result<Prepared> {
    let MergeHere {
        from,
        target,
        parent,
    } = here;
    let (tip, raw) = history::prepare(
        &ctx.repo.connection,
        Selection {
            root: files.root,
            ..from
        },
        author,
        message,
        Authoring::Merge { parent },
    )?;
    let revision = Object::decode(tip, &raw)?;
    // Verify the complete ordered history. The sorted overlay contains only
    // new reachable records; everything else must authenticate in the store.
    ctx.repo.verify_graph([tip], history_limits(), |id| {
        if id == tip {
            return Ok(Some(Cow::Borrowed(&revision)));
        }
        let Ok(index) = files.records.binary_search_by_key(&id, |row| row.0) else {
            return Ok(None);
        };
        Ok(Some(Cow::Owned(Object::decode(
            id,
            &files.records[index].1,
        )?)))
    })?;
    let revision = ctx.repo.prepare_objects(BTreeMap::from([(tip, raw)]))?;
    prepare_move(
        ctx,
        key,
        MoveSpec {
            from,
            to: next(from, tip, files.root)?,
            previous: Some(target.clone()),
            target,
            upstream: None,
            preparation,
        },
        Admission::CheckedMerge {
            parent,
            files,
            revision,
        },
    )
}

fn prepare_change_move(
    ctx: &mut Context,
    key: &str,
    movement: ChangeMove,
    preparation: Option<String>,
    author: &str,
    message: &str,
) -> Result<Prepared> {
    let ChangeMove {
        from,
        target,
        edit,
        root,
        engine,
    } = movement;
    let mut records = collect_closure([root], |id| encode_bounded(engine.object(id)?))?;
    if records.keys().any(|id| id.kind == crate::CONFLICT_KIND) {
        return Err(invalid(match edit {
            ChangeEdit::Pick(_) => {
                "cherry-pick still has unresolved conflicts; inspect with avc show and resolve the saved source"
            }
            ChangeEdit::Revert(_) => {
                "revert still has unresolved conflicts; inspect with avc show and resolve the saved source"
            }
        }));
    }
    let (tip, raw) = history::prepare(
        &ctx.repo.connection,
        Selection { root, ..from },
        author,
        message,
        Authoring::Commit,
    )?;
    // Verify both complete input histories without loading unrelated file data
    // into RAM. A picked revision is evidence, not a parent of the result.
    let revision = Object::decode(tip, &raw)?;
    ctx.repo
        .verify_graph([tip, edit.revision()], history_limits(), |id| {
            if id == tip {
                return Ok(Some(Cow::Borrowed(&revision)));
            }
            match engine.object(id) {
                Ok(object) => Ok(Some(Cow::Borrowed(object))),
                Err(crate::Error::NeedObjects(_)) => Ok(None),
                Err(error) => Err(error.into()),
            }
        })?;
    records.insert(tip, raw);
    let records = ctx.repo.prepare_objects(records)?;
    prepare_move(
        ctx,
        key,
        MoveSpec {
            from,
            to: next(from, tip, root)?,
            previous: Some(target.clone()),
            target,
            upstream: None,
            preparation,
        },
        Admission::Authored {
            history: MoveHistory::Change(edit),
            engine,
            records,
        },
    )
}

pub(super) fn fetch_git_for_pull(
    project: &Path,
    upstream: Option<&RefName>,
    key: &str,
    https: &crate::git::GitHttpsOptions,
) -> Result<GitPullObservation> {
    let (basis, upstream, mut repo) = {
        let ctx = Context::open(project)?;
        let basis = pin_pull(&ctx)?;
        let upstream = match upstream {
            Some(name) => name.clone(),
            None => {
                let route = ctx.repo.default_git_upstream()?.ok_or_else(|| invalid(
                    "no Git upstream configured for this branch; run `avc git upstream use NAME` or pass --upstream",
                ))?;
                require_pull_basis(&ctx, &basis, route.selection, Some(&route.branch))?;
                route.name
            }
        };
        // Keep this open repository, not a second resolution of the path.
        // The workspace lock and descriptors drop before contacting Git.
        (basis, upstream, ctx.repo)
    };
    switch_revision(basis.from)?;
    let (receipt, snapshot) = repo.observe_git_with_snapshot(&upstream, key, https)?;
    Ok(GitPullObservation {
        basis,
        receipt,
        snapshot,
    })
}

pub(super) fn apply_git_pull(
    project: &Path,
    observation: GitPullObservation,
    key: &str,
    https: &crate::git::GitHttpsOptions,
    mode: GitHere<'_>,
) -> Result<Option<SelectionReceipt>> {
    check_key(key)?;
    let mut ctx = Context::open(project)?;
    require_no_pending(&ctx.repo.connection, Some(ctx.repo.worktree))?;
    let GitPullObservation {
        basis,
        receipt,
        snapshot,
    } = observation;
    let source = GitHistorySource::for_observation(https, snapshot.as_ref());
    let read = |ctx: &Context| {
        let (from, target, observed) = git_update::read_basis(&ctx.repo, &receipt.name)?;
        require_pull_basis(ctx, &basis, from, Some(&target))?;
        if receipt.after != observed.tip
            || receipt.operation
                != (RefOperation::RefreshGit {
                    commit: observed.commit,
                })
        {
            return Err(invalid(
                "Git upstream changed after fetch; no branch advance was attempted",
            ));
        }
        Ok((from, target, observed))
    };
    let (from, target, observed) = read(&ctx)?;
    match plan_git_update(&ctx.repo, from, &observed, source, mode)? {
        Some(git_update::GitPullUpdate::Checkpoint(candidate)) => save_git_replay_checkpoint(
            &mut ctx,
            from,
            &target,
            &receipt.name,
            observed.tip,
            key,
            candidate,
        )
        .map(Some),
        Some(update) => prepare_git_move(
            &mut ctx,
            &receipt.name,
            key,
            (from, target, observed),
            update,
        )?
        .apply(&mut ctx)
        .map(Some),
        None => {
            read(&ctx)?;
            Ok(None)
        }
    }
}

pub(super) fn update_git(
    project: &Path,
    upstream: &RefName,
    key: &str,
    https: &crate::git::GitHttpsOptions,
    rebase: bool,
) -> Result<SelectionReceipt> {
    check_key(key)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        let same = match (&prior.operation, rebase) {
            (
                Operation::GitAdvanceHere {
                    upstream: observed, ..
                },
                false,
            )
            | (
                Operation::GitRebaseHere {
                    upstream: observed,
                    preparation: None,
                    merge_parent: None,
                    ..
                },
                true,
            ) => observed == upstream,
            _ => false,
        };
        return if same {
            Ok(prior)
        } else {
            Err(Error::RequestKeyReuse(key.to_owned()))
        };
    }
    prepare_git(&mut ctx, upstream, key, https, rebase)?.apply(&mut ctx)
}

pub(super) fn merge_git(
    project: &Path,
    upstream: &RefName,
    author: &str,
    message: &str,
    key: &str,
    https: &crate::git::GitHttpsOptions,
    rebase: bool,
) -> Result<SelectionReceipt> {
    check_key(key)?;
    history::validate_authoring(author, message)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        let same = match &prior.operation {
            Operation::GitMergeHere {
                upstream: observed,
                parent,
                ..
            } if !rebase && observed == upstream => history::authoring_matches(
                &ctx.repo.connection,
                &prior,
                author,
                message,
                Authoring::Merge { parent: *parent },
            )?,
            Operation::GitRebaseHere {
                upstream: observed,
                merge_parent: Some(_),
                preparation: None,
                replay,
                ..
            } if rebase && observed == upstream => {
                let merged = ctx.repo.revision(replay.onto)?;
                merged.author == author && merged.message == message
            }
            _ => false,
        };
        if same {
            return Ok(prior);
        }
        return Err(Error::RequestKeyReuse(key.to_owned()));
    }
    require_no_pending(&ctx.repo.connection, Some(ctx.repo.worktree))?;
    let basis = git_update::read_basis(&ctx.repo, upstream)?;
    prepare_git_for_basis(
        &mut ctx,
        upstream,
        key,
        GitHistorySource::fresh(https),
        if rebase {
            GitHere::MergeReplay { author, message }
        } else {
            GitHere::Merge { author, message }
        },
        basis,
    )?
    .ok_or_else(|| invalid("explicit Git integration did not produce a merge"))?
    .apply(&mut ctx)
}

pub(super) fn draft_git_rebase(
    project: &Path,
    upstream: &RefName,
    key: &str,
    https: &crate::git::GitHttpsOptions,
    integration: Option<(&str, &str)>,
) -> Result<SelectionReceipt> {
    check_key(key)?;
    if let Some((author, message)) = integration {
        history::validate_authoring(author, message)?;
    }
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        if let Operation::ReplayPrepare { draft, .. } = &prior.operation
            && draft.previous.is_none()
            && let Some(git) = &draft.git
            && git.upstream == *upstream
        {
            let same = match (git.basis, integration) {
                (Some(GitReplayBase::Integration), Some((author, message))) => {
                    let merged = ctx.repo.revision(draft.checkpoint.onto)?;
                    merged.author == author && merged.message == message
                }
                (Some(GitReplayBase::Integration), None) | (_, Some(_)) => false,
                (_, None) => true,
            };
            if same {
                return Ok(prior);
            }
        }
        return Err(Error::RequestKeyReuse(key.to_owned()));
    }
    require_no_pending(&ctx.repo.connection, Some(ctx.repo.worktree))?;
    let (from, target, observed) = git_update::read_basis(&ctx.repo, upstream)?;
    let head = switch_revision(from)?;
    let prepare = |store: &crate::git::GitStore, base, onto, objects, origins, git_base| {
        let restack::ReplayProgress::Blocked {
            checkpoint,
            candidate,
            objects,
        } = ctx
            .repo
            .prepare_replay_until_conflict(head, base, onto, objects, None)?
        else {
            return Err(invalid(
                "replay is conflict-free; rerun git update without --prepare",
            ));
        };
        git_update::PreparedReplayCheckpoint {
            checkpoint,
            candidate,
            objects,
            origins,
            git_base,
        }
        .qualify(&ctx.repo, store)
    };
    let candidate = if let Some((author, message)) = integration {
        let (scratch, base, (onto, payload)) = git_update::mixed_replay_base(
            &ctx.repo,
            from,
            &observed,
            GitHistorySource::fresh(https),
            author,
            message,
        )?;
        let mut objects = StagedObjects::default();
        objects.stage(&ctx.repo.connection, onto, &payload)?;
        prepare(
            &scratch.store,
            base,
            onto,
            objects,
            None,
            Some(GitReplayBase::Integration),
        )?
    } else {
        git_update::with_replay_base(&ctx.repo, head, &observed, https, prepare)?
    };
    save_git_replay_checkpoint(
        &mut ctx,
        from,
        &target,
        upstream,
        observed.tip,
        key,
        candidate,
    )
}

fn save_git_replay_checkpoint(
    ctx: &mut Context,
    from: Selection,
    target: &BranchName,
    upstream: &RefName,
    observed: RefValue,
    key: &str,
    candidate: git_update::PreparedReplayCheckpoint,
) -> Result<SelectionReceipt> {
    let git_update::PreparedReplayCheckpoint {
        checkpoint,
        candidate,
        objects,
        origins,
        git_base,
    } = candidate;
    let draft = ReplayDraft {
        git: Some(ReplayGitPin {
            upstream: upstream.clone(),
            observed,
            basis: git_base,
        }),
        checkpoint,
        previous: None,
    };
    publish_replay_checkpoint(
        ctx,
        from,
        target,
        key,
        &draft,
        candidate,
        Install::Replay(objects, origins),
    )
}

fn publish_replay_checkpoint(
    ctx: &mut Context,
    from: Selection,
    target: &BranchName,
    key: &str,
    draft: &ReplayDraft,
    candidate: Id,
    install: Install,
) -> Result<SelectionReceipt> {
    ctx.guard(&ctx.repo.connection)?;
    ctx.repo.publish_with(
        from.generation,
        key,
        Mutation::ReplayPrepare {
            name: target,
            draft,
            root: candidate,
        },
        |tx| install.install(tx),
    )
}

pub(super) fn continue_replay(
    project: &Path,
    preparation: &str,
    key: &str,
    kind: DraftKind,
) -> Result<SelectionReceipt> {
    check_key(key)?;
    check_key(preparation)?;
    let mut ctx = Context::open(project)?;
    if let Some(prior) = ctx.repo.selection_receipt(key)? {
        let previous = match &prior.operation {
            Operation::ReplayPrepare { draft, .. } if draft.kind() == kind => {
                draft.previous.as_deref()
            }
            Operation::GitRebaseHere { preparation, .. } if kind == DraftKind::GitRebase => {
                preparation.as_deref()
            }
            Operation::RestackHere { preparation, .. } if kind == DraftKind::Restack => {
                preparation.as_deref()
            }
            _ => None,
        };
        return if previous == Some(preparation) {
            Ok(prior)
        } else {
            Err(Error::RequestKeyReuse(key.to_owned()))
        };
    }
    require_no_pending(&ctx.repo.connection, Some(ctx.repo.worktree))?;
    let from = ctx.repo.status()?;
    let retained = require_draft(
        &ctx.repo.connection,
        ctx.repo.worktree,
        preparation,
        from,
        Some(kind),
    )?;
    let Operation::ReplayPrepare {
        name: target,
        draft,
    } = retained.operation
    else {
        return Err(invalid("missing replay checkpoint"));
    };
    draft.require_pin(&ctx.repo.connection)?;
    let progress = ctx.repo.prepare_replay_until_conflict(
        switch_revision(from)?,
        draft.checkpoint.base,
        draft.checkpoint.onto,
        StagedObjects::default(),
        Some(restack::Resolution {
            checkpoint: &draft.checkpoint,
            root: from.root,
        }),
    )?;
    match progress {
        restack::ReplayProgress::Blocked {
            checkpoint,
            candidate,
            mut objects,
        } => {
            let prefix_tip = checkpoint
                .prefix
                .last()
                .ok_or_else(|| invalid("replay failed to advance its prefix"))?
                .after;
            if draft.git.is_some() {
                check_replay_projection(&ctx.repo, prefix_tip, &mut objects)?;
            }
            let draft = ReplayDraft {
                checkpoint,
                previous: Some(preparation.to_owned()),
                ..*draft
            };
            publish_replay_checkpoint(
                &mut ctx,
                from,
                &target,
                key,
                &draft,
                candidate,
                Install::Replay(objects, None),
            )
        }
        restack::ReplayProgress::Complete(replay) => prepare_replay_move(
            &mut ctx,
            key,
            Some(preparation),
            from,
            target,
            draft.git,
            replay,
        )?
        .apply(&mut ctx),
    }
}

fn check_replay_projection(repo: &Repository, tip: Id, objects: &mut StagedObjects) -> Result<()> {
    // No remote access. The isolated Git store only supplies stock syntax checks.
    let git = crate::git::StagedGit::init()?;
    repo.qualify_git_replay(&git.store, tip, objects, &mut None)?;
    Ok(())
}

fn prepare_replay_move(
    ctx: &mut Context,
    key: &str,
    preparation: Option<&str>,
    from: Selection,
    target: BranchName,
    git: Option<ReplayGitPin>,
    mut replay: restack::PreparedRestack,
) -> Result<Prepared> {
    let spec = MoveSpec {
        from,
        to: next(from, replay.tip, replay.root)?,
        previous: Some(target.clone()),
        target,
        upstream: git.as_ref().map(|git| (git.upstream.clone(), git.observed)),
        preparation: preparation.map(str::to_owned),
    };
    let admission = if let Some(git) = git {
        check_replay_projection(&ctx.repo, replay.tip, &mut replay.objects)?;
        Admission::GitRebase(git_update::PreparedReplayHere {
            replay,
            origins: None,
            git_base: git.basis,
        })
    } else {
        Admission::NativeReplay(replay)
    };
    prepare_move(ctx, key, spec, admission)
}

fn prepare_git(
    ctx: &mut Context,
    upstream: &RefName,
    key: &str,
    https: &crate::git::GitHttpsOptions,
    rebase: bool,
) -> Result<Prepared> {
    require_no_pending(&ctx.repo.connection, Some(ctx.repo.worktree))?;
    let basis = git_update::read_basis(&ctx.repo, upstream)?;
    let mode = if rebase {
        GitHere::Replay
    } else {
        GitHere::Advance
    };
    prepare_git_for_basis(ctx, upstream, key, GitHistorySource::fresh(https), mode, basis)?.ok_or_else(|| invalid(
        "branch is already based on the observed Git snapshot; fetch first to see newer commits",
    ))
}

pub(super) enum GitHere<'a> {
    Advance,
    Replay,
    PullReplay {
        save_conflicts: bool,
    },
    Merge {
        author: &'a str,
        message: &'a str,
    },
    PullMerge {
        author: &'a str,
        message: &'a str,
    },
    PullMergeReplay {
        author: &'a str,
        message: &'a str,
        save_conflicts: bool,
    },
    MergeReplay {
        author: &'a str,
        message: &'a str,
    },
}

fn prepare_git_for_basis(
    ctx: &mut Context,
    upstream: &RefName,
    key: &str,
    source: GitHistorySource<'_>,
    mode: GitHere<'_>,
    basis: (Selection, BranchName, TrackedGit),
) -> Result<Option<Prepared>> {
    plan_git_update(&ctx.repo, basis.0, &basis.2, source, mode)?
        .map(|update| prepare_git_move(ctx, upstream, key, basis, update))
        .transpose()
}

fn plan_git_update(
    repo: &Repository,
    from: Selection,
    observed: &TrackedGit,
    source: GitHistorySource<'_>,
    mode: GitHere<'_>,
) -> Result<Option<git_update::GitPullUpdate>> {
    use git_update::GitPullUpdate::{Advance, Merge, Replay};
    let previous = switch_revision(from)?;
    Ok(match mode {
        GitHere::Advance => {
            git_update::prepare_advance_here(repo, previous, observed, source)?.map(Advance)
        }
        GitHere::Replay => Some(Replay(git_update::prepare_rebase_here(
            repo, previous, observed, source,
        )?)),
        GitHere::PullReplay { save_conflicts } => {
            git_update::prepare_pull_replay_here(repo, previous, observed, source, save_conflicts)?
        }
        GitHere::Merge { author, message } => Some(Merge(git_update::prepare_merge(
            repo, from, observed, source, author, message,
        )?)),
        GitHere::PullMerge { author, message } => {
            git_update::prepare_pull_merge(repo, from, observed, source, author, message)?
        }
        GitHere::PullMergeReplay {
            author,
            message,
            save_conflicts,
        } => git_update::prepare_pull_merge_replay(
            repo,
            from,
            observed,
            source,
            author,
            message,
            save_conflicts,
        )?,
        GitHere::MergeReplay { author, message } => Some(Replay(git_update::PreparedReplayHere {
            replay: git_update::prepare_mixed_update(
                repo, from, previous, observed, source, author, message,
            )?,
            origins: None,
            git_base: Some(GitReplayBase::Integration),
        })),
    })
}

fn prepare_git_move(
    ctx: &mut Context,
    upstream: &RefName,
    key: &str,
    (from, target, observed): (Selection, BranchName, TrackedGit),
    update: git_update::GitPullUpdate,
) -> Result<Prepared> {
    use git_update::GitPullUpdate::{Advance, Checkpoint, Merge, Replay};
    let (revision, root, admission) = match update {
        Advance(candidate) => (
            candidate.revision,
            candidate.root,
            Admission::Git(candidate),
        ),
        Replay(candidate) => (
            candidate.replay.tip,
            candidate.replay.root,
            Admission::GitRebase(candidate),
        ),
        Merge(git_update::PreparedIntegration {
            object: (tip, raw),
            root,
        }) => {
            let engine = ctx.repo.load_roots([from.root, root])?;
            let records = ctx.repo.prepare_objects(BTreeMap::from([(tip, raw)]))?;
            (
                tip,
                root,
                Admission::Authored {
                    history: MoveHistory::Merge(observed.tip.revision),
                    engine,
                    records,
                },
            )
        }
        Checkpoint(_) => return Err(invalid("a Git replay checkpoint cannot move live files")),
    };
    let spec = MoveSpec {
        from,
        to: next(from, revision, root)?,
        previous: Some(target.clone()),
        target,
        upstream: Some((upstream.clone(), observed.tip)),
        preparation: None,
    };
    prepare_move(ctx, key, spec, admission)
}

struct MoveSpec {
    from: Selection,
    to: Selection,
    previous: Option<BranchName>,
    target: BranchName,
    upstream: Option<(RefName, RefValue)>,
    preparation: Option<String>,
}

enum Admission {
    Retained,
    RetainedShelfApply {
        source: String,
        root: Id,
    },
    CheckedShelfApply {
        source: String,
        files: delta::CheckedMove,
    },
    CheckedMerge {
        parent: Id,
        files: delta::CheckedMove,
        revision: Vec<(Id, Vec<u8>)>,
    },
    Git(git_update::AdvanceHere),
    GitRebase(git_update::PreparedReplayHere),
    NativeReplay(restack::PreparedRestack),
    ShelfSave {
        engine: Engine,
        root: Id,
        scope: [u8; 32],
        records: Vec<(Id, Vec<u8>)>,
    },
    Authored {
        history: MoveHistory,
        engine: Engine,
        records: Vec<(Id, Vec<u8>)>,
    },
}

enum MoveSource {
    Roots(Engine),
    Affected(Engine, Vec<Difference>),
    Retained,
}

enum Install {
    None,
    Records(Vec<(Id, Vec<u8>)>),
    Git(git_update::AdvanceHere),
    Replay(StagedObjects, Option<git_bridge::StagedOrigins>),
}

impl Install {
    fn install(self, tx: &Connection) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::Records(records) => insert_objects(tx, records),
            Self::Git(continuation) => continuation.install(tx),
            Self::Replay(mut objects, mut origins) => {
                git_update::install_continuation(tx, &mut objects, &mut origins)
            }
        }
    }
}

struct Prepared {
    plan: Plan,
    stage: Stage,
    engine: Engine,
    changes: Vec<Difference>,
    files: Vec<Witness>,
}

impl Prepared {
    fn apply(&self, ctx: &mut Context) -> Result<SelectionReceipt> {
        apply(
            ctx,
            &self.plan,
            &self.stage,
            &self.engine,
            &self.changes,
            &self.files,
        )
    }
}

fn prepare(
    ctx: &mut Context,
    target: &BranchName,
    key: &str,
    from: Selection,
    previous: Option<BranchName>,
) -> Result<Prepared> {
    switch_revision(from)?;
    history::require_clean_selection(&ctx.repo.connection, from)?;
    let tip = ctx.repo.frozen_branch_tip(target)?;
    let to = next(from, tip, ctx.repo.revision(tip)?.root)?;
    prepare_move(
        ctx,
        key,
        MoveSpec {
            from,
            to,
            previous,
            target: target.clone(),
            upstream: None,
            preparation: None,
        },
        Admission::Retained,
    )
}

fn next(from: Selection, tip: Id, root: Id) -> Result<Selection> {
    Ok(Selection {
        revision: Some(tip),
        root,
        generation: i64::try_from(from.generation)
            .ok()
            .and_then(|n| n.checked_add(1))
            .ok_or(Error::Limit("generation"))? as u64,
    })
}

fn prepare_move(
    ctx: &mut Context,
    key: &str,
    spec: MoveSpec,
    admission: Admission,
) -> Result<Prepared> {
    let MoveSpec {
        from,
        to,
        previous,
        target,
        upstream,
        preparation,
    } = spec;
    let live_basis = history::authored_root(&ctx.repo.connection, from.revision)?;
    if preparation.is_none() && from.root != live_basis {
        return Err(invalid("workspace move requires the authored selection"));
    }
    let (source, history, replay, replay_git_base, shelf, install) = match admission {
        Admission::Authored {
            history,
            engine,
            records,
        } => (
            MoveSource::Roots(engine),
            Some(history),
            None,
            None,
            None,
            Install::Records(records),
        ),
        Admission::ShelfSave {
            engine,
            root,
            scope,
            records,
        } => (
            MoveSource::Roots(engine),
            None,
            None,
            None,
            Some(ShelfPlan::Save { root, scope }),
            Install::Records(records),
        ),
        Admission::Git(continuation) => (
            MoveSource::Roots(ctx.repo.load_roots([from.root, to.root])?),
            None,
            None,
            None,
            None,
            Install::Git(continuation),
        ),
        Admission::GitRebase(git_update::PreparedReplayHere {
            mut replay,
            origins,
            git_base,
        }) => {
            let (engine, changes) =
                delta::staged_delta(&ctx.repo, [live_basis, to.root], Some(&mut replay.objects))?;
            (
                MoveSource::Affected(engine, changes),
                None,
                Some(replay.scope),
                git_base,
                None,
                Install::Replay(replay.objects, origins),
            )
        }
        Admission::NativeReplay(mut replay) => {
            let (engine, changes) =
                delta::staged_delta(&ctx.repo, [live_basis, to.root], Some(&mut replay.objects))?;
            (
                MoveSource::Affected(engine, changes),
                None,
                Some(replay.scope),
                None,
                None,
                Install::Replay(replay.objects, None),
            )
        }
        Admission::Retained => (MoveSource::Retained, None, None, None, None, Install::None),
        Admission::RetainedShelfApply { source, root } => (
            MoveSource::Retained,
            None,
            None,
            None,
            Some(ShelfPlan::Apply { source, root }),
            Install::None,
        ),
        Admission::CheckedMerge {
            parent,
            mut files,
            revision,
        } => {
            if files.basis != live_basis
                || files.root != to.root
                || preparation.is_some() && files.root != from.root
            {
                return Err(invalid("checked merge does not match its selection"));
            }
            files.records.extend(revision);
            (
                MoveSource::Affected(files.engine, files.changes),
                Some(MoveHistory::Merge(parent)),
                None,
                None,
                None,
                Install::Records(files.records),
            )
        }
        Admission::CheckedShelfApply {
            source,
            files:
                delta::CheckedMove {
                    basis,
                    root,
                    engine,
                    changes,
                    records,
                },
        } => {
            if basis != live_basis || preparation.is_some() && root != from.root {
                return Err(invalid("checked shelf move does not match its selection"));
            }
            (
                MoveSource::Affected(engine, changes),
                None,
                None,
                None,
                Some(ShelfPlan::Apply { source, root }),
                Install::Records(records),
            )
        }
    };
    let [before_root, after_root] = shelf
        .as_ref()
        .map_or([live_basis, to.root], |plan| plan.file_roots(live_basis));
    let (engine, changes) = match source {
        MoveSource::Roots(engine) if matches!(shelf, Some(ShelfPlan::Save { .. })) => {
            delta::captured_delta(engine, before_root, after_root)?
        }
        MoveSource::Roots(engine) => {
            let mut changes = engine.diff_with_limit(before_root, after_root, MAX_FILES)?;
            check_changes(&engine, &mut changes)?;
            (engine, changes)
        }
        MoveSource::Affected(engine, changes) => (engine, changes),
        MoveSource::Retained => delta::retained_delta(&ctx.repo, before_root, after_root)?,
    };
    // Verify every affected path before creating the lease or doing any live
    // effects. The later post-rename checks remain essential, not redundant.
    let mut files = Vec::with_capacity(changes.len());
    let mut seen = BTreeSet::new();
    let mut new_names = BTreeSet::new();
    for change in &changes {
        let dest = ctx.workspace.destination(&change.path)?;
        let before = dest.binding()?;
        match (before, &change.before) {
            (Some(binding), entry) if *entry != Entry::Absent => {
                if !seen.insert(binding.id) {
                    return Err(invalid("switch paths alias the same file"));
                }
                dest.verify(binding, &engine, entry)?;
            }
            (None, Entry::Absent) => {
                let name = change.path.last().expect("validated file path");
                // A filesystem can fold spellings even if neither name
                // exists yet. Only admit new names with unambiguous ASCII
                // spellings in a known physical parent for now.
                if !name.is_ascii()
                    || !new_names.insert((dest.parent_id(), name.to_ascii_lowercase()))
                {
                    return Err(invalid(
                        "switch cannot safely create files with ambiguous spellings; use worktree add --branch",
                    ));
                }
            }
            _ => return Err(obstructed(change)),
        }
        dest.sync_parent()?;
        files.push(Witness {
            parent: dest.parent_id(),
            before,
            after: None,
        });
    }
    let stage = ctx.workspace.create_stage(&stage_name(key))?;
    let mut manifest = format!(
        "Workspace move {key}\n{} -> {}\n\nSlots (staged or displaced entries, not a backup of the whole tree):\n",
        switch_revision(from)?,
        switch_revision(to)?
    );
    for ((index, change), witness) in changes.iter().enumerate().zip(&mut files) {
        let slot = index.to_string();
        if change.after != Entry::Absent {
            let exec = matches!(
                change.after,
                Entry::File {
                    executable: true,
                    ..
                }
            );
            // A new regular file must not inherit permissions from an
            // unrelated kind of inode (symlink, directory, or absence).
            let prior_file = match change.before {
                Entry::File { .. } => witness.before,
                _ => None,
            };
            let mode = staged_mode(prior_file, exec);
            witness.after = Some(stage.write_entry(&slot, &engine, &change.after, mode)?);
        }
        writeln!(manifest, "{slot}: {}", display_path(&change.path)).expect("writing to String");
    }
    stage.write("paths.txt", manifest.as_bytes(), 0o600)?;
    ctx.workspace.sync_stage(&stage)?;
    let plan = Plan {
        key: key.to_owned(),
        worktree: ctx.repo.worktree,
        target,
        previous,
        from,
        to,
        upstream,
        replay,
        replay_git_base,
        shelf,
        merge_parent: match history {
            Some(MoveHistory::Merge(parent)) => Some(parent),
            _ => None,
        },
        change: match history {
            Some(MoveHistory::Change(change)) => Some(change),
            _ => None,
        },
        preparation,
        live_basis,
        physical: ctx.physical(&stage),
        files: files.iter().flat_map(Witness::encode).collect(),
    };
    ctx.guard(&ctx.repo.connection)?;
    plan.acquire(&mut ctx.repo, |tx| install.install(tx))?;
    Ok(Prepared {
        plan,
        stage,
        engine,
        changes,
        files,
    })
}

pub(super) fn resume(project: &Path) -> Result<SelectionReceipt> {
    let mut ctx = Context::open(project)?;
    let plan = ctx.pending()?;
    let stage = ctx.open_plan_stage(&plan)?;
    let (engine, changes, files) = checked_delta(&ctx.repo, &plan)?;
    apply(&mut ctx, &plan, &stage, &engine, &changes, &files)
}

fn checked_delta(
    repo: &Repository,
    plan: &Plan,
) -> Result<(Engine, Vec<Difference>, Vec<Witness>)> {
    let [before, after] = plan.live_roots();
    let (engine, changes) = delta::retained_delta(repo, before, after)?;
    let files = plan
        .files
        .as_chunks::<FILE_WITNESS>()
        .0
        .iter()
        .map(Witness::decode)
        .collect::<Result<Vec<_>>>()?;
    if files.len() != changes.len() {
        return Err(invalid(
            "branch switch plan does not cover its source delta",
        ));
    }
    Ok((engine, changes, files))
}

pub(super) fn inspect_pending(project: &Path) -> Result<Option<WorkspaceMoveReport>> {
    let ctx = Context::open(project)?;
    let Some(plan) = ctx.pending_plan()? else {
        return Ok(None);
    };
    let stage = ctx.open_plan_stage(&plan)?;
    let (engine, changes, files) = checked_delta(&ctx.repo, &plan)?;
    let mut paths = Vec::with_capacity(changes.len());
    for (index, (change, witness)) in changes.into_iter().zip(files).enumerate() {
        let slot = index.to_string();
        let state = match ctx
            .workspace
            .destination(&change.path)
            .and_then(|dest| orientation(&dest, &stage, &slot, &witness, &engine, &change))
        {
            Ok(false) => WorkspacePathState::Ready,
            Ok(true) => WorkspacePathState::Applied,
            Err(error) => WorkspacePathState::Blocked(error.to_string()),
        };
        let displaced_file = matches!(change.before, Entry::File { .. })
            && matches!((stage.binding(&slot), witness.before), (Ok(Some(found)), Some(before)) if found.id == before.id);
        paths.push(WorkspaceMovePath {
            path: change.path,
            state,
            displaced_file,
        });
    }
    ctx.workspace.guard_stage(&stage)?;
    ctx.guard(&ctx.repo.connection)?;
    plan.require_context(&ctx.repo.connection)?;
    Ok(Some(WorkspaceMoveReport {
        request_key: plan.key,
        target: plan.target,
        paths,
    }))
}

pub(super) fn displaced_file(
    project: &Path,
    key: &str,
    path: &[Vec<u8>],
) -> Result<(Vec<u8>, bool)> {
    crate::validate_path(path)?;
    if path.is_empty() {
        return Err(invalid("name one exact displaced file"));
    }
    let ctx = Context::open(project)?;
    let (plan, _) = Plan::read(&ctx.repo.connection, key)?;
    if plan.worktree != ctx.repo.worktree
        || &plan.physical[..48] != ctx.physical_scope().as_flattened()
    {
        return Err(invalid(
            "move belongs to a different physical worktree or store",
        ));
    }
    let stage = ctx.open_plan_stage(&plan)?;
    // Re-derive the path mapping from the checked plan, not paths.txt in the
    // live folder. A pending, completed or aborted move can all retain bytes.
    let (_, changes, files) = checked_delta(&ctx.repo, &plan)?;
    let index = changes
        .binary_search_by(|change| change.path.as_slice().cmp(path))
        .map_err(|_| invalid("path was not part of this workspace move"))?;
    let Some(before) = files[index].before else {
        return Err(invalid("the path was absent before this workspace move"));
    };
    if !matches!(changes[index].before, Entry::File { .. }) {
        return Err(invalid(
            "displaced recovery requires an original regular file",
        ));
    }
    let recovered = stage.read_displaced_file(&index.to_string(), before.id)?;
    ctx.workspace.guard_stage(&stage)?;
    ctx.guard(&ctx.repo.connection)?;
    Ok(recovered)
}

pub(super) fn abort(project: &Path) -> Result<String> {
    let mut ctx = Context::open(project)?;
    // Aborting never uses escrow. Even if it was moved or removed by the
    // user, release the lease for this same physical worktree without effects.
    let plan = ctx.pending()?;
    let tx = ctx
        .repo
        .connection
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    plan.require_context(&tx)?;
    plan.set_state(&tx, 2)?;
    tx.commit()?;
    Ok(plan.key)
}

impl Plan {
    fn acquire(
        &self,
        repo: &mut Repository,
        install: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<()> {
        let tx = repo
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_no_pending(&tx, Some(self.worktree))?;
        require_available(&tx, &self.target)?;
        self.require_context(&tx)?;
        let used: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE request_key = ?1)",
            [&self.key],
            |row| row.get(0),
        )?;
        if used {
            return Err(Error::RequestKeyReuse(self.key.clone()));
        }
        install(&tx)?;
        if self.merge_parent.is_some() {
            self.verify_merge(
                &tx,
                &history::read_revision(&tx, switch_revision(self.to)?)?,
            )?;
        }
        self.verify_replay(&tx)?;
        self.verify_shelf(&tx)?;
        self.verify_change(&tx)?;
        let pin = self
            .upstream
            .as_ref()
            .map(|(_, pin)| pin.revision.to_bytes())
            .transpose()?;
        let merge_parent = self.merge_parent.map(Id::to_bytes).transpose()?;
        let shelf_root = self
            .shelf
            .as_ref()
            .map(|shelf| shelf.root().to_bytes())
            .transpose()?;
        tx.execute(
            "INSERT INTO branch_switches (request_key, worktree, target, previous, generation, before_revision, after_revision, physical, files, checksum, state, upstream, upstream_generation, upstream_revision, merge_parent, before_root, preparation, replay_scope, shelf_root, shelf_source, shelf_scope, replay_git_base, change_revision, change_inverse)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
            params![
                self.key,
                self.worktree,
                self.target.as_str(),
                self.previous.as_ref().map(BranchName::as_str),
                self.from.generation as i64,
                switch_revision(self.from)?.to_bytes()?.as_slice(),
                switch_revision(self.to)?.to_bytes()?.as_slice(),
                self.physical.as_slice(),
                self.files,
                self.checksum()?.as_bytes().as_slice(),
                self.upstream.as_ref().map(|(name, _)| name.as_str()),
                self.upstream.as_ref().map(|(_, pin)| pin.generation as i64),
                pin.as_ref().map(|id| id.as_slice()),
                merge_parent.as_ref().map(|id| id.as_slice()),
                self.from.root.to_bytes()?.as_slice(),
                self.preparation,
                self.replay.as_ref().map(RestackScope::bytes),
                shelf_root.as_ref().map(|id| id.as_slice()),
                self.shelf.as_ref().and_then(ShelfPlan::source),
                self.shelf.as_ref().and_then(ShelfPlan::scope).map(|hash| hash.as_slice()),
                self.replay_git_base.map(GitReplayBase::encode),
                self.change.map(ChangeEdit::revision).map(Id::to_bytes).transpose()?,
                self.change.is_some_and(ChangeEdit::is_inverse),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn require_context(&self, connection: &Connection) -> Result<()> {
        let current = selection(connection, self.worktree)?;
        if current != self.from {
            return Err(Error::Stale {
                expected: self.from.generation,
                actual: current.generation,
            });
        }
        if let Some(preparation) = &self.preparation {
            let draft = require_draft(connection, self.worktree, preparation, current, None)?;
            self.verify_draft(connection, &draft)?;
        } else {
            require_no_draft(connection, self.worktree)?;
        }
        if branch::attached(connection, self.worktree)? != self.previous {
            return Err(invalid("branch switch departure attachment changed"));
        }
        if let Some((name, pin)) = &self.upstream {
            let observed = references::read_upstream(connection, name)?;
            if !observed.is_some_and(|row| row.tip == *pin) {
                return Err(invalid("upstream observation changed; fetch and try again"));
            }
            return Ok(());
        }
        if !self.switches_attachment() {
            return Ok(());
        }
        let pinned: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM branches WHERE name = ?1 AND worktree IS NULL AND detached_revision = ?2)",
            params![self.target.as_str(), switch_revision(self.to)?.to_bytes()?.as_slice()], |row| row.get(0),
        )?;
        if !pinned {
            return Err(invalid("branch switch target moved or is already attached"));
        }
        Ok(())
    }

    fn set_state(&self, connection: &Connection, state: i64) -> Result<()> {
        if connection.execute(
            "UPDATE branch_switches SET state = ?1 WHERE request_key = ?2 AND state = 0 AND checksum = ?3",
            params![state, self.key, self.checksum()?.as_bytes().as_slice()],
        )? != 1 {
            return Err(invalid("branch switch lease changed"));
        }
        Ok(())
    }
}

fn check_changes(engine: &Engine, changes: &mut [Difference]) -> Result<()> {
    // Retained witness slots are indexed by sorted raw paths, independent of
    // the engine's traversal order.
    changes.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    // The graph limit counts content-addressed blobs once; bound the physical
    // copies as well, including many paths that reference a single large blob.
    let mut budget = DeltaBudget::default();
    for change in changes {
        // A kind change stops the diff at this path. Charge both complete
        // entries: exchange will move the old and new inode as a unit.
        budget.check(engine, &change.before, false)?;
        budget.check(engine, &change.after, true)?;
    }
    Ok(())
}

fn staged_mode(before: Option<Binding>, executable: bool) -> u32 {
    match before {
        Some(before) if (before.mode & 0o100 != 0) == executable => before.mode,
        Some(before) => {
            (before.mode & !0o111)
                | if executable {
                    (before.mode & 0o444) >> 2 | 0o100
                } else {
                    0
                }
        }
        None if executable => 0o755,
        None => 0o644,
    }
}

fn display_path(path: &[Vec<u8>]) -> String {
    path.iter()
        .map(|name| name.escape_ascii().to_string())
        .collect::<Vec<_>>()
        .join("/")
}

fn obstructed(change: &Difference) -> Error {
    invalid(&format!(
        "switch would overwrite local changes or an occupied path {}; preserve your edits before switching",
        display_path(&change.path)
    ))
}

struct Witness {
    parent: Identity,
    before: Option<Binding>,
    after: Option<Binding>,
}

impl Witness {
    fn encode(&self) -> [u8; FILE_WITNESS] {
        let mut raw = [0; FILE_WITNESS];
        raw[..16].copy_from_slice(&self.parent);
        for (value, dst) in [self.before, self.after]
            .into_iter()
            .zip(raw[16..].as_chunks_mut::<20>().0)
        {
            if let Some(binding) = value {
                dst[..16].copy_from_slice(&binding.id);
                dst[16..].copy_from_slice(&binding.mode.to_le_bytes());
            }
        }
        raw
    }

    fn decode(raw: &[u8; FILE_WITNESS]) -> Result<Self> {
        let decode = |offset: usize| -> Result<Option<Binding>> {
            let id: Identity = raw[offset..offset + 16]
                .try_into()
                .expect("fixed width identity");
            let mode = u32::from_le_bytes(
                raw[offset + 16..offset + 20]
                    .try_into()
                    .expect("fixed width mode"),
            );
            if id == [0; 16] && mode == 0 {
                return Ok(None);
            }
            if id == [0; 16] || mode > 0o777 {
                return Err(invalid("invalid branch switch file witness"));
            }
            Ok(Some(Binding { id, mode }))
        };
        Ok(Self {
            parent: raw[..16]
                .try_into()
                .expect("fixed width directory identity"),
            before: decode(16)?,
            after: decode(36)?,
        })
    }
}

// Returns whether this path has already been applied. Identity distinguishes
// exact before/after orientation, even for identical bytes with a mode change.
fn orientation(
    dest: &Destination<'_>,
    stage: &Stage,
    slot: &str,
    witness: &Witness,
    engine: &Engine,
    change: &Difference,
) -> Result<bool> {
    let (before, after) = (&change.before, &change.after);
    if dest.parent_id() != witness.parent
        || (*before == Entry::Absent) != witness.before.is_none()
        || (*after == Entry::Absent) != witness.after.is_none()
        || witness.before == witness.after
    {
        return Err(invalid(
            "branch switch file plan or parent directory changed",
        ));
    }
    let live = dest.binding()?;
    let escrow = stage.binding(slot)?;
    let applied = match (live, escrow) {
        pair if pair == (witness.before, witness.after) => false,
        pair if pair == (witness.after, witness.before) => true,
        _ => {
            return Err(invalid(&format!(
                "unexpected file at {} or in escrow slot {slot}; no automatic rollback",
                display_path(&change.path)
            )));
        }
    };
    let (live_entry, escrow_entry) = if applied {
        (after, before)
    } else {
        (before, after)
    };
    if let Some(binding) = live {
        dest.verify(binding, engine, live_entry)?;
    }
    if let Some(binding) = escrow {
        stage.verify(slot, binding, engine, escrow_entry)?;
    }
    Ok(applied)
}

fn apply(
    ctx: &mut Context,
    plan: &Plan,
    stage: &Stage,
    engine: &Engine,
    changes: &[Difference],
    files: &[Witness],
) -> Result<SelectionReceipt> {
    let paths = || changes.iter().zip(files).enumerate();
    // Resume only from a completely classified mixed state. No more paths are
    // touched if any editor/rename/other process has left an unknown binding.
    for (index, (change, witness)) in paths() {
        let dest = ctx.workspace.destination(&change.path)?;
        orientation(&dest, stage, &index.to_string(), witness, engine, change)?;
    }
    for (index, (change, witness)) in paths() {
        let dest = ctx.workspace.destination(&change.path)?;
        let slot = index.to_string();
        if !orientation(&dest, stage, &slot, witness, engine, change)? {
            ctx.guard(&ctx.repo.connection)?;
            dest.effect(
                stage,
                &slot,
                witness.before.is_some(),
                witness.after.is_some(),
            )?;
        }
        // Sync before classifying the result, including an unexpected
        // displaced entry and any rename recovered after process death.
        dest.sync(stage)?;
        if !orientation(&dest, stage, &slot, witness, engine, change)? {
            return Err(invalid("file move did not reach the planned state"));
        }
    }
    for (index, (change, witness)) in paths() {
        let dest = ctx.workspace.destination(&change.path)?;
        if !orientation(&dest, stage, &index.to_string(), witness, engine, change)? {
            return Err(invalid("branch switch files changed before completion"));
        }
    }
    finish(ctx, plan, stage)
}

fn finish(ctx: &mut Context, plan: &Plan, stage: &Stage) -> Result<SelectionReceipt> {
    let tx = ctx
        .repo
        .connection
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    guard(
        &ctx.workspace,
        &ctx.directory,
        &ctx.primary,
        ctx.database,
        &tx,
        plan.worktree,
    )?;
    ctx.workspace.guard_stage(stage)?;
    plan.require_context(&tx)?;
    // Release the guards, freeze the departure, and advance selection and
    // journal together. No other SQLite writer can see the lease released early.
    plan.set_state(&tx, 1)?;
    if let Some(preparation) = &plan.preparation {
        close_draft(&tx, plan.worktree, preparation)?;
    }
    if plan.switches_attachment() {
        if let Some(previous) = &plan.previous {
            branch::apply(
                &tx,
                plan.worktree,
                plan.from,
                BranchAction::Detach,
                previous,
            )?;
        }
        branch::apply(
            &tx,
            plan.worktree,
            plan.to,
            BranchAction::Attach,
            &plan.target,
        )?;
    }
    let before = switch_revision(plan.from)?.to_bytes()?;
    let after = switch_revision(plan.to)?.to_bytes()?;
    if tx.execute(
        "UPDATE selection SET root = ?1, generation = ?2, revision = ?3 WHERE worktree = ?4 AND generation = ?5",
        params![plan.to.root.to_bytes()?.as_slice(), plan.to.generation as i64, after.as_slice(), plan.worktree, plan.from.generation as i64],
    )? != 1 {
        return Err(invalid("branch switch selection CAS invariant"));
    }
    let operation = plan.operation();
    tx.execute(
        "INSERT INTO operations (request_key, kind, before_root, before_generation, before_revision, after_root, after_generation, after_revision, worktree, branch_name) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![plan.key, operation.as_str(), plan.from.root.to_bytes()?.as_slice(), plan.from.generation as i64, before.as_slice(), plan.to.root.to_bytes()?.as_slice(),
            plan.to.generation as i64, after.as_slice(), plan.worktree, plan.target.as_str()],
    )?;
    tx.commit()?;
    Ok(SelectionReceipt {
        request_key: plan.key.clone(),
        operation,
        before: plan.from,
        after: plan.to,
    })
}
