#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{
    Object,
    repository::{CaptureScope, Operation, Receipt, Repository},
};
use rusqlite::Connection;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn cli(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_avc"))
        .arg("--repository")
        .arg(project)
        .args(args)
        .output()
        .unwrap()
}
fn ok(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
fn refuses(output: Output, expected: &str) {
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(expected), "{stderr}");
}

#[test]
fn authors_only_reviewed_numbered_hunks_from_an_exact_capture() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let file = project.join("draft");
    let sibling = project.join("other");
    let author = "Ada <ada@example.test>";
    let mut repo = Repository::init(project).unwrap();
    let scope = CaptureScope::recursive(project, vec![vec![]]).unwrap();
    fs::write(&file, b"keep\r\nalpha\r\nanchor\nold\rstop").unwrap();
    fs::write(&sibling, b"old sibling\n").unwrap();
    repo.capture(&scope, 0, "before").unwrap();
    let base = repo.commit(author, "Base", 1, "base").unwrap().after;
    fs::write(&file, b"keep\r\nchanged\nanchor\nstop\n").unwrap();
    fs::write(&sibling, b"unselected sibling\n").unwrap();
    let captured = repo
        .capture(&scope, base.generation, "proposal")
        .unwrap()
        .after;
    fs::write(&file, b"later unsaved edit\n").unwrap();
    fs::write(&sibling, b"later sibling edit\n").unwrap();
    let diff = ok(cli(
        project,
        &[
            "diff",
            "--hunks",
            "--capture",
            "proposal",
            "--path",
            "draft",
        ],
    ));
    assert!(
        diff.contains("Hunk 1:\n@@ -2,1 +2,1 @@\n-alpha\\r\\n\n+changed\n"),
        "{diff}"
    );
    assert!(diff.contains("Hunk 2:\n@@ -4,2 +4,1 @@"), "{diff}");
    assert!(!diff.contains("sibling") && !diff.contains("unsaved"));
    let commit = |number, key| {
        cli(
            project,
            &[
                "--experimental",
                "commit",
                "--capture",
                "proposal",
                "--hunk",
                number,
                "--author",
                author,
                "-m",
                "Only first hunk",
                "--request-key",
                key,
                "draft",
            ],
        )
    };
    refuses(commit("3", "out-of-range"), "no such hunk");
    refuses(commit("0", "zero"), "distinct positive hunk numbers");
    let db = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_hunk_receipt BEFORE INSERT ON operations
        WHEN NEW.kind = 'commit-hunks' BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
    )
    .unwrap();
    let object_count = || {
        db.query_row("SELECT count(*) FROM objects", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let objects = object_count();
    refuses(commit("1", "picked"), "injected receipt failure");
    assert_eq!(repo.status().unwrap(), captured);
    assert_eq!(object_count(), objects);
    assert!(repo.receipt("picked").unwrap().is_none());
    assert_eq!(
        db.query_row("SELECT count(*) FROM hunk_commits", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER reject_hunk_receipt")
        .unwrap();
    let output = ok(commit("1", "picked"));
    let after = repo.status().unwrap();
    assert_eq!(after.generation, captured.generation + 1);
    let revision = repo.revision(after.revision.unwrap()).unwrap();
    assert_eq!(revision.parents, [base.revision.unwrap()]);
    assert_eq!(revision.root, after.root);
    assert_eq!(
        ok(cli(project, &["show", "draft"])),
        "keep\r\nchanged\nanchor\nold\rstop"
    );
    assert_eq!(ok(cli(project, &["show", "other"])), "old sibling\n");
    assert_eq!(fs::read(&file).unwrap(), b"later unsaved edit\n");
    assert_eq!(fs::read(&sibling).unwrap(), b"later sibling edit\n");
    let Some(Receipt::Selection(receipt)) = repo.receipt("picked").unwrap() else {
        panic!("missing hunk commit receipt")
    };
    assert_eq!(receipt.before, captured);
    let Operation::CommitHunks { scope } = receipt.operation else {
        panic!("wrong receipt kind")
    };
    assert_eq!(scope.capture(), "proposal");
    assert_eq!(scope.path(), &[b"draft".to_vec()]);
    assert_eq!(scope.numbers(), &[1]);
    assert_eq!(repo.captured_source("proposal").unwrap(), captured);
    refuses(commit("2", "stale"), "stale selection");
    refuses(commit("2", "picked"), "request key reused");
    fs::remove_file(&file).unwrap();
    assert_eq!(ok(commit("1", "picked")), output);
    ok(cli(project, &["--experimental", "history", "undo"]));
    assert_eq!(ok(commit("1", "picked")), output);
    let undone = repo.status().unwrap();
    assert_eq!(
        (undone.root, undone.revision),
        (captured.root, captured.revision)
    );
    assert!(!file.exists());
}

#[test]
fn hunk_commands_refuse_unreviewable_files_and_off_path_damage() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let mut repo = Repository::init(project).unwrap();
    for path in ["text", "script", "binary", "other"] {
        fs::write(project.join(path), b"original\n").unwrap();
    }
    let scope = CaptureScope::recursive(project, vec![vec![]]).unwrap();
    repo.capture(&scope, 0, "initial").unwrap();
    repo.commit("Ada", "Base", 1, "base").unwrap();
    fs::write(project.join("text"), b"changed\n").unwrap();
    fs::write(project.join("script"), b"new script contents\n").unwrap();
    fs::set_permissions(project.join("script"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(project.join("binary"), b"\0changed").unwrap();
    fs::write(project.join("new"), b"new file\n").unwrap();
    fs::write(project.join("other"), b"captured sibling\n").unwrap();
    let captured = repo.capture(&scope, 2, "proposal").unwrap().after;
    let review = |path| {
        cli(
            project,
            &["diff", "--hunks", "--capture", "proposal", "--path", path],
        )
    };
    let commit = |path| {
        cli(
            project,
            &[
                "--experimental",
                "commit",
                "--capture",
                "proposal",
                "--hunk",
                "1",
                "--author",
                "Ada",
                "-m",
                "Pick",
                "--request-key",
                "pick",
                path,
            ],
        )
    };
    for (path, reason) in [
        ("script", "executable-bit"),
        ("binary", "binary or non-UTF-8"),
        ("new", "existing regular file"),
    ] {
        refuses(review(path), reason);
        refuses(commit(path), reason);
    }
    let db = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let id = Object::Blob(b"captured sibling\n".to_vec())
        .id()
        .unwrap()
        .to_bytes()
        .unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
            [id.as_slice()]
        )
        .unwrap(),
        1
    );
    refuses(review("text"), "object hash mismatch");
    refuses(commit("text"), "object hash mismatch");
    assert_eq!(repo.status().unwrap(), captured);
    assert!(repo.receipt("pick").unwrap().is_none());
}
