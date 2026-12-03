#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::repository::{BranchAction, BranchLocation, CaptureScope, Error, Repository};
use std::{fs, path::Path, process::Command};

fn cli(directory: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_avc"))
        .current_dir(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn refuse(directory: &Path, args: &[&str], explanation: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_avc"))
        .current_dir(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(!output.status.success(), "{args:?}: {output:?}");
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains(explanation), "{args:?}: {error}");
}

fn seed(primary: &Path) -> Repository {
    fs::create_dir(primary).unwrap();
    cli(primary, &["--experimental", "init"]);
    fs::write(primary.join("note"), b"authored\n").unwrap();
    cli(
        primary,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "first",
            "note",
        ],
    );
    Repository::open(primary).unwrap()
}

#[test]
fn worktree_add_authenticates_retained_blobs_before_registration() {
    let temp = tempfile::tempdir().unwrap();
    let primary = temp.path().join("main");
    let destination = temp.path().join("task");
    let repo = seed(&primary);
    fs::write(primary.join("unselected"), b"only in the editor").unwrap();
    let before = repo.status().unwrap();
    let db = rusqlite::Connection::open(primary.join(".avc/store.sqlite")).unwrap();
    let rows = || {
        ["worktrees", "selection", "operations"].map(|table| {
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        })
    };
    let authored = b"authored\n";
    let blob = avc::Id::hash(avc::BLOB_KIND, authored)
        .unwrap()
        .to_bytes()
        .unwrap();
    let counts = rows();
    let path = destination.to_str().unwrap();
    let add = ["--experimental", "worktree", "add", path];
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload=zeroblob(length) WHERE id=?1",
            [blob.as_slice()]
        )
        .unwrap(),
        1
    );
    refuse(&primary, &add, "object hash mismatch");
    assert_eq!(rows(), counts);
    assert_eq!(repo.status().unwrap(), before);
    assert!(!destination.exists());
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    assert_eq!(
        fs::read(primary.join("unselected")).unwrap(),
        b"only in the editor"
    );

    assert_eq!(
        db.execute(
            "UPDATE objects SET payload=?2 WHERE id=?1",
            rusqlite::params![blob.as_slice(), authored.as_slice()]
        )
        .unwrap(),
        1
    );
    cli(&primary, &add);
    assert_eq!(fs::read(destination.join("note")).unwrap(), authored);
    assert!(!destination.join("unselected").exists());
    let initial = Repository::open(&destination).unwrap().status().unwrap();
    assert_eq!(initial.root, before.root);
    assert_eq!(initial.revision, before.revision);
}

