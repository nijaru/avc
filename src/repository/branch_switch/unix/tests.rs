use super::*;
use std::{io::Write, process::Command};

const KEY: &str = "local-00000000000000000000000000000001";
const DRAFT: &str = "local-00000000000000000000000000000123";

struct Seed {
    _temp: tempfile::TempDir,
    project: PathBuf,
    sibling: PathBuf,
    from: Selection,
    to: Selection,
}

impl Seed {
    fn new() -> Self {
        Self::with_a(b"before a", b"after a")
    }

    fn with_a(before: &[u8], after: &[u8]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let project = base.join("project");
        let sibling = base.join("sibling");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("a"), before).unwrap();
        fs::write(project.join("b"), b"before b").unwrap();
        let mut repo = Repository::init(&project).unwrap();
        let scope = CaptureScope::recursive(&project, vec![vec![]]).unwrap();
        repo.commit_worktree(&scope, "Ada", "before", 0, "before")
            .unwrap();
        repo.change_branch(BranchAction::New, &"main".parse().unwrap(), 1, "main")
            .unwrap();
        let from = repo.status().unwrap();
        Repository::add_worktree(&project, None, &sibling).unwrap();
        let mut peer = Repository::open(&sibling).unwrap();
        peer.change_branch(BranchAction::New, &"topic".parse().unwrap(), 0, "topic")
            .unwrap();
        fs::write(sibling.join("a"), after).unwrap();
        fs::write(sibling.join("b"), b"after b").unwrap();
        let to = peer
            .commit_worktree(
                &CaptureScope::tracked(&sibling).unwrap(),
                "Ada",
                "after",
                1,
                "after",
            )
            .unwrap()
            .after;
        fs::write(sibling.join("c"), b"target addition").unwrap();
        let to = peer
            .commit_worktree(
                &CaptureScope::new(&sibling, vec![vec![b"c".to_vec()]]).unwrap(),
                "Ada",
                "add c",
                to.generation,
                "add c",
            )
            .unwrap()
            .after;
        fs::create_dir_all(sibling.join("modules/empty")).unwrap();
        fs::write(sibling.join("modules/code"), b"code").unwrap();
        let to = peer
            .commit_worktree(
                &CaptureScope::recursive(&sibling, vec![vec![b"modules".to_vec()]]).unwrap(),
                "Ada",
                "add modules",
                to.generation,
                "add modules",
            )
            .unwrap()
            .after;
        peer.change_branch(
            BranchAction::Detach,
            &"topic".parse().unwrap(),
            to.generation,
            "detach",
        )
        .unwrap();
        Self {
            _temp: temp,
            project,
            sibling,
            from,
            to,
        }
    }

    fn simulate_exit(&self, at: &str) {
        simulate_exit(&self.project, at);
    }
}

fn simulate_exit(project: &Path, at: &str) {
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "repository::branch_switch::unix::tests::switch_child",
        ])
        .env("AVC_SWITCH_TEST_PROJECT", project)
        .env("AVC_SWITCH_TEST_EXIT", at)
        .output()
        .unwrap();
    assert_eq!(status.status.code(), Some(86), "{status:?}");
}

fn prepare_test(ctx: &mut Context) -> Prepared {
    let (from, previous) = ctx.repo.branch_context().unwrap();
    prepare(ctx, &"topic".parse().unwrap(), KEY, from, previous).unwrap()
}

#[test]
fn retained_delta_keeps_only_affected_metadata_and_reads_exact_blobs() {
    let temp = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(temp.path()).unwrap();
    let mut engine = Engine::new();
    let shared = engine.blob(vec![42; 64 * 1024]).unwrap();
    let replaced = engine.blob(b"replaced".to_vec()).unwrap();
    let child = engine.blob(b"changed child".to_vec()).unwrap();
    let file = |blob| Entry::File {
        blob,
        executable: false,
    };
    let directory = engine
        .directory(vec![(b"child".to_vec(), file(child))])
        .unwrap();
    // Force a radix branch and share an unchanged blob among its leaves.
    let root = |engine: &mut Engine, entry| {
        let children = (0..40).map(|n| (format!("kept-{n:02}").into_bytes(), file(shared)));
        engine
            .directory(children.chain([(b"changed".to_vec(), entry)]).collect())
            .unwrap()
    };
    let before = root(&mut engine, file(replaced));
    let after = root(&mut engine, Entry::Directory(directory));
    let saved = repo
        .commit_source(&engine, before, 0, "left")
        .unwrap()
        .after;
    repo.commit_source(&engine, after, saved.generation, "right")
        .unwrap();
    for (from, to) in [(before, after), (after, before)] {
        let (affected, changes) = delta::checked_delta(&repo, [from, to], None).unwrap();
        assert_eq!(changes, engine.diff(from, to).unwrap());
        assert_eq!(changes.len(), 1);
        let rows = affected.records();
        assert_eq!(rows.len(), 3);
        assert!(!rows.contains_key(&shared));
        let view = affected.view(&repo.connection);
        assert_eq!(
            view.metadata(directory).unwrap(),
            engine.object(directory).unwrap()
        );
        for id in [replaced, child] {
            assert!(rows[&id].object().is_none());
            view.with_blob(id, |payload| {
                engine.with_blob(id, |expected| {
                    assert_eq!(payload, expected);
                    Ok(())
                })
            })
            .unwrap();
        }
    }
}

#[test]
fn checked_move_can_stage_a_generated_blob_but_apply_requires_sqlite_custody() {
    let temp = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(temp.path()).unwrap();
    let before = repo.status().unwrap().root;
    let mut engine = Engine::new();
    let bytes = b"merged from two edits\n";
    let blob = engine.blob(bytes.to_vec()).unwrap();
    let directory = engine
        .directory(vec![(
            b"file".to_vec(),
            Entry::File {
                blob,
                executable: false,
            },
        )])
        .unwrap();
    let mut staged = StagedObjects::default();
    for id in [blob, directory] {
        staged
            .stage_object(&repo.connection, id, engine.object(id).unwrap())
            .unwrap();
    }
    let (data, changes) = delta::checked_delta(&repo, [before, directory], Some(&staged)).unwrap();
    assert_eq!(changes.len(), 1);
    data.preparation_view(&repo.connection, Some(&staged))
        .with_blob(blob, |raw| {
            assert_eq!(raw, bytes);
            Ok(())
        })
        .unwrap();
    assert!(
        data.view(&repo.connection)
            .with_blob(blob, |_| Ok(()))
            .is_err()
    );
    let tx = repo.connection.transaction().unwrap();
    staged.install(&tx).unwrap();
    tx.commit().unwrap();
    drop(staged);
    data.view(&repo.connection)
        .with_blob(blob, |raw| {
            assert_eq!(raw, bytes);
            Ok(())
        })
        .unwrap();
}

#[test]
fn retained_payload_changed_after_preparation_blocks_before_any_rename() {
    let seed = Seed::new();
    let mut ctx = Context::open(&seed.project).unwrap();
    let prepared = prepare_test(&mut ctx);
    let Entry::File { blob, .. } = prepared.changes[0].after else {
        panic!("fixture must replace a file");
    };
    ctx.repo
        .connection
        .execute_batch("DROP TRIGGER objects_no_update")
        .unwrap();
    ctx.repo
        .connection
        .execute(
            "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
            [blob.to_bytes().unwrap()],
        )
        .unwrap();
    let err = prepared.apply(&mut ctx).unwrap_err();
    assert!(err.to_string().contains("hash mismatch"), "{err}");
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"before a");
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
    assert_eq!(
        fs::read(seed.project.join(".avc").join(stage_name(KEY)).join("0")).unwrap(),
        b"after a"
    );
    assert_eq!(ctx.pending_plan().unwrap().unwrap().key, KEY);
    assert!(ctx.repo.selection_receipt(KEY).unwrap().is_none());
}

