#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::repository::{Operation, Receipt, Repository, ShelfState};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Output},
};

const SAVE: &str = "local-00000000000000000000000000003001";
const APPLY: &str = "local-00000000000000000000000000003002";

fn avc(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_avc"))
        .current_dir(cwd)
        .env("PATH", "")
        .args(args)
        .output()
        .unwrap()
}

fn ok(cwd: &Path, args: &[&str]) -> String {
    let output = avc(cwd, args);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        output.stderr.escape_ascii()
    );
    String::from_utf8(output.stdout).unwrap()
}

fn refused(cwd: &Path, args: &[&str], reason: &str) {
    let output = avc(cwd, args);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains(reason),
        "{args:?}: {error}"
    );
}

#[test]
fn put_tracked_work_aside_switch_and_reapply_in_one_editor_without_git() {
    let project = tempfile::tempdir().unwrap();
    let project = project.path();
    let inner = project.join("src");
    fs::create_dir(&inner).unwrap();
    let dir = fs::metadata(&inner).unwrap().ino();
    let a = inner.join("a");
    let b = inner.join("b");
    let untracked = inner.join("note");
    fs::write(&a, b"authored a").unwrap();
    fs::write(&b, b"authored b").unwrap();
    ok(project, &["--experimental", "init"]);
    ok(
        &inner,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "base",
            "a",
            "b",
        ],
    );
    ok(&inner, &["--experimental", "branch", "new", "main"]);
    let repo = Repository::open(project).unwrap();
    let (before, branch) = repo.branch_context().unwrap();
    let base = before.revision.unwrap();
    let other = tempfile::tempdir().unwrap();
    let other = other.path().join("linked");
    Repository::add_worktree(project, Some(base), &other).unwrap();
    ok(&other, &["--experimental", "branch", "new", "other"]);
    fs::write(other.join("src/a"), b"other branch a").unwrap();
    ok(
        &other,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "other",
            "src/a",
        ],
    );
    ok(&other, &["--experimental", "branch", "detach"]);

    let save = ["--experimental", "shelf", "save", "--request-key", SAVE];
    let apply = [
        "--experimental",
        "shelf",
        "apply",
        SAVE,
        "--request-key",
        APPLY,
    ];
    refused(&inner, &save, "no modified tracked paths");
    assert!(Repository::list_shelves(project).unwrap().is_empty());
    fs::write(&a, b"unfinished\0\r\n").unwrap();
    fs::remove_file(&b).unwrap();
    fs::write(&untracked, b"private editor note").unwrap();
    refused(&inner, &["shelf", "save"], "writes require --experimental");
    // A failed lease transaction must not admit the snapshot or clear a file.
    let db = rusqlite::Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let object_count = || {
        db.query_row("SELECT count(*) FROM objects", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let previous_count = object_count();
    db.execute_batch("CREATE TRIGGER test_deny_shelf BEFORE INSERT ON branch_switches BEGIN SELECT RAISE(ABORT, 'deny shelf'); END").unwrap();
    refused(
        &inner,
        &[
            "--experimental",
            "shelf",
            "save",
            "--request-key",
            "local-00000000000000000000000000003003",
        ],
        "deny shelf",
    );
    assert_eq!(object_count(), previous_count);
    assert!(Repository::list_shelves(project).unwrap().is_empty());
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(fs::read(&a).unwrap(), b"unfinished\0\r\n");
    assert!(!b.exists());
    db.execute_batch("DROP TRIGGER test_deny_shelf").unwrap();
    drop(db);
    let first = ok(&inner, &save);
    assert!(first.contains("operation=shelf-save"));
    let [saved] = Repository::list_shelves(project)
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(saved.key, SAVE);
    assert_eq!(saved.state, ShelfState::Saved);
    assert_eq!(saved.base, base);
    let Some(Receipt::Selection(receipt)) = repo.receipt(SAVE).unwrap() else {
        panic!("no shelf receipt")
    };
    assert!(matches!(receipt.operation, Operation::ShelfSave { root, .. } if root == saved.root));
    assert_eq!(receipt.before, before);
    assert_eq!(receipt.after.generation, before.generation + 1);
    assert_eq!(receipt.before.root, receipt.after.root);
    assert_eq!(receipt.before.revision, receipt.after.revision);
    assert_eq!(repo.branch_context().unwrap(), (receipt.after, branch));
    assert_eq!(fs::read(&a).unwrap(), b"authored a");
    assert_eq!(fs::read(&b).unwrap(), b"authored b");
    let list = ok(&inner, &["shelf", "list"]);
    assert!(list.contains(&format!(
        "shelf={SAVE} state=saved base={base} root={}",
        saved.root
    )));

    ok(&inner, &["--experimental", "branch", "switch", "other"]);
    refused(&inner, &apply, "requires its exact authored base");
    assert_eq!(fs::read(&a).unwrap(), b"other branch a");
    assert_eq!(ok(&inner, &save), first);
    assert_eq!(fs::read(&a).unwrap(), b"other branch a");
    ok(&inner, &["--experimental", "branch", "switch", "main"]);
    fs::write(&a, b"new obstructing edit").unwrap();
    let before_apply = repo.status().unwrap();
    refused(&inner, &apply, "local edits");
    assert_eq!(repo.status().unwrap(), before_apply);
    assert_eq!(fs::read(&a).unwrap(), b"new obstructing edit");
    assert_eq!(fs::read(&b).unwrap(), b"authored b");
    assert!(Repository::pending_switch(project).unwrap().is_none());
    fs::write(&a, b"authored a").unwrap();
    let applied = ok(&inner, &apply);
    assert!(applied.contains("operation=shelf-apply"));
    assert_eq!(fs::read(&a).unwrap(), b"unfinished\0\r\n");
    assert!(!b.exists());
    assert_eq!(fs::read(&untracked).unwrap(), b"private editor note");
    assert_eq!(fs::metadata(&inner).unwrap().ino(), dir);
    assert_eq!(repo.status().unwrap().root, before.root);
    assert_eq!(repo.status().unwrap().revision, Some(base));
    assert_eq!(ok(&inner, &["shelf", "list"]), list);
    refused(
        &inner,
        &["--experimental", "history", "undo"],
        "undo does not change shelved files",
    );
    fs::write(&a, b"later saved buffer").unwrap();
    assert_eq!(ok(&inner, &apply), applied);
    assert_eq!(fs::read(&a).unwrap(), b"later saved buffer");

    let backup = tempfile::tempdir().unwrap();
    let image = backup.path().join("backup.sqlite");
    let recovered = backup.path().join("recovered");
    Repository::backup_to(project, &image).unwrap();
    Repository::restore_backup(&image, &recovered).unwrap();
    assert_eq!(
        Repository::list_shelves(&recovered).unwrap(),
        std::slice::from_ref(&saved)
    );
    let bytes = backup.path().canonicalize().unwrap().join("shelf-source");
    ok(
        &recovered,
        &[
            "--experimental",
            "restore",
            "--root",
            &saved.root.to_string(),
            "--to",
            bytes.to_str().unwrap(),
        ],
    );
    assert_eq!(fs::read(bytes.join("src/a")).unwrap(), b"unfinished\0\r\n");
    assert!(!bytes.join("src/b").exists());
    assert!(!bytes.join("src/note").exists());
}
