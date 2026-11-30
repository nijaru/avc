#![cfg(unix)]

use avc::{Object, repository::Repository};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Command, Output},
};

fn cli(repo: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_avc"))
        .arg("--repository")
        .arg(repo)
        .args(args)
        .output()
        .unwrap()
}

fn success(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn refused(out: Output, diagnostic: &str) {
    assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(diagnostic),
        "{out:?}"
    );
}

#[test]
fn discover_then_recover_old_captured_work_without_touching_current_source_or_files() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let repo = root.join("repo");
    let workspace = root.join("workspace");
    fs::create_dir(&repo).unwrap();
    fs::create_dir_all(workspace.join("content/empty")).unwrap();
    fs::write(workspace.join("sibling"), b"retained sibling\r\n").unwrap();
    let run = |args: &[&str]| success(cli(&repo, args));
    let capture = |generation: &str, key: &str, scope: &str| {
        run(&[
            "--experimental",
            "capture",
            "--from",
            workspace.to_str().unwrap(),
            "--recursive",
            "--expected-generation",
            generation,
            "--request-key",
            key,
            scope,
        ])
    };
    run(&["--experimental", "init"]);
    capture("0", "a-base", "sibling");
    run(&[
        "--experimental",
        "commit",
        "--expected-generation",
        "1",
        "--request-key",
        "base-commit",
        "--author",
        "Example <example@test.invalid>",
        "-m",
        "Base",
    ]);
    let pinned = b"unfinished\x00\xff\r\n";
    fs::write(workspace.join("content/run"), pinned).unwrap();
    fs::set_permissions(
        workspace.join("content/run"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    symlink("run", workspace.join("content/link")).unwrap();
    let saved_key = "z-wip\nsecond line";
    capture("2", saved_key, "content");
    let saved = Repository::open(&repo).unwrap().status().unwrap();
    assert_eq!(saved.generation, 3);
    run(&[
        "--experimental",
        "history",
        "undo",
        saved_key,
        "--expected-generation",
        "3",
        "--request-key",
        "undo-wip",
    ]);
    fs::write(workspace.join("sibling"), b"newer live work").unwrap();
    capture("4", "n-later", "sibling");
    fs::remove_dir_all(&workspace).unwrap();
    let current = run(&["status"]);

    let listed = run(&["recover", "list"]);
    assert_eq!(listed.lines().count(), 3);
    assert!(
        listed
            .lines()
            .next()
            .unwrap()
            .starts_with("capture=\"a-base\" ")
    );
    assert!(
        listed
            .lines()
            .nth(1)
            .unwrap()
            .starts_with("capture=\"n-later\" ")
    );
    assert_eq!(
        listed.lines().nth(2).unwrap(),
        format!(
            "capture={saved_key:?} root={} generation=3 revision={}",
            saved.root,
            saved.revision.unwrap()
        )
    );
    let page = run(&["recover", "list", "--after", "m-cursor", "--limit", "1"]);
    assert_eq!(page.lines().count(), 1);
    assert!(page.starts_with("capture=\"n-later\" "));
    assert!(run(&["recover", "list", "--after", saved_key]).is_empty());
    assert!(run(&["recover", "list", "--limit", "0"]).is_empty());
    refused(
        cli(&repo, &["recover", "list", "--limit", "1001"]),
        "maximum 1000 records",
    );

    let recover = |key: &str, to: &Path| {
        cli(
            &repo,
            &[
                "--experimental",
                "recover",
                "capture",
                key,
                "--to",
                to.to_str().unwrap(),
            ],
        )
    };
    let fresh = root.join("separate");
    refused(
        cli(
            &repo,
            &[
                "recover",
                "capture",
                saved_key,
                "--to",
                fresh.to_str().unwrap(),
            ],
        ),
        "require --experimental",
    );
    for other in ["base-commit", "missing-key"] {
        refused(
            recover(other, &fresh),
            "requires a committed capture receipt",
        );
        assert!(!fresh.exists());
    }
    let occupied = root.join("occupied");
    fs::create_dir(&occupied).unwrap();
    fs::write(occupied.join("sentinel"), b"keep me").unwrap();
    refused(recover(saved_key, &occupied), "exist");
    assert_eq!(fs::read(occupied.join("sentinel")).unwrap(), b"keep me");
    let aliased = root.join("alias");
    symlink(&occupied, &aliased).unwrap();
    let escaped = aliased.join("would-write");
    refused(recover(saved_key, &escaped), "without following symlinks");
    assert!(!occupied.join("would-write").exists());

    let summary = success(recover(saved_key, &fresh));
    assert!(summary.contains(&format!("source={}", saved.root)));
    assert_eq!(
        fs::read(fresh.join("sibling")).unwrap(),
        b"retained sibling\r\n"
    );
    assert_eq!(fs::read(fresh.join("content/run")).unwrap(), pinned);
    assert_ne!(
        fs::metadata(fresh.join("content/run"))
            .unwrap()
            .permissions()
            .mode()
            & 0o100,
        0
    );
    assert_eq!(
        fs::read_link(fresh.join("content/link")).unwrap(),
        Path::new("run")
    );
    assert!(fresh.join("content/empty").is_dir());
    assert!(!fresh.join(".avc").exists());
    assert_eq!(run(&["status"]), current);
    assert!(!workspace.exists());

    // A list row describes a committed capture, not proof its bytes are still
    // present. Damage to an old retained sibling is never hidden by recovery.
    let db = rusqlite::Connection::open(repo.join(".avc/store.sqlite")).unwrap();
    let id = Object::Blob(b"retained sibling\r\n".to_vec()).id().unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
            [id.to_bytes().unwrap().as_slice()]
        )
        .unwrap(),
        1
    );
    assert_eq!(run(&["recover", "list"]), listed);
    let damaged = root.join("must-stay-absent");
    refused(recover(saved_key, &damaged), "object hash mismatch");
    assert!(!damaged.exists());
    assert_eq!(run(&["status"]), current);
}