#[test]
fn switch_child() {
    let Some(project) = std::env::var_os("AVC_SWITCH_TEST_PROJECT") else {
        return;
    };
    let project = Path::new(&project);
    let mut ctx = Context::open(project).unwrap();
    let point = std::env::var("AVC_SWITCH_TEST_EXIT").unwrap();
    let prepared = if matches!(point.as_str(), "git-exchanged" | "git-replay-exchanged") {
        prepare_git(
            &mut ctx,
            &"origin/main".parse().unwrap(),
            KEY,
            &crate::git::GitHttpsOptions::default(),
            point == "git-replay-exchanged",
        )
        .unwrap()
    } else if matches!(
        point.as_str(),
        "git-merge-exchanged" | "git-integrated-replay-exchanged"
    ) {
        let name = "origin/main".parse().unwrap();
        let basis = git_update::read_basis(&ctx.repo, &name).unwrap();
        let author = "Native <native@example.test>";
        let message = "Keep both histories";
        let (key, mode) = if point == "git-integrated-replay-exchanged" {
            (KEY, GitHere::MergeReplay { author, message })
        } else {
            (DRAFT, GitHere::Merge { author, message })
        };
        prepare_git_for_basis(
            &mut ctx,
            &name,
            key,
            GitHistorySource::fresh(&crate::git::GitHttpsOptions::default()),
            mode,
            basis,
        )
        .unwrap()
        .unwrap()
    } else if point == "git-replay-resolution-exchanged" {
        let from = ctx.repo.status().unwrap();
        let retained = require_draft(
            &ctx.repo.connection,
            ctx.repo.worktree,
            DRAFT,
            from,
            Some(DraftKind::GitRebase),
        )
        .unwrap();
        let Operation::ReplayPrepare { name, draft } = retained.operation else {
            panic!("missing Git replay draft")
        };
        let restack::ReplayProgress::Complete(replay) = ctx
            .repo
            .prepare_replay_until_conflict(
                from.revision.unwrap(),
                draft.checkpoint.base,
                draft.checkpoint.onto,
                StagedObjects::default(),
                Some(restack::Resolution {
                    checkpoint: &draft.checkpoint,
                    root: from.root,
                }),
            )
            .unwrap()
        else {
            panic!("unexpected second conflict")
        };
        prepare_replay_move(&mut ctx, KEY, Some(DRAFT), from, name, draft.git, replay).unwrap()
    } else if matches!(point.as_str(), "shelf-prepared" | "shelf-exchanged") {
        let scope = CaptureScope::tracked(&ctx.directory).unwrap();
        shelf::prepare_shelf(&mut ctx, KEY, shelf::Request::Save(&scope)).unwrap()
    } else if point == "shelf-new-moved" {
        let scope =
            CaptureScope::recursive_removing_missing(&ctx.directory, vec![vec![b"new".to_vec()]])
                .unwrap();
        shelf::prepare_shelf(&mut ctx, KEY, shelf::Request::Save(&scope)).unwrap()
    } else if point == "shelf-apply-exchanged" {
        shelf::prepare_shelf(&mut ctx, KEY, shelf::Request::Apply(DRAFT)).unwrap()
    } else if point == "shelf-resolution-exchanged" {
        shelf::prepare_shelf(&mut ctx, KEY, shelf::Request::Finish(DRAFT)).unwrap()
    } else if point == "pick-resolution-exchanged" {
        prepare_resolution(
            &mut ctx,
            DRAFT,
            "Ada",
            "finished pick",
            KEY,
            DraftKind::Pick,
        )
        .unwrap()
    } else if point == "resolution-exchanged" {
        prepare_resolution(
            &mut ctx,
            DRAFT,
            "Ada",
            "finish merge",
            KEY,
            DraftKind::Merge,
        )
        .unwrap()
    } else if point == "pick-exchanged" {
        let picked = picked_revision(&ctx.repo);
        prepare_change(&mut ctx, ChangeEdit::Pick(picked), "Ada", "take edits", KEY).unwrap()
    } else if point == "revert-resolution-exchanged" {
        prepare_resolution(
            &mut ctx,
            DRAFT,
            "Ada",
            "reverse edits",
            KEY,
            DraftKind::Revert,
        )
        .unwrap()
    } else if point == "revert-exchanged" {
        let reverted = ctx
            .repo
            .revision(ctx.repo.status().unwrap().revision.unwrap())
            .unwrap()
            .parents[0];
        let reverted = ctx.repo.revision(reverted).unwrap().parents[0];
        prepare_change(
            &mut ctx,
            ChangeEdit::Revert(reverted),
            "Ada",
            "reverse edits",
            KEY,
        )
        .unwrap()
    } else if point == "restack-exchanged" {
        let onto = ctx
            .repo
            .frozen_branch_tip(&"topic".parse().unwrap())
            .unwrap();
        let pin = pin_pull(&ctx).unwrap();
        let (from, target, base) = pull_replay_basis(&ctx, onto, &pin).unwrap();
        restack_at(&mut ctx, from, target, base, onto, KEY).unwrap()
    } else if point == "replacement-exchanged" {
        let tip = ctx
            .repo
            .frozen_branch_tip(&"replacement".parse().unwrap())
            .unwrap();
        prepare_native(&mut ctx, tip, KEY, None).unwrap().unwrap()
    } else if matches!(point.as_str(), "native-exchanged" | "merge-exchanged") {
        let tip = ctx
            .repo
            .frozen_branch_tip(&"topic".parse().unwrap())
            .unwrap();
        if point == "merge-exchanged" {
            let candidate = compose_merge(&ctx, tip, None).unwrap().unwrap();
            prepare_clean_merge(&mut ctx, candidate, KEY, "Ada", "merge topic").unwrap()
        } else {
            prepare_native(&mut ctx, tip, KEY, None).unwrap().unwrap()
        }
    } else {
        prepare_test(&mut ctx)
    };
    match point.as_str() {
        "prepared" | "shelf-prepared" => {}
        "exchanged"
        | "git-exchanged"
        | "git-replay-exchanged"
        | "git-merge-exchanged"
        | "git-integrated-replay-exchanged"
        | "git-replay-resolution-exchanged"
        | "shelf-exchanged"
        | "shelf-apply-exchanged"
        | "shelf-resolution-exchanged"
        | "native-exchanged"
        | "restack-exchanged"
        | "replacement-exchanged"
        | "merge-exchanged"
        | "pick-exchanged"
        | "revert-exchanged"
        | "revert-resolution-exchanged"
        | "pick-resolution-exchanged"
        | "resolution-exchanged" => {
            let dest = ctx
                .workspace
                .destination(&prepared.changes[0].path)
                .unwrap();
            dest.effect(&prepared.stage, "0", true, true).unwrap();
            // Exit immediately after the actual rename, with no dir sync,
            // postcheck, progress write, receipt, or Rust drop/DB close.
        }
        "shelf-new-moved" | "removed-directory" => {
            let dest = ctx
                .workspace
                .destination(&prepared.changes[0].path)
                .unwrap();
            dest.effect(&prepared.stage, "0", true, false).unwrap();
        }
        "installed-directory" => {
            let dest = ctx
                .workspace
                .destination(&prepared.changes[3].path)
                .unwrap();
            dest.effect(&prepared.stage, "3", false, true).unwrap();
        }
        "finished" => {
            prepared.apply(&mut ctx).unwrap();
        }
        point => panic!("unexpected exit point {point}"),
    }
    std::process::exit(86);
}

#[cfg(feature = "experimental-large-blobs")]
#[test]
fn wide_workspace_move_resumes_at_the_witness_bound() {
    use std::os::unix::fs::MetadataExt as _;

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("wide");
    let sibling = temp.path().join("sibling");
    let main = "main".parse().unwrap();
    let topic = "topic".parse().unwrap();
    fs::create_dir(&project).unwrap();
    let files = (0..MAX_FILES)
        .map(|i| format!("file-{i:04}"))
        .collect::<Vec<_>>();
    for name in &files {
        fs::write(project.join(name), b"base").unwrap();
    }
    let mut repo = Repository::init(&project).unwrap();
    let good = repo
        .commit_worktree(
            &CaptureScope::recursive(&project, vec![vec![]]).unwrap(),
            "Ada",
            "first",
            0,
            "first",
        )
        .unwrap()
        .after;
    repo.change_branch(BranchAction::New, &main, good.generation, "main")
        .unwrap();
    let before = repo.status().unwrap();
    Repository::add_worktree(&project, None, &sibling).unwrap();
    let mut worker = Repository::open(&sibling).unwrap();
    worker
        .change_branch(BranchAction::New, &topic, 0, "topic")
        .unwrap();
    for name in &files {
        fs::write(sibling.join(name), b"target").unwrap();
    }
    let target = worker
        .commit_worktree(
            &CaptureScope::tracked(&sibling).unwrap(),
            "Ada",
            "second",
            1,
            "second",
        )
        .unwrap()
        .after;
    worker
        .change_branch(BranchAction::Detach, &topic, target.generation, "detach")
        .unwrap();
    let note = project.join("private-note");
    fs::write(&note, b"untracked notes").unwrap();
    let inode = note.metadata().unwrap().ino();
    simulate_exit(&project, "exchanged");
    assert_eq!(repo.status().unwrap(), before);
    let (plan, _) = Plan::read(&repo.connection, KEY).unwrap();
    assert_eq!(plan.files.len(), MAX_WITNESS_BYTES);
    assert!(repo.selection_receipt(KEY).unwrap().is_none());
    let receipt = Repository::resume_switch(&project).unwrap();
    assert_eq!(receipt.before, before);
    assert_eq!(receipt.after.revision, target.revision);
    assert_eq!(
        Repository::switch_branch(&project, &topic, KEY).unwrap(),
        Some(receipt)
    );
    for name in files {
        assert_eq!(fs::read(project.join(name)).unwrap(), b"target");
    }
    assert_eq!(note.metadata().unwrap().ino(), inode);
    assert_eq!(fs::read(note).unwrap(), b"untracked notes");
}

#[cfg(feature = "experimental-large-blobs")]
#[test]
fn resume_after_moving_a_directory_at_the_expanded_entry_bound() {
    use std::os::unix::fs::MetadataExt as _;

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().canonicalize().unwrap();
    let topic = "topic".parse().unwrap();
    let main = "main".parse().unwrap();
    let mut repo = Repository::init(&project).unwrap();
    let kept = project.join("kept");
    fs::write(&kept, b"base").unwrap();
    let scope = CaptureScope::recursive(&project, vec![vec![]]).unwrap();
    let base = repo
        .commit_worktree(&scope, "Ada", "base", 0, "base")
        .unwrap()
        .after;
    repo.change_branch(BranchAction::New, &topic, base.generation, "topic")
        .unwrap();
    let generation = repo.status().unwrap().generation;
    repo.change_branch(BranchAction::New, &main, generation, "main")
        .unwrap();
    let module = project.join("module");
    fs::create_dir(&module).unwrap();
    for i in 0..8191 {
        fs::write(module.join(format!("entry-{i:04}")), b"shared").unwrap();
    }
    let generation = repo.status().unwrap().generation;
    let before = repo
        .commit_worktree(&scope, "Ada", "directory", generation, "directory")
        .unwrap()
        .after;
    let inode = kept.metadata().unwrap().ino();
    let original = module.metadata().unwrap().ino();
    simulate_exit(&project, "removed-directory");
    assert!(!module.exists());
    assert_eq!(repo.status().unwrap(), before);
    assert!(repo.receipt(KEY).unwrap().is_none());
    let escrow = project.join(".avc").join(stage_name(KEY)).join("0");
    assert_eq!(escrow.metadata().unwrap().ino(), original);
    assert_eq!(fs::read_dir(&escrow).unwrap().count(), 8191);
    let receipt = Repository::resume_switch(&project).unwrap();
    assert_eq!(receipt.before, before);
    assert_eq!(receipt.after.revision, base.revision);
    assert_eq!(
        Repository::switch_branch(&project, &topic, KEY).unwrap(),
        Some(receipt)
    );
    assert!(!module.exists());
    assert_eq!(fs::read(&kept).unwrap(), b"base");
    assert_eq!(kept.metadata().unwrap().ino(), inode);
}