#[test]
fn linked_directories_share_history_without_sharing_selection_or_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let primary = base.join("main");
    let task = base.join("task");
    let other = base.join("other");
    let mut repo = seed(&primary);
    let authored = repo.status().unwrap();
    fs::write(primary.join("note"), b"primary draft\n").unwrap();
    let saved = repo
        .capture(
            &CaptureScope::tracked(&primary).unwrap(),
            1,
            "primary draft",
        )
        .unwrap();
    cli(&primary, &["--experimental", "worktree", "add", "../task"]);
    let initial = Repository::open(&task).unwrap().status().unwrap();
    assert_eq!(initial.root, authored.root);
    assert_eq!(initial.revision, authored.revision);
    assert_eq!(initial.generation, 0);
    assert_eq!(cli(&task, &["show", "note"]), "authored\n");
    assert_eq!(fs::read(task.join("note")).unwrap(), b"authored\n");
    assert!(!task.join(".avc/store.sqlite").exists());

    // Adding from a link creates a sibling pointing to the same primary, not
    // a chain. Both worktrees can independently reach the exact same selection.
    let mut task_repo = Repository::open(&task).unwrap();
    let mut other_repo = {
        Repository::add_worktree(&task, authored.revision, &other).unwrap();
        Repository::open(&other).unwrap()
    };
    for path in [&task, &other] {
        fs::write(path.join("note"), b"parallel draft\n").unwrap();
    }
    let task_scope = CaptureScope::tracked(&task).unwrap();
    let other_scope = CaptureScope::tracked(&other).unwrap();
    let one = task_repo.capture(&task_scope, 0, "task draft").unwrap();
    let two = other_repo.capture(&other_scope, 0, "other draft").unwrap();
    assert_eq!(one.after, two.after);
    assert!(matches!(
        other_repo.undo("task draft", 1, "wrong undo"),
        Err(Error::RequestKeyReuse(_))
    ));
    assert!(matches!(
        other_repo.capture(&other_scope, 0, "task draft"),
        Err(Error::RequestKeyReuse(_))
    ));
    assert!(other_repo.captured_source("task draft").is_err());
    assert!(other_repo.capture_observation("task draft").is_err());
    assert_eq!(
        other_repo.captured_sources(None, 10).unwrap()[0].request_key,
        "other draft"
    );
    assert_eq!(
        Repository::selection_operations(&other, 10).unwrap()[0].request_key,
        "other draft"
    );
    let task_operations = cli(&task, &["history", "operations", "--before", "2"]);
    assert!(task_operations.contains("task draft"));
    assert!(!task_operations.contains("primary draft"));
    assert!(!task_operations.contains("other draft"));
    assert_eq!(
        task_repo.capture(&task_scope, 0, "task draft").unwrap(),
        one
    );

    cli(
        &task,
        &[
            "--experimental",
            "commit",
            "--saved",
            "--author",
            "Ada",
            "-m",
            "parallel",
        ],
    );
    let task_head = task_repo.status().unwrap().revision.unwrap();
    assert_eq!(
        repo.revision(task_head).unwrap().parents,
        vec![authored.revision.unwrap()]
    );
    assert_eq!(repo.status().unwrap(), saved.after);
    assert_eq!(other_repo.status().unwrap(), two.after);
    let name = "review/task".parse().unwrap();
    let pinned = task_repo
        .set_reference(&name, task_head, 0, "pin task")
        .unwrap();
    assert_eq!(repo.reference(&name).unwrap(), Some(pinned.after));
    assert_eq!(other_repo.reference(&name).unwrap(), Some(pinned.after));
    assert_eq!(fs::read(primary.join("note")).unwrap(), b"primary draft\n");
    cli(&other, &["--experimental", "history", "undo"]);
    assert_eq!(other_repo.status().unwrap().root, initial.root);
    assert_eq!(fs::read(other.join("note")).unwrap(), b"parallel draft\n");
    assert_eq!(task_repo.status().unwrap().revision, Some(task_head));

    // A second add never overwrites an existing workspace or newer live bytes.
    assert!(Repository::add_worktree(&primary, None, &task).is_err());
    assert!(Repository::add_worktree(&primary, None, &primary.join("nested")).is_err());
    assert_eq!(fs::read(task.join("note")).unwrap(), b"parallel draft\n");
}

#[test]
fn a_link_cannot_be_copied_or_redirected_to_a_restored_store() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let primary = root.join("main");
    let task = root.join("task");
    let repo = seed(&primary);
    let expected = repo.status().unwrap();
    drop(repo);
    Repository::add_worktree(&primary, None, &task).unwrap();
    cli(&task, &["--experimental", "branch", "new", "topic"]);
    refuse(
        &task,
        &["--experimental", "branch", "release", "topic"],
        "from the primary project",
    );
    refuse(
        &primary,
        &["--experimental", "branch", "release", "topic"],
        "directory is still present",
    );
    fs::write(task.join("note"), b"stored task edit\n").unwrap();
    cli(
        &task,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "authored task",
        ],
    );
    let authored = Repository::open(&task).unwrap().status().unwrap().revision;
    fs::write(task.join("note"), b"later uncommitted bytes\n").unwrap();
    let backup = root.join("backup.avc");
    assert_eq!(Repository::backup_to(&task, &backup).unwrap(), expected);

    let moved = root.join("moved");
    fs::rename(&task, &moved).unwrap();
    assert!(Repository::open(&moved).is_err());
    cli(&primary, &["--experimental", "branch", "release", "topic"]);
    assert_eq!(
        Repository::branches(&primary, None, 5).unwrap()[0].location,
        BranchLocation::Detached
    );
    fs::create_dir_all(task.join(".avc")).unwrap();
    fs::copy(moved.join(".avc/link"), task.join(".avc/link")).unwrap();
    assert!(
        Repository::open(&task).is_err(),
        "same name is not the same directory"
    );
    fs::remove_dir_all(&task).unwrap();
    fs::rename(&moved, &task).unwrap();
    assert!(Repository::open(&task).is_ok());
    assert!(cli(&task, &["history", "operations"]).contains("operation=branch-detach"));

    let displaced_store = root.join("original-store");
    fs::rename(&primary, &displaced_store).unwrap();
    Repository::restore_backup(&backup, &primary).unwrap();
    assert_eq!(
        Repository::open(&primary).unwrap().status().unwrap(),
        expected
    );
    assert!(Repository::open(&task).is_err());
    assert!(Repository::inspect_status(&task, None).is_err());
    cli(&primary, &["--experimental", "branch", "release", "topic"]);
    let released = &Repository::branches(&primary, None, 5).unwrap()[0];
    assert_eq!(released.location, BranchLocation::Detached);
    assert_eq!(Some(released.revision), authored);
    assert_eq!(
        Repository::open(&primary).unwrap().status().unwrap(),
        expected
    );
    let resumed = root.join("resumed");
    cli(
        &primary,
        &[
            "--experimental",
            "worktree",
            "add",
            "../resumed",
            "--branch",
            "topic",
        ],
    );
    assert!(cli(&resumed, &["status"]).contains("Branch: topic"));
    refuse(
        &primary,
        &[
            "--experimental",
            "worktree",
            "add",
            "../held",
            "--branch",
            "topic",
        ],
        "already attached",
    );
    assert!(!root.join("held").exists());
    assert_eq!(
        fs::read(resumed.join("note")).unwrap(),
        b"stored task edit\n"
    );
    assert_eq!(
        fs::read(task.join("note")).unwrap(),
        b"later uncommitted bytes\n"
    );
    assert!(Repository::open(&task).is_err());
}

