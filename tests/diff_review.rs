#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{
    Id, Object,
    repository::{CaptureScope, Repository},
};
use rusqlite::Connection;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn diff(project: &Path, before: Id, after: Id, options: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_avc"))
        .arg("--repository")
        .arg(project)
        .arg("diff")
        .args([before.to_string(), after.to_string()])
        .args(options)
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

#[test]
fn reviews_exact_captured_lines_without_reading_later_edits_or_rendering_terminal_controls() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let mut repo = Repository::init(project).unwrap();
    let scope = CaptureScope::recursive(project, vec![vec![]]).unwrap();
    fs::write(project.join("text"), b"prefix\nold\nlast\n").unwrap();
    fs::write(project.join("binary"), b"private\0bytes").unwrap();
    let before = repo.capture(&scope, 0, "base").unwrap().after.root;
    fs::write(
        project.join("text"),
        b"prefix\ncaptured\t\x1b[31m\r\nlast\n",
    )
    .unwrap();
    fs::write(project.join("binary"), b"changed\0bytes").unwrap();
    fs::create_dir(project.join("sub")).unwrap();
    fs::write(project.join("sub/added"), b"no ending").unwrap();
    let after = repo.capture(&scope, 1, "captured").unwrap().after;
    fs::write(project.join("text"), b"later live edit\n").unwrap();

    let typed = ok(diff(project, before, after.root, &[]));
    assert!(!typed.contains("@@"));
    let review = ok(diff(project, before, after.root, &["--text"]));
    assert!(review.contains("binary\tfile "));
    assert!(review.contains("Text review omitted: binary or non-UTF-8 content"));
    assert!(review.contains("sub\tabsent -> directory "));
    assert!(
        review.contains("@@ -2,1 +2,1 @@\n-old\n+captured\\t\\u{1b}[31m\\r\\n\n"),
        "{review}"
    );
    assert!(!review.contains('\x1b'));
    assert!(!review.contains("later live edit") && !review.contains("private"));

    let leaf = ok(diff(
        project,
        before,
        after.root,
        &["--text", "--path", "sub/added"],
    ));
    assert!(leaf.starts_with("sub/added\tabsent -> file "));
    assert!(leaf.contains("@@ -0,0 +1,1 @@\n+no ending\n\\ No line ending\n"));
    assert!(!leaf.contains("binary"));
    assert_eq!(repo.status().unwrap(), after);
    assert_eq!(
        fs::read(project.join("text")).unwrap(),
        b"later live edit\n"
    );

    let db = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let damaged = Object::Blob(b"private\0bytes".to_vec())
        .id()
        .unwrap()
        .to_bytes()
        .unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload=zeroblob(length) WHERE id=?1",
            [damaged.as_slice()]
        )
        .unwrap(),
        1
    );
    let status = diff(project, before, after.root, &["--text", "--path", "text"]);
    assert!(!status.status.success());
    assert!(status.stdout.is_empty());
    assert!(String::from_utf8_lossy(&status.stderr).contains("object hash mismatch"));
}