#[cfg(feature = "experimental-large-blobs")]
#[test]
fn resume_with_a_full_incoming_byte_budget_and_a_displaced_file() {
    use std::os::unix::fs::MetadataExt as _;

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("editor");
    let author = temp.path().join("author");
    let first = project.join("asset-0");
    let topic = "topic".parse().unwrap();
    fs::create_dir(&project).unwrap();
    fs::write(&first, b"x").unwrap();
    let mut repo = Repository::init(&project).unwrap();
    let old = repo
        .commit_worktree(
            &CaptureScope::recursive(&project, vec![vec![]]).unwrap(),
            "Ada",
            "old",
            0,
            "old",
        )
        .unwrap()
        .after;
    repo.change_branch(
        BranchAction::New,
        &"main".parse().unwrap(),
        old.generation,
        "main",
    )
    .unwrap();
    let before = repo.status().unwrap();
    Repository::add_worktree(&project, None, &author).unwrap();
    let mut peer = Repository::open(&author).unwrap();
    peer.change_branch(BranchAction::New, &topic, 0, "topic")
        .unwrap();
    let saved = {
        let mut engine = Engine::new();
        let blob = engine.blob(vec![0xa7; MAX_BLOB_BYTES]).unwrap();
        let root = engine
            .directory(
                (0..8)
                    .map(|i| {
                        (
                            format!("asset-{i}").into_bytes(),
                            Entry::File {
                                blob,
                                executable: i % 2 == 0,
                            },
                        )
                    })
                    .collect(),
            )
            .unwrap();
        peer.commit_source(&engine, root, 1, "add repeated assets")
            .unwrap()
            .after
    };
    let target = peer
        .commit("Ada", "assets", saved.generation, "assets")
        .unwrap()
        .after;
    peer.change_branch(BranchAction::Detach, &topic, target.generation, "detach")
        .unwrap();
    drop(peer);

    let original = first.metadata().unwrap().ino();
    simulate_exit(&project, "exchanged");
    assert_eq!(repo.status().unwrap(), before);
    assert!(repo.selection_receipt(KEY).unwrap().is_none());
    let escrow = project.join(".avc").join(stage_name(KEY)).join("0");
    assert_eq!(escrow.metadata().unwrap().ino(), original);
    assert_eq!(fs::read(&escrow).unwrap(), b"x");
    assert!(!project.join("asset-1").exists());
    let receipt = Repository::resume_switch(&project).unwrap();
    assert_eq!(receipt.before, before);
    assert_eq!(receipt.after.root, target.root);
    assert_eq!(receipt.after.revision, target.revision);
    for i in 0..8 {
        let meta = project.join(format!("asset-{i}")).metadata().unwrap();
        assert_eq!(meta.len(), MAX_BLOB_BYTES as u64);
        assert_eq!(meta.mode() & 0o100 != 0, i % 2 == 0);
    }
    assert_eq!(
        Repository::switch_branch(&project, &topic, KEY).unwrap(),
        Some(receipt)
    );
}

#[test]
fn process_death_before_and_after_exchange_and_after_commit_is_reconcilable() {
    for point in ["prepared", "exchanged", "installed-directory", "finished"] {
        let seed = Seed::new();
        seed.simulate_exit(point);
        let mut repo = Repository::open(&seed.project).unwrap();
        let stage = seed.project.join(".avc").join(stage_name(KEY));
        if point == "installed-directory" {
            assert_eq!(
                fs::read(seed.project.join("modules/code")).unwrap(),
                b"code"
            );
            assert!(!stage.join("3").exists());
        }
        let bytes = if matches!(point, "prepared" | "installed-directory") {
            b"before a".as_slice()
        } else {
            b"after a"
        };
        assert_eq!(fs::read(seed.project.join("a")).unwrap(), bytes);
        if point != "finished" {
            assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
            assert_eq!(repo.status().unwrap(), seed.from);
            assert!(repo.receipt(KEY).unwrap().is_none());
            assert_eq!(
                Repository::pending_switch(&seed.project)
                    .unwrap()
                    .unwrap()
                    .1,
                KEY
            );
            // No competing selection operation in the affected worktree.
            assert!(matches!(
                repo.commit("Ada", "blocked", seed.from.generation, "blocked"),
                Err(Error::SwitchPending)
            ));
            // The DB boundary protects even writers that don't call publish.
            assert!(
                repo.connection
                    .execute(
                        "UPDATE selection SET generation = generation + 1 WHERE worktree = 1",
                        []
                    )
                    .is_err()
            );
            assert!(repo.connection.execute("UPDATE branches SET worktree = 2, detached_revision = NULL WHERE name = 'topic'", []).is_err());
            assert!(
                repo.connection
                    .execute("DELETE FROM branches WHERE name = 'topic'", [])
                    .is_err()
            );
            assert!(
                repo.change_detached_branch_name(
                    &"topic".parse().unwrap(),
                    crate::repository::BranchNameChange::Rename("renamed".parse().unwrap()),
                    "rename-reserved",
                )
                .is_err()
            );
            assert!(
                repo.branch_name_receipt("rename-reserved")
                    .unwrap()
                    .is_none()
            );
            let mut sibling = Repository::open(&seed.sibling).unwrap();
            assert!(
                sibling
                    .change_branch(
                        BranchAction::Attach,
                        &"topic".parse().unwrap(),
                        seed.to.generation + 1,
                        "compete"
                    )
                    .is_err()
            );
            fs::write(seed.sibling.join("a"), b"other worktree is independent").unwrap();
            sibling
                .commit_worktree(
                    &CaptureScope::tracked(&seed.sibling).unwrap(),
                    "Ada",
                    "separate",
                    seed.to.generation + 1,
                    "separate",
                )
                .unwrap();
            assert!(matches!(
                Repository::backup_to(&seed.project, &seed.project.join("backup")),
                Err(Error::SwitchPending)
            ));
            Repository::resume_switch(&seed.project).unwrap();
        }
        let receipt = repo.selection_receipt(KEY).unwrap().unwrap();
        assert_eq!(receipt.before, seed.from);
        assert_eq!(receipt.after.revision, seed.to.revision);
        assert_eq!(receipt.after.generation, seed.from.generation + 1);
        assert_eq!(repo.status().unwrap(), receipt.after);
        assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"after a");
        assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"after b");
        assert_eq!(fs::read(stage.join("0")).unwrap(), b"before a");
        assert_eq!(fs::read(stage.join("1")).unwrap(), b"before b");
        assert_eq!(Repository::pending_switch(&seed.project).unwrap(), None);
        assert_eq!(
            Repository::switch_branch(&seed.project, &"topic".parse().unwrap(), KEY).unwrap(),
            Some(receipt)
        );
    }
}

#[test]
fn concurrent_atomic_save_is_escrowed_and_later_live_edits_block_resume() {
    let seed = Seed::new();
    let mut ctx = Context::open(&seed.project).unwrap();
    let prepared = prepare_test(&mut ctx);
    let dest = ctx
        .workspace
        .destination(&prepared.changes[0].path)
        .unwrap();
    let witness = &prepared.files[0];
    let check = || {
        orientation(
            &dest,
            &prepared.stage,
            "0",
            witness,
            &prepared.data.view(&ctx.repo.connection),
            &prepared.changes[0],
        )
    };
    assert!(!check().unwrap());
    assert!(
        Context::open(&seed.project).is_err(),
        "another switch got the held flock"
    );
    let saved = seed.project.join("editor-temp");
    fs::write(&saved, b"new inode with editor data").unwrap();
    fs::rename(saved, seed.project.join("a")).unwrap();
    // Model an atomic editor save in the window immediately before rename.
    dest.effect(&prepared.stage, "0", true, true).unwrap();
    assert!(check().unwrap_err().to_string().contains("unexpected file"));
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"after a");
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
    drop(ctx);
    let stage = seed.project.join(".avc").join(stage_name(KEY));
    assert_eq!(
        fs::read(stage.join("0")).unwrap(),
        b"new inode with editor data"
    );
    fs::write(seed.project.join("a"), b"still later editor save").unwrap();
    assert!(Repository::resume_switch(&seed.project).is_err());
    assert_eq!(Repository::abort_switch(&seed.project).unwrap(), KEY);
    assert_eq!(
        fs::read(seed.project.join("a")).unwrap(),
        b"still later editor save"
    );
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
    assert_eq!(
        fs::read(stage.join("0")).unwrap(),
        b"new inode with editor data"
    );
    assert_eq!(Repository::pending_switch(&seed.project).unwrap(), None);
    assert_eq!(
        Repository::open(&seed.project).unwrap().status().unwrap(),
        seed.from
    );
}

#[test]
fn a_concurrent_creation_is_never_replaced_and_an_abort_does_not_need_escrow() {
    let seed = Seed::new();
    let mut ctx = Context::open(&seed.project).unwrap();
    let prepared = prepare_test(&mut ctx);
    let change = &prepared.changes[2];
    assert_eq!(change.path, vec![b"c".to_vec()]);
    let dest = ctx.workspace.destination(&change.path).unwrap();
    assert!(
        !orientation(
            &dest,
            &prepared.stage,
            "2",
            &prepared.files[2],
            &prepared.data.view(&ctx.repo.connection),
            change
        )
        .unwrap()
    );
    fs::write(seed.project.join("c"), b"editor's new file").unwrap();
    assert!(dest.effect(&prepared.stage, "2", false, true).is_err());
    assert_eq!(
        fs::read(seed.project.join("c")).unwrap(),
        b"editor's new file"
    );
    drop(ctx);
    let stage = seed.project.join(".avc").join(stage_name(KEY));
    assert_eq!(fs::read(stage.join("2")).unwrap(), b"target addition");
    let moved = seed.project.join("moved-stage");
    fs::rename(&stage, &moved).unwrap();
    assert!(Repository::resume_switch(&seed.project).is_err());
    assert_eq!(Repository::abort_switch(&seed.project).unwrap(), KEY);
    assert_eq!(fs::read(moved.join("2")).unwrap(), b"target addition");
    assert_eq!(
        fs::read(seed.project.join("c")).unwrap(),
        b"editor's new file"
    );
    assert_eq!(
        Repository::open(&seed.project).unwrap().status().unwrap(),
        seed.from
    );
}