#[test]
fn a_branch_tracks_authoring_and_undo_without_touching_other_worktrees() {
    let temp = tempfile::tempdir().unwrap();
    let primary = temp.path().join("main");
    let task = temp.path().join("task");
    let base = seed(&primary).status().unwrap();
    Repository::add_worktree(&primary, None, &task).unwrap();
    let mut repo = Repository::open(&task).unwrap();
    let name = "topic/edit".parse().unwrap();
    fs::write(task.join("note"), b"editing here\n").unwrap();
    cli(&task, &["--experimental", "branch", "new", "topic/edit"]);
    assert!(cli(&task, &["status"]).contains("Branch: topic/edit"));
    let list = cli(&primary, &["branch", "list"]);
    assert!(list.contains(&format!(
        "topic/edit {} (another worktree)",
        base.revision.unwrap()
    )));
    assert!(cli(&task, &["history", "operations"]).contains("operation=branch-new"));
    refuse(
        &task,
        &["--experimental", "history", "undo"],
        "undo does not change branch attachment",
    );
    refuse(
        &primary,
        &["--experimental", "branch", "attach", "topic/edit"],
        "already attached to another worktree",
    );
    assert!(matches!(
        repo.commit_worktree(
            &CaptureScope::tracked(&task).unwrap(),
            "Ada",
            "prepared before attachment",
            0,
            "stale branch write"
        ),
        Err(Error::Stale {
            expected: 0,
            actual: 1
        })
    ));
    assert!(repo.receipt("stale branch write").unwrap().is_none());
    assert!(
        repo.select_revision(base.revision.unwrap(), 1, "wrong select")
            .unwrap_err()
            .to_string()
            .contains("requires a detached worktree")
    );
    cli(
        &task,
        &["--experimental", "commit", "--author", "Ada", "-m", "edit"],
    );
    let edited = repo.status().unwrap().revision.unwrap();
    let branch = &Repository::branches(&task, None, 3).unwrap()[0];
    assert_eq!(branch.revision, edited);
    assert_eq!(branch.location, BranchLocation::Here);
    cli(&task, &["--experimental", "history", "undo"]);
    assert_eq!(
        Repository::branches(&task, None, 3).unwrap()[0].revision,
        base.revision.unwrap()
    );
    // Undo did not rewrite files. Commit the live edit again and freeze the tip.
    cli(
        &task,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "final edit",
        ],
    );
    let terminal = repo.status().unwrap().revision.unwrap();
    cli(&task, &["--experimental", "branch", "detach"]);
    assert_eq!(repo.branch_context().unwrap().1, None);
    let branch = &Repository::branches(&primary, None, 3).unwrap()[0];
    assert_eq!(branch.revision, terminal);
    assert_eq!(branch.location, BranchLocation::Detached);
    refuse(
        &primary,
        &["--experimental", "branch", "attach", "topic/edit"],
        "branch tip differs",
    );
    assert!(
        Repository::branches(&primary, Some(&name), 3)
            .unwrap()
            .is_empty()
    );
    cli(&task, &["--experimental", "branch", "attach", "topic/edit"]);
    assert_eq!(repo.branch_context().unwrap().1, Some(name));
    assert_eq!(Repository::open(&primary).unwrap().status().unwrap(), base);
    assert_eq!(fs::read(primary.join("note")).unwrap(), b"authored\n");
    assert_eq!(fs::read(task.join("note")).unwrap(), b"editing here\n");
}

