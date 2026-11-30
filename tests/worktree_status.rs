#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{
    Object,
    repository::{CaptureScope, Repository},
};
use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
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

fn refused(output: Output, reason: &str) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "{:?}", output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(reason), "{stderr}");
}

fn counts(db: &Connection) -> (i64, i64) {
    db.query_row(
        "SELECT (SELECT count(*) FROM objects), (SELECT count(*) FROM operations)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

#[test]
fn worktree_status_reads_new_wal_selection_and_reports_only_requested_changes() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("repository");
    fs::create_dir(&project).unwrap();
    let live = temp.path().join("live");
    fs::create_dir_all(live.join("src/.git")).unwrap();
    for name in ["src/kept", "src/removed", "src/exe", "outside"] {
        fs::write(live.join(name), name).unwrap();
    }
    let mut repo = Repository::init(&project).unwrap();
    repo.capture(
        &CaptureScope::recursive(&live, vec![vec![]]).unwrap(),
        0,
        "first",
    )
    .unwrap();
    let authored = repo.commit("Example", "Base", 1, "commit").unwrap().after;
    assert!(ok(cli(&project, &["status"])).contains("Filesystem: not scanned"));
    refused(cli(&project, &["status", "src"]), "--worktree");

    let db = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let reader = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let generation = || {
        reader
            .query_row("SELECT generation FROM selection", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(generation(), 2);
    fs::write(live.join("src/kept"), "selected but uncommitted").unwrap();
    let leaf = CaptureScope::new(&live, vec![vec![b"src".to_vec(), b"kept".to_vec()]]).unwrap();
    let dirty = repo.capture(&leaf, 2, "dirty").unwrap().after;
    assert_ne!(dirty.root, authored.root);
    let before = counts(&db);

    fs::set_permissions(live.join("src/exe"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(live.join("src/removed")).unwrap();
    fs::write(live.join("src/new\t\x1b"), b"new bytes").unwrap();
    symlink("/not-followed", live.join("src/link")).unwrap();
    fs::write(live.join("outside"), "modified outside selected scope").unwrap();
    let from = live.to_str().unwrap();
    let preview = ok(cli(
        &project,
        &["status", "--worktree", "--from", from, "src"],
    ));
    assert!(
        preview.contains(&format!("Root: {}", dirty.root)),
        "{preview}"
    );
    assert!(preview.contains(&format!("Revision: {}", authored.revision.unwrap())));
    assert!(preview.contains("Generation: 3"));
    assert!(preview.contains("Scope: src\n"));
    assert!(preview.contains("Unobserved: src/.git"));
    assert!(preview.contains("Removed: src/removed\tfile ") && preview.contains(" -> absent"));
    assert!(preview.contains("Modified: src/exe\tfile ") && preview.contains(" -> file+x "));
    assert!(preview.contains("Added: src/link\tabsent -> symlink "));
    assert!(preview.contains("Added: src/new\\t\\x1b\tabsent -> file "));
    assert!(!preview.contains('\x1b'));
    assert!(!preview.contains("outside"));
    assert!(!preview.contains("src/kept"));
    assert_eq!(generation(), 2);
    assert_eq!(repo.status().unwrap(), dirty);
    assert_eq!(counts(&db), before);
    assert_eq!(fs::read(live.join("src/new\t\x1b")).unwrap(), b"new bytes");
    assert!(!live.join("src/removed").exists());

    let leaf = ok(cli(
        &project,
        &["status", "--worktree", "--from", from, "src/kept"],
    ));
    assert!(leaf.contains("No differences in observed scopes."));
    assert!(!leaf.contains("Removed:"));
    let deletion = ok(cli(
        &project,
        &["status", "--worktree", "--from", from, "src/removed"],
    ));
    assert!(deletion.contains("Removed: src/removed"));
    assert!(!deletion.contains("Added:"));
}

#[test]
fn worktree_status_refuses_partial_or_corrupt_observation_instead_of_reporting_clean() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let mut repo = Repository::init(project).unwrap();
    for name in ["chosen", "off-path"] {
        fs::write(project.join(name), name).unwrap();
    }
    let scope = CaptureScope::recursive(project, vec![vec![]]).unwrap();
    let saved = repo.capture(&scope, 0, "base").unwrap().after;
    let whole = ok(cli(project, &["status", "--worktree"]));
    assert!(whole.contains("Scope: .\n"));
    assert!(whole.contains("Unobserved: .avc"));
    assert!(whole.contains("No differences in observed scopes."));
    refused(cli(project, &["status", "--worktree", "typo"]), "untracked");
    refused(
        cli(project, &["status", "--worktree", ".avc"]),
        "administrative basename",
    );
    fs::hard_link(project.join("chosen"), project.join("alias")).unwrap();
    refused(
        cli(project, &["status", "--worktree", "chosen"]),
        "hardlink",
    );
    fs::remove_file(project.join("alias")).unwrap();
    assert_eq!(saved, repo.status().unwrap());

    let db = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let before = counts(&db);
    let id = Object::Blob(b"off-path".to_vec())
        .id()
        .unwrap()
        .to_bytes()
        .unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload=zeroblob(length) WHERE id=?1",
            [id.as_slice()]
        )
        .unwrap(),
        1
    );
    refused(
        cli(project, &["status", "--worktree", "chosen"]),
        "object hash mismatch",
    );
    assert_eq!(counts(&db), before);
    assert_eq!(saved, repo.status().unwrap());
    assert_eq!(fs::read(project.join("chosen")).unwrap(), b"chosen");
}