#[test]
fn raced_creation_inside_a_removed_directory_survives_in_escrow() {
    let seed = Seed::new();
    Repository::switch_branch(&seed.project, &"topic".parse().unwrap(), KEY).unwrap();
    let key = "local-00000000000000000000000000000002";
    let mut ctx = Context::open(&seed.project).unwrap();
    let (from, previous) = ctx.repo.branch_context().unwrap();
    let p = prepare(&mut ctx, &"main".parse().unwrap(), key, from, previous).unwrap();
    let change = &p.changes[3];
    assert_eq!(change.path, vec![b"modules".to_vec()]);
    let dest = ctx.workspace.destination(&change.path).unwrap();
    let source = p.data.view(&ctx.repo.connection);
    assert!(!orientation(&dest, &p.stage, "3", &p.files[3], &source, change).unwrap());
    fs::write(
        seed.project.join("modules/empty/new"),
        b"editor stayed in this directory",
    )
    .unwrap();
    dest.effect(&p.stage, "3", true, false).unwrap();
    dest.sync(&p.stage).unwrap();
    assert!(
        orientation(&dest, &p.stage, "3", &p.files[3], &source, change)
            .unwrap_err()
            .to_string()
            .contains("unexpected entry new")
    );
    drop(ctx);
    assert!(Repository::resume_switch(&seed.project).is_err());
    assert_eq!(Repository::abort_switch(&seed.project).unwrap(), key);
    assert_eq!(
        Repository::open(&seed.project).unwrap().status().unwrap(),
        from
    );
    let escrow = seed.project.join(".avc").join(stage_name(key)).join("3");
    assert_eq!(
        fs::read(escrow.join("empty/new")).unwrap(),
        b"editor stayed in this directory"
    );
    assert_eq!(fs::read(escrow.join("code")).unwrap(), b"code");
    assert!(!seed.project.join("modules").exists());
}

#[test]
fn interrupted_directory_replacement_resumes_only_if_escrow_still_matches() {
    for late_creation in [false, true] {
        let seed = Seed::new();
        let switch = "local-00000000000000000000000000000002";
        let before = Repository::switch_branch(&seed.project, &"topic".parse().unwrap(), switch)
            .unwrap()
            .unwrap()
            .after;
        let mut author = Repository::open(&seed.sibling).unwrap();
        let (base, mut engine) = author.load().unwrap();
        assert_eq!(base.revision, before.revision);
        let path = vec![b"modules".to_vec()];
        let expected = engine.read(base.root, &path).unwrap();
        let blob = engine
            .blob(b"regular file in place of a directory".to_vec())
            .unwrap();
        let root = engine
            .edit(
                base.root,
                &[crate::engine::Edit {
                    path,
                    expected,
                    value: Entry::File {
                        blob,
                        executable: false,
                    },
                }],
            )
            .unwrap();
        let saved = author
            .commit_source(&engine, root, base.generation, "replace directory")
            .unwrap()
            .after;
        let committed = author
            .commit("Ada", "replace directory", saved.generation, "replacement")
            .unwrap()
            .after;
        let name = "replacement".parse().unwrap();
        let attached = author
            .change_branch(
                BranchAction::New,
                &name,
                committed.generation,
                "name replacement",
            )
            .unwrap()
            .after;
        author
            .change_branch(
                BranchAction::Detach,
                &name,
                attached.generation,
                "detach replacement",
            )
            .unwrap();
        drop(author);

        seed.simulate_exit("replacement-exchanged");
        let repo = Repository::open(&seed.project).unwrap();
        assert_eq!(repo.status().unwrap(), before);
        assert!(repo.receipt(KEY).unwrap().is_none());
        let escrow = seed.project.join(".avc").join(stage_name(KEY)).join("0");
        assert_eq!(fs::read(escrow.join("code")).unwrap(), b"code");
        let live = seed.project.join("modules");
        assert_eq!(
            fs::read(&live).unwrap(),
            b"regular file in place of a directory"
        );
        if late_creation {
            let late = escrow.join("empty/late");
            fs::write(&late, b"an edit after the exchange").unwrap();
            let error = Repository::resume_switch(&seed.project).unwrap_err();
            assert!(error.to_string().contains("unexpected entry late"));
            assert_eq!(repo.status().unwrap(), before);
            assert_eq!(Repository::abort_switch(&seed.project).unwrap(), KEY);
            assert_eq!(fs::read(late).unwrap(), b"an edit after the exchange");
            assert!(live.is_file(), "abort does not undo the exchange");
        } else {
            let receipt = Repository::resume_switch(&seed.project).unwrap();
            assert_eq!(receipt.after.revision, committed.revision);
            assert_eq!(
                repo.receipt(KEY).unwrap(),
                Some(Receipt::Selection(receipt))
            );
            assert_eq!(fs::read(escrow.join("code")).unwrap(), b"code");
        }
    }
}

#[test]
fn pinned_pull_does_not_follow_a_different_branch_at_the_same_tip() {
    let seed = Seed::new();
    let basis = Repository::pin_branch_advance(&seed.project).unwrap();
    let mut repo = Repository::open(&seed.project).unwrap();
    repo.change_branch(
        BranchAction::New,
        &"another".parse().unwrap(),
        seed.from.generation,
        "changed-branch",
    )
    .unwrap();
    let changed = repo.branch_context().unwrap();
    assert_eq!(changed.0.revision, seed.from.revision);
    let tip = seed.to.revision.unwrap();
    let error = Repository::advance_pinned_branch(&seed.project, tip, KEY, &basis).unwrap_err();
    assert!(error.to_string().contains("changed during fetch"));
    assert_eq!(repo.branch_context().unwrap(), changed);
    assert!(repo.receipt(KEY).unwrap().is_none());
    assert!(Repository::pending_switch(&seed.project).unwrap().is_none());
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"before a");
}

#[test]
fn interrupted_native_advance_recovers_without_reattaching_the_branch() {
    let seed = Seed::new();
    let tip = seed.to.revision.unwrap();
    seed.simulate_exit("native-exchanged");
    let repo = Repository::open(&seed.project).unwrap();
    assert_eq!(repo.status().unwrap(), seed.from);
    assert!(repo.receipt(KEY).unwrap().is_none());
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"after a");
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
    let receipt = Repository::resume_switch(&seed.project).unwrap();
    assert!(
        matches!(&receipt.operation, Operation::BranchAdvance { name } if name.as_str() == "main")
    );
    assert_eq!(receipt.after.revision, Some(tip));
    assert_eq!(
        repo.branch_context().unwrap(),
        (receipt.after, Some("main".parse().unwrap()))
    );
    assert_eq!(
        repo.frozen_branch_tip(&"topic".parse().unwrap()).unwrap(),
        tip
    );
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"after b");
    assert_eq!(
        Repository::advance_branch_here(&seed.project, tip, KEY).unwrap(),
        Some(receipt)
    );
}

#[test]
fn interrupted_pick_resolution_keeps_the_exact_preparation_until_finish() {
    let seed = Seed::new();
    fs::write(seed.project.join("a"), b"local a").unwrap();
    let mut repo = Repository::open(&seed.project).unwrap();
    let picked = picked_revision(&repo);
    let local = repo
        .commit_worktree(
            &CaptureScope::new(&seed.project, vec![vec![b"a".to_vec()]]).unwrap(),
            "Ada",
            "local a",
            seed.from.generation,
            "local a",
        )
        .unwrap()
        .after;
    let draft = Repository::prepare_cherry_pick(&seed.project, picked, DRAFT).unwrap();
    let root = repo.revision(picked).unwrap().root;
    let engine = repo.load_root(root).unwrap();
    let saved = repo
        .commit_source(&engine, root, draft.after.generation, "take both files")
        .unwrap()
        .after;
    seed.simulate_exit("pick-resolution-exchanged");
    assert_eq!(repo.status().unwrap(), saved);
    assert!(repo.receipt(KEY).unwrap().is_none());
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"after a");
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
    assert!(
        Repository::cancel_cherry_pick(
            &seed.project,
            DRAFT,
            "local-00000000000000000000000000000124"
        )
        .is_err()
    );
    let (plan, state) = Plan::read(&repo.connection, KEY).unwrap();
    assert_eq!(state, 0);
    assert_eq!(plan.live_basis, local.root);
    assert_eq!(plan.from, saved);
    assert_eq!(plan.preparation.as_deref(), Some(DRAFT));
    let receipt = Repository::resume_switch(&seed.project).unwrap();
    assert_eq!(receipt.before, saved);
    assert_eq!(receipt.after, plan.to);
    assert_eq!(
        repo.revision(receipt.after.revision.unwrap())
            .unwrap()
            .parents,
        [local.revision.unwrap()]
    );
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"after b");
    assert_eq!(
        Repository::finish_cherry_pick(&seed.project, DRAFT, "Ada", "finished pick", KEY).unwrap(),
        receipt
    );
    assert!(
        active_draft(&repo.connection, repo.worktree, receipt.after)
            .unwrap()
            .is_none()
    );
}

