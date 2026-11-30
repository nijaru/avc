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
fn capture_history_can_resume_and_commit_independently_in_a_fresh_repository() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let original = root.join("original");
    let resumed = root.join("resumed");
    fs::create_dir(&original).unwrap();
    fs::create_dir(&resumed).unwrap();
    let run = |dir: &Path, args: &[&str]| success(cli(dir, args));
    let commit = |dir: &Path, generation: &str, key: &str| {
        run(
            dir,
            &[
                "--experimental",
                "commit",
                "--author",
                "Example <example@test.invalid>",
                "-m",
                key,
                "--expected-generation",
                generation,
                "--request-key",
                key,
            ],
        );
    };
    let capture = |dir: &Path, files: &Path, generation: &str, key: &str, paths: &[&str]| {
        let mut args = vec![
            "--experimental",
            "capture",
            "--from",
            files.to_str().unwrap(),
            "--expected-generation",
            generation,
            "--request-key",
            key,
        ];
        args.extend(paths);
        run(dir, &args);
    };
    let status = |dir: &Path| Repository::open(dir).unwrap().status().unwrap();
    run(&original, &["--experimental", "init"]);
    let note = original.join("note");
    let base_bytes = b"authored base\n";
    fs::write(&note, base_bytes).unwrap();
    fs::write(original.join("shared"), b"same sibling\r\n").unwrap();
    capture(&original, &original, "0", "seed", &["note", "shared"]);
    commit(&original, "1", "base");
    let parent = status(&original).revision.unwrap();
    run(
        &original,
        &[
            "--experimental",
            "ref",
            "set",
            "main",
            "--revision",
            &parent.to_string(),
            "--expected-generation",
            "0",
            "--request-key",
            "main",
        ],
    );

    let key = "unfinished-task";
    let pinned_bytes = b"unpushed unfinished bytes\0\xff";
    fs::write(&note, pinned_bytes).unwrap();
    capture(&original, &original, "2", key, &["note"]);
    let pinned = status(&original);
    assert_eq!(pinned.revision, Some(parent));
    run(
        &original,
        &[
            "--experimental",
            "history",
            "undo",
            key,
            "--expected-generation",
            "3",
            "--request-key",
            "park",
        ],
    );
    fs::write(&note, b"different task").unwrap();
    capture(&original, &original, "4", "different", &["note"]);
    commit(&original, "5", "different-commit");
    fs::write(&note, b"keep these live edits").unwrap();
    capture(&original, &original, "6", "dirty-original", &["note"]);
    let original_now = status(&original);
    assert_ne!(original_now.revision, pinned.revision);
    assert_ne!(original_now.root, pinned.root);

    let bundle = root.join("pinned.avc");
    let exported = |key: &str, output: &Path| {
        cli(
            &original,
            &[
                "export",
                "--history",
                "--capture",
                key,
                "--output",
                output.to_str().unwrap(),
            ],
        )
    };
    let plain = cli(
        &original,
        &[
            "export",
            "--capture",
            key,
            "--output",
            bundle.to_str().unwrap(),
        ],
    );
    assert!(!plain.status.success() && !bundle.exists());
    refused(
        exported("base", &bundle),
        "requires a committed capture receipt",
    );
    assert!(!bundle.exists());
    fs::write(&bundle, b"do not overwrite").unwrap();
    refused(exported(key, &bundle), "exist");
    assert_eq!(fs::read(&bundle).unwrap(), b"do not overwrite");
    fs::remove_file(&bundle).unwrap();
    let report = success(exported(key, &bundle));
    assert!(report.contains(&format!("root={} revision={parent}", pinned.root)));
    assert!(fs::read(&bundle).unwrap().starts_with(b"AVCHIS01"));

    run(&resumed, &["--experimental", "init"]);
    run(
        &resumed,
        &[
            "--experimental",
            "import",
            "--history",
            "--input",
            bundle.to_str().unwrap(),
            "--request-key",
            "resume",
        ],
    );
    let imported = status(&resumed);
    assert_eq!(
        (imported.root, imported.revision, imported.generation),
        (pinned.root, Some(parent), 1)
    );
    assert!(run(&resumed, &["recover", "list"]).is_empty());
    assert!(run(&resumed, &["ref", "list"]).is_empty());
    let files = resumed.join("files");
    run(
        &resumed,
        &["--experimental", "restore", "--to", files.to_str().unwrap()],
    );
    assert_eq!(fs::read(files.join("note")).unwrap(), pinned_bytes);
    assert_eq!(fs::read(files.join("shared")).unwrap(), b"same sibling\r\n");
    fs::write(files.join("note"), b"finished independently\n").unwrap();
    capture(&resumed, &files, "1", key, &["note"]);
    commit(&resumed, "2", "finish");
    let fork = Repository::open(&resumed).unwrap();
    let result = fork.status().unwrap();
    assert_eq!(result.generation, 3);
    let revision = fork.revision(result.revision.unwrap()).unwrap();
    assert_eq!(revision.parents, [parent]);
    assert!(fork.revision(original_now.revision.unwrap()).is_err());
    assert_eq!(
        cli(&resumed, &["show", "note"]).stdout,
        b"finished independently\n"
    );
    assert_eq!(status(&original), original_now);
    assert_eq!(fs::read(&note).unwrap(), b"keep these live edits");

    // Damage the captured head's authored source rather than the dirty root.
    // A history transfer needs both, and must refuse before producing output.
    let db = rusqlite::Connection::open(original.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    let id = Object::Blob(base_bytes.to_vec()).id().unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
            [id.to_bytes().unwrap().as_slice()]
        )
        .unwrap(),
        1
    );
    let damaged = root.join("damaged.avc");
    refused(exported(key, &damaged), "object hash mismatch");
    assert!(!damaged.exists());
    assert_eq!(status(&original), original_now);
    assert_eq!(status(&resumed), result);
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