#[test]
fn branch_path_finds_the_live_owner_not_a_copied_or_restored_registration() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let primary = root.join("main");
    let linked = root.join("feature branch\nnext line");
    let later = root.join("moved");
    let repo = seed(&primary);
    cli(&primary, &["--experimental", "branch", "new", "main"]);
    Repository::add_worktree(&primary, None, &linked).unwrap();
    cli(&linked, &["--experimental", "branch", "new", "feature"]);
    let before = repo.status().unwrap();
    assert_eq!(
        cli(&linked, &["branch", "path", "main"]),
        format!("{}\n", primary.display())
    );
    refuse(&primary, &["branch", "path", "missing"], "unknown branch");
    refuse(&primary, &["branch", "path", "feature"], "use --print0");
    let exact = cli(&primary, &["branch", "path", "feature", "--print0"]);
    assert_eq!(exact, format!("{}\0", linked.display()));

    let backup = root.join("backup.sqlite");
    let restored = root.join("restored");
    Repository::backup_to(&primary, &backup).unwrap();
    Repository::restore_backup(&backup, &restored).unwrap();
    refuse(
        &restored,
        &["branch", "path", "feature", "--print0"],
        "no longer names its registered worktree and store",
    );
    assert_eq!(
        cli(&restored, &["branch", "path", "main"]),
        format!("{}\n", restored.display())
    );
    fs::rename(&linked, &later).unwrap();
    refuse(
        &primary,
        &["branch", "path", "feature"],
        "registered directory is missing or moved",
    );
    fs::create_dir_all(linked.join(".avc")).unwrap();
    fs::copy(later.join(".avc/link"), linked.join(".avc/link")).unwrap();
    refuse(
        &primary,
        &["branch", "path", "feature"],
        "worktree link is not registered",
    );
    cli(
        &primary,
        &["--experimental", "branch", "release", "feature"],
    );
    refuse(
        &primary,
        &["branch", "path", "feature"],
        "branch is not attached",
    );
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(fs::read(later.join("note")).unwrap(), b"authored\n");
}

#[test]
fn two_worktrees_cannot_both_attach_the_same_frozen_branch() {
    let temp = tempfile::tempdir().unwrap();
    let primary = temp.path().join("main");
    let task = temp.path().join("task");
    let mut repo = seed(&primary);
    let name = "topic".parse().unwrap();
    let created = repo
        .change_branch(BranchAction::New, &name, 1, "create topic")
        .unwrap();
    repo.change_branch(BranchAction::Detach, &name, 2, "release topic")
        .unwrap();
    assert_eq!(
        repo.change_branch(BranchAction::New, &name, 1, "create topic")
            .unwrap(),
        created
    );
    assert!(matches!(
        repo.change_branch(BranchAction::Attach, &name, 1, "create topic"),
        Err(Error::RequestKeyReuse(_))
    ));
    Repository::add_worktree(&primary, None, &task).unwrap();
    let mut other = Repository::open(&task).unwrap();
    let gate = std::sync::Barrier::new(2);
    let (left, right) = std::thread::scope(|scope| {
        let competitor = scope.spawn(|| {
            gate.wait();
            other.change_branch(BranchAction::Attach, &name, 0, "attach task")
        });
        gate.wait();
        let own = repo.change_branch(BranchAction::Attach, &name, 3, "attach primary");
        (own, competitor.join().unwrap())
    });
    assert_ne!(left.is_ok(), right.is_ok());
    let (loser, generation, rejected, error) = match (left, right) {
        (Ok(_), Err(error)) => (&other, 0, "attach task", error),
        (Err(error), Ok(_)) => (&repo, 3, "attach primary", error),
        _ => unreachable!(),
    };
    assert!(
        error
            .to_string()
            .contains("already attached to another worktree")
    );
    assert_eq!(loser.branch_context().unwrap().1, None);
    assert_eq!(loser.status().unwrap().generation, generation);
    assert!(loser.receipt(rejected).unwrap().is_none());
}