#[test]
fn interrupted_resolution_uses_authored_file_basis_but_fences_the_saved_root() {
    let seed = Seed::new();
    let tip = seed.to.revision.unwrap();
    fs::write(seed.project.join("a"), b"local a").unwrap();
    let mut repo = Repository::open(&seed.project).unwrap();
    let local = repo
        .commit_worktree(
            &CaptureScope::new(&seed.project, vec![vec![b"a".to_vec()]]).unwrap(),
            "Ada",
            "local a",
            seed.from.generation,
            "local a",
        )
        .unwrap()
        .after;
    let prepare = Repository::prepare_branch_merge(&seed.project, tip, DRAFT).unwrap();
    let engine = repo.load_root(seed.to.root).unwrap();
    let resolved = repo
        .commit_source(
            &engine,
            seed.to.root,
            prepare.after.generation,
            "choose incoming",
        )
        .unwrap()
        .after;
    seed.simulate_exit("resolution-exchanged");
    assert_eq!(repo.status().unwrap(), resolved);
    assert_ne!(resolved.root, local.root);
    assert_eq!(
        Repository::pending_merge(&seed.project).unwrap(),
        Some(prepare)
    );
    assert!(
        Repository::cancel_branch_merge(
            &seed.project,
            DRAFT,
            "local-00000000000000000000000000000124"
        )
        .is_err()
    );
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"after a");
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
    let (plan, state) = Plan::read(&repo.connection, KEY).unwrap();
    assert_eq!(state, 0);
    assert_eq!(plan.live_basis, local.root);
    assert_eq!(plan.from, resolved);
    assert_eq!(plan.preparation.as_deref(), Some(DRAFT));
    let receipt = Repository::resume_switch(&seed.project).unwrap();
    assert_eq!(receipt.before, resolved);
    assert_eq!(receipt.after, plan.to);
    assert_eq!(
        repo.revision(plan.to.revision.unwrap()).unwrap().parents,
        [local.revision.unwrap(), tip]
    );
    assert!(Repository::pending_merge(&seed.project).unwrap().is_none());
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"after b");
    assert_eq!(
        Repository::finish_branch_merge(&seed.project, DRAFT, "Ada", "finish merge", KEY).unwrap(),
        receipt
    );
}

#[test]
fn finishing_merge_refuses_a_damaged_discarded_conflict_candidate() {
    let seed = Seed::new();
    let tip = seed.to.revision.unwrap();
    let mut repo = Repository::open(&seed.project).unwrap();
    fs::write(seed.project.join("a"), b"local a").unwrap();
    repo.commit_worktree(
        &CaptureScope::new(&seed.project, vec![vec![b"a".to_vec()]]).unwrap(),
        "Ada",
        "local a",
        seed.from.generation,
        "local a",
    )
    .unwrap();
    let draft = Repository::prepare_branch_merge(&seed.project, tip, DRAFT).unwrap();
    let engine = repo.load_root(seed.to.root).unwrap();
    let resolved = repo
        .commit_source(
            &engine,
            seed.to.root,
            draft.after.generation,
            "take incoming",
        )
        .unwrap()
        .after;
    // Both authored histories and the selected resolution remain intact.
    // Only the original preparation references this conflict candidate.
    repo.connection
        .execute_batch("DROP TRIGGER objects_no_update")
        .unwrap();
    assert_eq!(
        repo.connection
            .execute(
                "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
                [draft.after.root.to_bytes().unwrap()],
            )
            .unwrap(),
        1
    );
    let error =
        Repository::finish_branch_merge(&seed.project, DRAFT, "Ada", "merge", KEY).unwrap_err();
    assert!(error.to_string().contains("hash mismatch"), "{error}");
    assert_eq!(repo.status().unwrap(), resolved);
    assert!(repo.receipt(KEY).unwrap().is_none());
    assert!(Repository::pending_switch(&seed.project).unwrap().is_none());
    assert!(!seed.project.join(".avc").join(stage_name(KEY)).exists());
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"local a");
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
}

#[test]
fn interrupted_merge_resumes_exact_candidate_without_advancing_either_parent_early() {
    let seed = Seed::with_a(b"first\nsecond\nthird\n", b"FIRST\nsecond\nthird\n");
    let tip = seed.to.revision.unwrap();
    fs::write(seed.project.join("a"), b"first\nsecond\nTHIRD\n").unwrap();
    fs::write(seed.project.join("local"), b"editor addition").unwrap();
    let mut repo = Repository::open(&seed.project).unwrap();
    let local = repo
        .commit_worktree(
            &CaptureScope::new(
                &seed.project,
                vec![vec![b"a".to_vec()], vec![b"local".to_vec()]],
            )
            .unwrap(),
            "Ada",
            "local",
            seed.from.generation,
            "local addition",
        )
        .unwrap()
        .after;
    let merged = b"FIRST\nsecond\nTHIRD\n";
    let blob = Id::hash(crate::BLOB_KIND, merged).unwrap();
    assert!(
        read_object_optional(&repo.connection, blob)
            .unwrap()
            .is_none()
    );
    seed.simulate_exit("merge-exchanged");
    assert_eq!(repo.status().unwrap(), local);
    assert!(repo.receipt(KEY).unwrap().is_none());
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), merged);
    assert_eq!(
        read_object_optional(&repo.connection, blob)
            .unwrap()
            .as_deref(),
        Some(merged.as_slice())
    );
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");

    let (plan, state) = Plan::read(&repo.connection, KEY).unwrap();
    let candidate = plan.to.revision.unwrap();
    assert_eq!(state, 0);
    assert_eq!(
        repo.revision(candidate).unwrap().parents,
        [local.revision.unwrap(), tip]
    );
    assert_eq!(
        repo.frozen_branch_tip(&"topic".parse().unwrap()).unwrap(),
        tip
    );
    let receipt = Repository::resume_switch(&seed.project).unwrap();
    assert_eq!(receipt.after, plan.to);
    assert_eq!(
        receipt.operation,
        Operation::BranchMerge {
            name: "main".parse().unwrap(),
            parent: tip,
            preparation: None,
        }
    );
    assert_eq!(
        repo.branch_context().unwrap(),
        (plan.to, Some("main".parse().unwrap()))
    );
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"after b");
    assert_eq!(
        fs::read(seed.project.join("local")).unwrap(),
        b"editor addition"
    );
    assert_eq!(
        Repository::merge_branch_here(&seed.project, tip, "Ada", "merge topic", KEY).unwrap(),
        Some(receipt)
    );
}

// In Seed, the two-file edit predates the two commits adding paths.
fn picked_revision(repo: &Repository) -> Id {
    let tip = repo.frozen_branch_tip(&"topic".parse().unwrap()).unwrap();
    let prior = repo.revision(tip).unwrap().parents[0];
    repo.revision(prior).unwrap().parents[0]
}

#[test]
fn interrupted_pick_resumes_a_single_parent_candidate_without_touching_other_edits() {
    let seed = Seed::new();
    fs::write(seed.project.join("note"), b"local note").unwrap();
    seed.simulate_exit("pick-exchanged");
    let mut repo = Repository::open(&seed.project).unwrap();
    let picked = picked_revision(&repo);
    assert_eq!(repo.status().unwrap(), seed.from);
    assert!(repo.receipt(KEY).unwrap().is_none());
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"after a");
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
    let (plan, state) = Plan::read(&repo.connection, KEY).unwrap();
    assert_eq!(state, 0);
    assert_eq!(plan.change, Some(ChangeEdit::Pick(picked)));
    let revision = repo.revision(plan.to.revision.unwrap()).unwrap();
    assert_eq!(revision.parents, [seed.from.revision.unwrap()]);
    assert_ne!(revision.change, repo.revision(picked).unwrap().change);
    assert!(
        repo.commit("Ada", "intervening commit", seed.from.generation, "other")
            .is_err()
    );
    let receipt = Repository::resume_switch(&seed.project).unwrap();
    assert_eq!(receipt.after, plan.to);
    assert_eq!(
        receipt.operation,
        Operation::BranchPick {
            name: "main".parse().unwrap(),
            picked,
            preparation: None,
        }
    );
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"after b");
    assert_eq!(fs::read(seed.project.join("note")).unwrap(), b"local note");
    assert!(!seed.project.join("c").exists());
    assert_eq!(
        Repository::cherry_pick_here(&seed.project, picked, "Ada", "take edits", KEY).unwrap(),
        receipt
    );
    assert!(matches!(
        Repository::cherry_pick_here(&seed.project, picked, "Ada", "different intent", KEY),
        Err(Error::RequestKeyReuse(_))
    ));
    assert!(
        repo.undo(KEY, receipt.after.generation, "cannot-undo")
            .is_err()
    );
}

#[test]
fn interrupted_revert_retains_the_old_branch_until_exact_finish() {
    for resolve in [false, true] {
        let seed = Seed::new();
        let advance_key = "local-00000000000000000000000000000002";
        let mut basis =
            Repository::advance_branch_here(&seed.project, seed.to.revision.unwrap(), advance_key)
                .unwrap()
                .unwrap()
                .after;
        let mut repo = Repository::open(&seed.project).unwrap();
        let reverted = picked_revision(&repo);
        let (before, prep) = if resolve {
            fs::write(seed.project.join("a"), b"newer a").unwrap();
            basis = repo
                .commit_worktree(
                    &CaptureScope::new(&seed.project, vec![vec![b"a".to_vec()]]).unwrap(),
                    "Ada",
                    "edit a again",
                    basis.generation,
                    "newer a",
                )
                .unwrap()
                .after;
            let draft = Repository::prepare_revert(&seed.project, reverted, DRAFT).unwrap();
            let mut engine = repo.load_roots([draft.after.root, seed.from.root]).unwrap();
            let a = vec![b"a".to_vec()];
            let conflict = engine.read(draft.after.root, &a).unwrap();
            assert!(matches!(conflict, Entry::Conflict(_)));
            let original = engine.read(seed.from.root, &a).unwrap();
            let root = engine
                .edit(
                    draft.after.root,
                    &[crate::engine::Edit {
                        path: a,
                        expected: conflict,
                        value: original,
                    }],
                )
                .unwrap();
            let saved = repo
                .commit_source(&engine, root, draft.after.generation, "choose original")
                .unwrap()
                .after;
            (saved, Some(DRAFT))
        } else {
            (basis, None)
        };
        fs::write(seed.project.join("c"), b"later editor bytes").unwrap();
        seed.simulate_exit(if resolve {
            "revert-resolution-exchanged"
        } else {
            "revert-exchanged"
        });
        assert_eq!(repo.status().unwrap(), before);
        assert!(repo.receipt(KEY).unwrap().is_none());
        assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"before a");
        assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"after b");
        if resolve {
            assert!(
                Repository::cancel_revert(
                    &seed.project,
                    DRAFT,
                    "local-00000000000000000000000000000124"
                )
                .is_err()
            );
        }
        let (plan, state) = Plan::read(&repo.connection, KEY).unwrap();
        assert_eq!(state, 0);
        assert_eq!(plan.change, Some(ChangeEdit::Revert(reverted)));
        assert_eq!(plan.preparation.as_deref(), prep);
        assert_eq!(plan.live_basis, basis.root);
        let receipt = Repository::resume_switch(&seed.project).unwrap();
        assert_eq!(receipt.after, plan.to);
        assert_eq!(
            receipt.operation,
            Operation::BranchRevert {
                name: "main".parse().unwrap(),
                reverted,
                preparation: prep.map(str::to_owned),
            }
        );
        assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
        assert_eq!(
            fs::read(seed.project.join("c")).unwrap(),
            b"later editor bytes"
        );
        let retry = if let Some(preparation) = prep {
            Repository::finish_revert(&seed.project, preparation, "Ada", "reverse edits", KEY)
        } else {
            Repository::revert_here(&seed.project, reverted, "Ada", "reverse edits", KEY)
        };
        assert_eq!(retry.unwrap(), receipt);
        assert!(matches!(
            Repository::cherry_pick_here(&seed.project, reverted, "Ada", "reverse edits", KEY),
            Err(Error::RequestKeyReuse(_))
        ));
        assert!(
            active_draft(&repo.connection, repo.worktree, receipt.after)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn interrupted_git_advance_resumes_the_reserved_observation_without_contacting_git() {
    interrupted_git_move(false, true, false, false);
}

#[test]
fn interrupted_git_replay_resumes_and_preserves_the_original_native_tip() {
    interrupted_git_move(true, false, false, false);
}

#[test]
fn interrupted_shared_prefix_replay_resumes_with_exact_continuation_origins() {
    interrupted_git_move(true, true, false, false);
}

#[test]
fn interrupted_git_resolution_resumes_with_saved_resolution_and_live_before_image() {
    interrupted_git_move(true, true, true, false);
}

#[test]
fn interrupted_mixed_replay_resumes_with_the_exact_second_parent_observation() {
    interrupted_git_move(true, true, false, true);
}

#[test]
fn interrupted_mixed_replay_resolution_uses_the_authored_live_basis() {
    interrupted_git_move(true, true, true, true);
}

fn interrupted_git_move(rebase: bool, publish_prefix: bool, conflict: bool, integrated: bool) {
    use crate::git::{GitHttpsOptions, GitOid, GitUpstream};
    fn git(path: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(path)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {:?}", out.stderr);
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let remote = root.join("peer.git");
    let editor = root.join("editor");
    let peer = root.join("peer");
    let remote_path = remote.to_str().unwrap();
    let options = GitHttpsOptions::default();
    git(
        &root,
        &["init", "--bare", "--object-format=sha1", remote_path],
    );
    git(
        &root,
        &[
            "init",
            "-b",
            "main",
            "--object-format=sha1",
            peer.to_str().unwrap(),
        ],
    );
    let commit = |bytes: &[u8]| -> GitOid {
        fs::write(peer.join("a"), bytes).unwrap();
        git(&peer, &["add", "a"]);
        git(
            &peer,
            &[
                "-c",
                "user.name=Peer",
                "-c",
                "user.email=peer@example.test",
                "commit",
                "-m",
                "Edit a",
            ],
        );
        git(&peer, &["push", remote_path, "main"]);
        git(&peer, &["rev-parse", "HEAD"]).parse().unwrap()
    };
    let first = commit(b"first");
    let upstream = GitUpstream::new(remote_path, "refs/heads/main").unwrap();
    Repository::clone_git(&upstream, Some(first), &options, &editor).unwrap();
    let name = "origin/main".parse().unwrap();
    let mut repo = Repository::open(&editor).unwrap();
    let authored = repo
        .commit(
            "Native <native@example.test>",
            "Publish A",
            repo.status().unwrap().generation,
            "author-a",
        )
        .unwrap()
        .after
        .revision
        .unwrap();
    let local = if publish_prefix {
        assert!(matches!(
            repo.push_git(&name, 1, first, authored, "push-a").unwrap(),
            GitPushResult::Acknowledged(_)
        ));
        git(&peer, &["fetch", remote_path, "main"]);
        git(&peer, &["reset", "--hard", "FETCH_HEAD"]);
        if rebase {
            let prior = repo.status().unwrap();
            let receipt = if conflict {
                fs::write(editor.join("a"), b"local").unwrap();
                repo.commit_worktree(
                    &CaptureScope::tracked(&editor).unwrap(),
                    "Native <native@example.test>",
                    "Unpublished B",
                    prior.generation,
                    "author-b",
                )
            } else {
                repo.commit(
                    "Native <native@example.test>",
                    "Unpublished B",
                    prior.generation,
                    "author-b",
                )
            };
            receipt.unwrap().after.revision.unwrap()
        } else {
            authored
        }
    } else {
        authored
    };
    let second = if integrated {
        let published = git(&peer, &["rev-parse", "HEAD"]);
        let tree = git(&peer, &["rev-parse", "HEAD^{tree}"]);
        let author = ["-c", "user.name=Peer", "-c", "user.email=peer@example.test"];
        let first = first.to_string();
        let side = git(
            &peer,
            &[
                author.as_slice(),
                &["commit-tree", &tree, "-p", &first[5..], "-m", "Side"],
            ]
            .concat(),
        );
        fs::write(peer.join("a"), b"second").unwrap();
        git(&peer, &["add", "a"]);
        let tree = git(&peer, &["write-tree"]);
        let merge = git(
            &peer,
            &[
                author.as_slice(),
                &[
                    "commit-tree",
                    &tree,
                    "-p",
                    &side,
                    "-p",
                    &published,
                    "-m",
                    "Peer merge",
                ],
            ]
            .concat(),
        );
        git(&peer, &["reset", "--hard", &merge]);
        git(&peer, &["push", remote_path, "main"]);
        merge.parse().unwrap()
    } else {
        commit(b"second")
    };
    let pinned = repo.refresh_git(&name, 1, second, "fetch-second").unwrap();
    let authored_departure = repo.status().unwrap();
    if conflict {
        let drafted = if integrated {
            Repository::prepare_git_merge_rebase(
                &editor,
                &name,
                "Native <native@example.test>",
                "Keep both histories",
                DRAFT,
                &options,
            )
        } else {
            Repository::prepare_git_rebase(&editor, &name, DRAFT, &options)
        }
        .unwrap();
        let root = repo.revision(pinned.after.revision).unwrap().root;
        repo.commit_source(
            &repo.load_root(root).unwrap(),
            root,
            drafted.after.generation,
            "resolve",
        )
        .unwrap();
    }
    let departure = repo.branch_context().unwrap();
    let exit = if conflict {
        "git-replay-resolution-exchanged"
    } else if integrated {
        "git-integrated-replay-exchanged"
    } else if rebase {
        "git-replay-exchanged"
    } else {
        "git-exchanged"
    };
    simulate_exit(&editor, exit);
    let stage = editor.join(".avc").join(stage_name(KEY));
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"second");
    assert_eq!(
        fs::read(stage.join("0")).unwrap(),
        if conflict {
            &b"local"[..]
        } else {
            &b"first"[..]
        }
    );
    if conflict {
        let (plan, state) = Plan::read(&repo.connection, KEY).unwrap();
        assert_eq!(state, 0);
        assert_eq!(plan.from, departure.0);
        assert_eq!(plan.live_basis, authored_departure.root);
        assert_ne!(plan.live_basis, plan.from.root);
    }
    assert_eq!(repo.branch_context().unwrap(), departure);
    assert!(repo.receipt(KEY).unwrap().is_none());
    let third = commit(b"third");
    let error = repo
        .refresh_git(&name, 2, third, "fetch-third")
        .unwrap_err();
    assert!(error.to_string().contains("upstream reserved"), "{error}");
    assert_eq!(repo.git_upstream(&name).unwrap().unwrap().commit, second);
    let offline = root.join("offline");
    fs::rename(&remote, &offline).unwrap();
    let completed = Repository::resume_switch(&editor).unwrap();
    let continued = completed.after.revision.unwrap();
    assert_ne!(continued, pinned.after.revision);
    let continued_revision = repo.revision(continued).unwrap();
    if rebase {
        let Operation::GitRebaseHere {
            generation: 2,
            merge_parent,
            replay,
            ..
        } = &completed.operation
        else {
            panic!("wrong resume receipt: {:?}", completed.operation);
        };
        assert_eq!(*merge_parent, integrated.then_some(pinned.after.revision));
        if integrated {
            assert_eq!(replay.base, authored);
            let merged = repo.revision(replay.onto).unwrap();
            assert_eq!(merged.parents, [authored, pinned.after.revision]);
            assert_eq!(
                merged.root,
                repo.revision(pinned.after.revision).unwrap().root
            );
            assert!(repo.git_origin(replay.onto).unwrap().is_none());
        } else if publish_prefix {
            assert_ne!(replay.onto, pinned.after.revision);
            assert_eq!(replay.base, authored);
            assert_eq!(repo.revision(replay.onto).unwrap().parents, [authored]);
            assert_eq!(
                repo.git_origin(replay.onto).unwrap().unwrap().commit,
                second
            );
        } else {
            assert_eq!(replay.onto, pinned.after.revision);
        }
        assert_eq!(
            replay.rewrites,
            [RevisionRewrite {
                before: local,
                after: continued
            }]
        );
        assert_eq!(continued_revision.parents, [replay.onto]);
        assert_eq!(
            continued_revision.change,
            repo.revision(local).unwrap().change
        );
        assert!(repo.git_origin(continued).unwrap().is_none());
    } else {
        assert_eq!(continued_revision.parents, [authored]);
        assert_eq!(repo.git_origin(continued).unwrap().unwrap().commit, second);
        assert!(matches!(
            completed.operation,
            Operation::GitAdvanceHere { generation: 2, .. }
        ));
    }
    assert_eq!(
        repo.branch_context().unwrap(),
        (completed.after, departure.1)
    );
    if integrated {
        let retry = if conflict {
            Repository::continue_git_rebase(&editor, DRAFT, KEY)
        } else {
            Repository::merge_rebase_git_here(
                &editor,
                &name,
                "Native <native@example.test>",
                "Keep both histories",
                KEY,
                &options,
            )
        };
        assert_eq!(retry.unwrap(), completed);
        assert!(matches!(
            Repository::rebase_git_here(&editor, &name, KEY, &options),
            Err(Error::RequestKeyReuse(_))
        ));
        return;
    }
    fs::rename(offline, &remote).unwrap();
    repo.refresh_git(&name, 2, third, "fetch-third").unwrap();
    let update = if rebase {
        Repository::rebase_git_here
    } else {
        Repository::advance_git_here
    };
    if conflict {
        assert_eq!(
            Repository::continue_git_rebase(&editor, DRAFT, KEY).unwrap(),
            completed
        );
        assert!(update(&editor, &name, KEY, &options).is_err());
    } else {
        assert_eq!(update(&editor, &name, KEY, &options).unwrap(), completed);
    }
    assert_eq!(repo.git_upstream(&name).unwrap().unwrap().commit, third);
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"second");
    if rebase {
        if publish_prefix {
            let Operation::GitRebaseHere { replay, .. } = completed.operation else {
                unreachable!()
            };
            let current_base = replay.onto;
            fs::write(editor.join("untracked"), b"note").unwrap();
            let replayed_again = Repository::rebase_git_here(
                &editor,
                &name,
                "local-00000000000000000000000000000004",
                &options,
            )
            .unwrap();
            let Operation::GitRebaseHere {
                replay,
                generation: 3,
                ..
            } = &replayed_again.operation
            else {
                panic!("wrong recovery")
            };
            assert_eq!(replay.base, current_base);
            assert_eq!(replay.rewrites[0].before, continued);
            assert_eq!(repo.revision(replay.onto).unwrap().parents, [current_base]);
            assert_eq!(repo.git_origin(replay.onto).unwrap().unwrap().commit, third);
            let tip = replayed_again.after.revision.unwrap();
            assert_eq!(
                repo.revision(tip).unwrap().change,
                continued_revision.change
            );
            assert_eq!(fs::read(editor.join("untracked")).unwrap(), b"note");
            assert_eq!(fs::read(editor.join("a")).unwrap(), b"third");
            assert!(matches!(
                repo.push_git(&name, 3, third, tip, "publish-replay")
                    .unwrap(),
                GitPushResult::Acknowledged(_)
            ));
            assert_eq!(
                git(&remote, &["rev-parse", "refs/heads/main^1"]),
                third.to_string()[5..]
            );
            git(&remote, &["fsck", "--strict"]);
        }
        return;
    }
    let third_move = Repository::advance_git_here(
        &editor,
        &name,
        "local-00000000000000000000000000000004",
        &options,
    )
    .unwrap();
    let third_native = third_move.after.revision.unwrap();
    assert_eq!(repo.revision(third_native).unwrap().parents, [continued]);
    assert_eq!(
        repo.git_origin(third_native).unwrap().unwrap().commit,
        third
    );
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"third");

    let fourth = commit(b"fourth");
    let fourth_pin = repo.refresh_git(&name, 3, fourth, "fetch-fourth").unwrap();
    // Preserve an already sealed linear continuation when integrating a
    // later Git tip. Death after the exchange leaves the native tip and
    // the exact upstream observation reserved until offline resume.
    simulate_exit(&editor, "git-merge-exchanged");
    assert_eq!(repo.status().unwrap(), third_move.after);
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"fourth");
    assert_eq!(
        fs::read(editor.join(".avc").join(stage_name(DRAFT)).join("0")).unwrap(),
        b"third"
    );
    let (plan, state) = Plan::read(&repo.connection, DRAFT).unwrap();
    assert_eq!(state, 0);
    assert_eq!(plan.upstream, Some((name.clone(), fourth_pin.after)));
    assert_eq!(plan.merge_parent, Some(fourth_pin.after.revision));
    let fifth = commit(b"fifth");
    let error = repo
        .refresh_git(&name, 4, fifth, "fetch-fifth")
        .unwrap_err();
    assert!(error.to_string().contains("upstream reserved"), "{error}");
    let offline = root.join("offline-merge");
    fs::rename(&remote, &offline).unwrap();
    let merged = Repository::resume_switch(&editor).unwrap();
    let recorded = repo.revision(merged.after.revision.unwrap()).unwrap();
    assert_eq!(recorded.parents, [third_native, fourth_pin.after.revision]);
    assert_eq!(
        recorded.root,
        repo.revision(fourth_pin.after.revision).unwrap().root
    );
    assert!(
        matches!(&merged.operation, Operation::GitMergeHere { generation: 4, parent, .. } if *parent == fourth_pin.after.revision)
    );
    assert_eq!(
        Repository::merge_git_here(
            &editor,
            &name,
            "Native <native@example.test>",
            "Keep both histories",
            DRAFT,
            &options,
        )
        .unwrap(),
        merged
    );
    assert!(matches!(
        Repository::advance_git_here(&editor, &name, DRAFT, &options),
        Err(Error::RequestKeyReuse(_))
    ));
}

#[test]
fn explicit_shelf_resumes_a_removed_new_file_without_clobbering_a_recreation() {
    let seed = Seed::new();
    let path = seed.project.join("new");
    fs::write(&path, b"original untracked bytes").unwrap();
    seed.simulate_exit("shelf-new-moved");
    assert!(!path.exists());
    assert_eq!(
        fs::read(seed.project.join(".avc").join(stage_name(KEY)).join("0")).unwrap(),
        b"original untracked bytes"
    );
    fs::write(&path, b"editor recreated file").unwrap();
    assert!(Repository::resume_switch(&seed.project).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"editor recreated file");
    let repo = Repository::open(&seed.project).unwrap();
    assert!(repo.receipt(KEY).unwrap().is_none());
    assert_eq!(repo.status().unwrap(), seed.from);
    fs::remove_file(&path).unwrap();
    let receipt = Repository::resume_switch(&seed.project).unwrap();
    assert_eq!(
        Repository::save_shelf_paths(&seed.project, vec![vec![b"new".to_vec()]], KEY).unwrap(),
        receipt
    );
    assert!(Repository::save_shelf(&seed.project, KEY).is_err());
    Repository::apply_shelf(&seed.project, KEY, DRAFT).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"original untracked bytes");

    // An out-of-band change to the scope is not an alternate replay intent.
    let update = "UPDATE branch_switches SET shelf_scope = zeroblob(32) WHERE request_key = ?1";
    assert!(repo.connection.execute(update, [KEY]).is_err());
    repo.connection
        .execute_batch("DROP TRIGGER switch_plan_state")
        .unwrap();
    repo.connection.execute(update, [KEY]).unwrap();
    let error = repo.receipt(KEY).unwrap_err();
    assert!(error.to_string().contains("checksum"), "{error}");
    assert_eq!(fs::read(&path).unwrap(), b"original untracked bytes");
}

#[test]
fn applying_a_shelf_at_its_exact_base_materializes_only_the_move() {
    let seed = Seed::new();
    fs::write(seed.project.join("a"), b"shelved a").unwrap();
    Repository::save_shelf(&seed.project, DRAFT).unwrap();
    fs::write(seed.project.join("b"), b"later editor write").unwrap();
    let mut ctx = Context::open(&seed.project).unwrap();
    let from = ctx.repo.status().unwrap();
    let prepared = shelf::prepare_shelf(&mut ctx, KEY, shelf::Request::Apply(DRAFT)).unwrap();
    assert_eq!(prepared.changes.len(), 1);
    let rows = prepared.data.records();
    assert_eq!(rows.len(), 2);
    assert!(rows.values().all(|row| row.object().is_none()));
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"before a");
    let receipt = prepared.apply(&mut ctx).unwrap();
    assert!(
        matches!(receipt.operation, Operation::ShelfApply { ref source, preparation: None, .. } if source == DRAFT)
    );
    assert_eq!(receipt.before, from);
    assert_eq!(receipt.after.root, from.root);
    assert_eq!(receipt.after.revision, from.revision);
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"shelved a");
    assert_eq!(
        fs::read(seed.project.join("b")).unwrap(),
        b"later editor write"
    );
    drop(ctx);
    assert_eq!(
        Repository::apply_shelf(&seed.project, DRAFT, KEY).unwrap(),
        receipt
    );
}

#[test]
fn applying_a_shelf_after_advancing_resumes_the_checked_candidate() {
    let seed = Seed::new();
    let a = seed.project.join("a");
    let mut repo = Repository::open(&seed.project).unwrap();
    fs::write(&a, b"first\nsecond\nthird\n").unwrap();
    let scope = CaptureScope::new(&seed.project, vec![vec![b"a".to_vec()]]).unwrap();
    repo.commit_worktree(
        &scope,
        "Ada",
        "base text",
        seed.from.generation,
        "base text",
    )
    .unwrap();
    fs::write(&a, b"FIRST\nsecond\nthird\n").unwrap();
    fs::write(seed.project.join("b"), b"shelved b").unwrap();
    Repository::save_shelf(&seed.project, DRAFT).unwrap();
    fs::write(&a, b"first\nsecond\nTHIRD\n").unwrap();
    fs::write(seed.project.join("c"), b"committed c").unwrap();
    let scope = CaptureScope::new(
        &seed.project,
        vec![vec![b"a".to_vec()], vec![b"c".to_vec()]],
    )
    .unwrap();
    let before_apply = repo
        .commit_worktree(
            &scope,
            "Ada",
            "change another line and path",
            repo.status().unwrap().generation,
            "new head",
        )
        .unwrap()
        .after;
    seed.simulate_exit("shelf-apply-exchanged");
    assert!(repo.receipt(KEY).unwrap().is_none());
    assert_eq!(repo.status().unwrap(), before_apply);
    // This blob was not in any input root. Resume must find the exact merged
    // bytes installed along with the lease, not regenerate them.
    assert_eq!(fs::read(&a).unwrap(), b"FIRST\nsecond\nTHIRD\n");
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
    fs::write(seed.project.join("c"), b"later c").unwrap();
    let receipt = Repository::resume_switch(&seed.project).unwrap();
    assert!(matches!(receipt.operation, Operation::ShelfApply { source, .. } if source == DRAFT));
    assert_eq!(receipt.before.root, receipt.after.root);
    assert_eq!(receipt.after.revision, before_apply.revision);
    assert_eq!(fs::read(&a).unwrap(), b"FIRST\nsecond\nTHIRD\n");
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"shelved b");
    assert_eq!(fs::read(seed.project.join("c")).unwrap(), b"later c");
}

#[test]
fn interrupted_native_pull_replay_keeps_the_old_tip_until_resume() {
    let seed = Seed::new();
    let mut repo = Repository::open(&seed.project).unwrap();
    fs::write(seed.project.join("local"), b"local").unwrap();
    let scope = CaptureScope::new(&seed.project, vec![vec![b"local".to_vec()]]).unwrap();
    let before = repo
        .commit_worktree(&scope, "Ada", "local", seed.from.generation, "local")
        .unwrap()
        .after;
    let (base, onto) = (seed.from.revision.unwrap(), seed.to.revision.unwrap());
    let pin = Repository::pin_branch_advance(&seed.project).unwrap();
    seed.simulate_exit("restack-exchanged");
    assert_eq!(repo.status().unwrap(), before);
    assert!(repo.receipt(KEY).unwrap().is_none());
    let (plan, state) = Plan::read(&repo.connection, KEY).unwrap();
    assert_eq!(state, 0);
    assert!(plan.upstream.is_none());
    assert_eq!(plan.replay.as_ref().unwrap().onto(), onto);
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"after a");
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
    let receipt = Repository::resume_switch(&seed.project).unwrap();
    assert_eq!(receipt.before, before);
    assert_eq!(receipt.after, plan.to);
    assert_eq!(
        repo.revision(receipt.after.revision.unwrap())
            .unwrap()
            .parents,
        [onto]
    );
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"after b");
    assert_eq!(fs::read(seed.project.join("local")).unwrap(), b"local");
    assert_eq!(
        fs::read(seed.project.join(".avc").join(stage_name(KEY)).join("0")).unwrap(),
        b"before a"
    );
    assert_eq!(
        Repository::restack_here(&seed.project, base, onto, Some(before.generation), KEY).unwrap(),
        receipt
    );
    assert_eq!(
        Repository::replay_pinned_branch(&seed.project, onto, KEY, &pin).unwrap(),
        Some(receipt)
    );
}

#[test]
fn interrupted_shelf_resolution_separates_saved_and_live_cas() {
    const SAVE: &str = "local-00000000000000000000000000000133";
    const CANCEL: &str = "local-00000000000000000000000000000134";
    let seed = Seed::new();
    fs::write(seed.project.join("a"), b"shelved a\0").unwrap();
    fs::write(seed.project.join("b"), b"shelved b").unwrap();
    Repository::save_shelf(&seed.project, SAVE).unwrap();
    let shelf = Repository::list_shelves(&seed.project).unwrap().remove(0);
    let mut repo = Repository::open(&seed.project).unwrap();
    fs::write(seed.project.join("a"), b"authored a\0").unwrap();
    let scope = CaptureScope::new(&seed.project, vec![vec![b"a".to_vec()]]).unwrap();
    let authored = repo
        .commit_worktree(
            &scope,
            "Ada",
            "overlap",
            repo.status().unwrap().generation,
            "overlap",
        )
        .unwrap()
        .after;
    let draft = Repository::prepare_shelf_apply(&seed.project, SAVE, DRAFT).unwrap();
    let engine = repo.load_root(shelf.root).unwrap();
    let resolved = repo
        .commit_source(&engine, shelf.root, draft.after.generation, "choose shelf")
        .unwrap()
        .after;
    seed.simulate_exit("shelf-resolution-exchanged");
    assert_eq!(repo.status().unwrap(), resolved);
    assert!(repo.receipt(KEY).unwrap().is_none());
    assert!(Repository::cancel_shelf_apply(&seed.project, DRAFT, CANCEL).is_err());
    let (plan, state) = Plan::read(&repo.connection, KEY).unwrap();
    assert_eq!(state, 0);
    assert_eq!(plan.live_basis, authored.root);
    assert_eq!(plan.from, resolved);
    assert_eq!(plan.preparation.as_deref(), Some(DRAFT));
    assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"shelved a\0");
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
    let receipt = Repository::resume_switch(&seed.project).unwrap();
    assert_eq!(receipt.before, resolved);
    assert_eq!(receipt.after.revision, authored.revision);
    assert_eq!(receipt.after.root, authored.root);
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"shelved b");
    assert_eq!(
        fs::read(seed.project.join(".avc").join(stage_name(KEY)).join("0")).unwrap(),
        b"authored a\0"
    );
    assert_eq!(
        Repository::finish_shelf_apply(&seed.project, DRAFT, KEY).unwrap(),
        receipt
    );
    assert_eq!(Repository::list_shelves(&seed.project).unwrap(), [shelf]);
}

#[test]
fn shelved_bytes_survive_process_exit_before_and_after_a_reset() {
    for point in ["shelf-prepared", "shelf-exchanged"] {
        let seed = Seed::new();
        fs::write(seed.project.join("a"), b"shelved a").unwrap();
        fs::write(seed.project.join("b"), b"shelved b").unwrap();
        let repo = Repository::open(&seed.project).unwrap();
        let body = b"shelved a";
        let blob = Id::hash(crate::BLOB_KIND, body).unwrap();
        assert!(
            read_object_optional(&repo.connection, blob)
                .unwrap()
                .is_none()
        );
        seed.simulate_exit(point);
        assert_eq!(
            read_object_optional(&repo.connection, blob)
                .unwrap()
                .as_deref(),
            Some(body.as_slice())
        );
        assert_eq!(repo.status().unwrap(), seed.from);
        assert!(repo.receipt(KEY).unwrap().is_none());
        let [shelf] = Repository::list_shelves(&seed.project)
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            (shelf.key.as_str(), shelf.state),
            (KEY, ShelfState::Pending)
        );
        assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"shelved b");
        match point {
            "shelf-prepared" => {
                assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"shelved a");
                let finished = Repository::resume_switch(&seed.project).unwrap();
                assert!(
                    matches!(finished.operation, Operation::ShelfSave { root, .. } if root == shelf.root)
                );
                assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
            }
            "shelf-exchanged" => {
                assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"before a");
                assert_eq!(Repository::abort_switch(&seed.project).unwrap(), KEY);
                assert_eq!(repo.status().unwrap(), seed.from);
                assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"before a");
                assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"shelved b");
                assert_eq!(
                    Repository::list_shelves(&seed.project).unwrap()[0].state,
                    ShelfState::Aborted
                );
                // The aborted save retained the exact snapshot. Applying it
                // still won't overwrite live paths that do not match the base.
                assert!(Repository::apply_shelf(&seed.project, KEY, DRAFT).is_err());
                fs::write(seed.project.join("b"), b"before b").unwrap();
            }
            _ => unreachable!(),
        }
        let applied = Repository::apply_shelf(&seed.project, KEY, DRAFT).unwrap();
        assert!(matches!(applied.operation, Operation::ShelfApply { source, .. } if source == KEY));
        assert_eq!(fs::read(seed.project.join("a")).unwrap(), b"shelved a");
        assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"shelved b");
        assert_eq!(repo.status().unwrap().revision, seed.from.revision);
    }
}

#[test]
fn late_open_fd_bytes_survive_interruption_and_prevent_automatic_resume() {
    let seed = Seed::new();
    let mut editor = fs::OpenOptions::new()
        .append(true)
        .open(seed.project.join("a"))
        .unwrap();
    seed.simulate_exit("exchanged");
    let stage = seed.project.join(".avc").join(stage_name(KEY));
    let inspect = || {
        Repository::inspect_pending_move(&seed.project)
            .unwrap()
            .unwrap()
    };
    let initial = inspect();
    assert_eq!(initial.request_key, KEY);
    assert_eq!(initial.target.as_str(), "topic");
    assert!(matches!(
        initial.paths[0].state,
        WorkspacePathState::Applied
    ));
    assert!(initial.paths[0].displaced_file);
    assert!(matches!(initial.paths[1].state, WorkspacePathState::Ready));
    assert!(!initial.paths[1].displaced_file);
    editor.write_all(b" editor added bytes").unwrap();
    let changed = inspect();
    assert_eq!(changed.paths[0].path, vec![b"a".to_vec()]);
    assert!(
        matches!(&changed.paths[0].state, WorkspacePathState::Blocked(reason) if reason.contains("size differs"))
    );
    assert!(changed.paths[0].displaced_file);
    assert_eq!(changed.paths[1], initial.paths[1]);
    assert!(Repository::resume_switch(&seed.project).is_err());
    assert_eq!(fs::read(seed.project.join("b")).unwrap(), b"before b");
    assert_eq!(
        fs::read(stage.join("0")).unwrap(),
        b"before a editor added bytes"
    );
    let recover = |project: &Path, name: &[u8]| {
        Repository::displaced_workspace_file(project, KEY, &[name.to_vec()])
    };
    let recovered = (b"before a editor added bytes".to_vec(), false);
    assert_eq!(recover(&seed.project, b"a").unwrap(), recovered);
    assert!(
        recover(&seed.project, b"b")
            .unwrap_err()
            .to_string()
            .contains("not in escrow")
    );
    assert!(
        recover(&seed.project, b"c")
            .unwrap_err()
            .to_string()
            .contains("path was absent")
    );
    assert!(
        recover(&seed.sibling, b"a")
            .unwrap_err()
            .to_string()
            .contains("different physical worktree")
    );
    assert_eq!(
        Repository::pending_switch(&seed.project)
            .unwrap()
            .unwrap()
            .1,
        KEY
    );
    assert_eq!(Repository::abort_switch(&seed.project).unwrap(), KEY);
    assert!(
        Repository::inspect_pending_move(&seed.project)
            .unwrap()
            .is_none()
    );
    assert_eq!(recover(&seed.project, b"a").unwrap(), recovered);
    assert_eq!(
        fs::read(stage.join("0")).unwrap(),
        b"before a editor added bytes"
    );
}
