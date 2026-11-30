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
fn captured_work_can_resume_independently_and_return_for_native_merge() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let original = root.join("original");
    let resumed = root.join("resumed");
    fs::create_dir(&original).unwrap();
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
    fs::write(original.join("different"), b"different task").unwrap();
    capture(&original, &original, "4", "different", &["different"]);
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

    let files = if cfg!(any(target_os = "linux", target_os = "macos")) {
        let target = resumed.to_str().unwrap();
        refused(
            cli(
                &original,
                &["history", "fork", "--capture", key, "--to", target],
            ),
            "writes require --experimental",
        );
        refused(
            cli(
                &original,
                &["--experimental", "history", "fork", "--to", target],
            ),
            "requires exactly one",
        );
        refused(
            cli(
                &original,
                &[
                    "--experimental",
                    "history",
                    "fork",
                    "--capture",
                    "base",
                    "--to",
                    target,
                ],
            ),
            "requires a committed capture receipt",
        );
        assert!(!resumed.exists());
        let fork = [
            "--experimental",
            "history",
            "fork",
            "--capture",
            key,
            "--to",
            target,
        ];
        run(&original, &fork);
        refused(cli(&original, &fork), "path already exists");

        let authored = root.join("authored");
        run(
            &original,
            &[
                "--experimental",
                "history",
                "fork",
                "--revision",
                &parent.to_string(),
                "--to",
                authored.to_str().unwrap(),
            ],
        );
        assert_eq!(status(&authored).revision, Some(parent));
        let instance = |project: &Path| -> Vec<u8> {
            rusqlite::Connection::open(project.join(".avc/store.sqlite"))
                .unwrap()
                .query_row("SELECT instance FROM repository", [], |row| row.get(0))
                .unwrap()
        };
        assert_ne!(instance(&original), instance(&authored));
        assert_ne!(instance(&authored), instance(&resumed));
        assert!(
            run(&authored, &["status", "--worktree"])
                .contains("No differences in observed scopes.")
        );
        let dangling = root.join("dangling");
        symlink("missing", &dangling).unwrap();
        refused(
            cli(
                &original,
                &[
                    "--experimental",
                    "history",
                    "fork",
                    "--revision",
                    &parent.to_string(),
                    "--to",
                    dangling.to_str().unwrap(),
                ],
            ),
            "path already exists",
        );
        assert_eq!(fs::read_link(dangling).unwrap(), Path::new("missing"));
        assert_eq!(fs::read(authored.join("note")).unwrap(), base_bytes);
        assert!(!authored.join("different").exists());
        resumed.clone()
    } else {
        fs::create_dir(&resumed).unwrap();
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
        let files = resumed.join("files");
        run(
            &resumed,
            &["--experimental", "restore", "--to", files.to_str().unwrap()],
        );
        files
    };
    let imported = status(&resumed);
    assert_eq!(
        (imported.root, imported.revision, imported.generation),
        (pinned.root, Some(parent), 1)
    );
    assert!(run(&resumed, &["recover", "list"]).is_empty());
    assert!(run(&resumed, &["ref", "list"]).is_empty());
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

    let returned = root.join("return.avc");
    run(
        &resumed,
        &[
            "export",
            "--history",
            "--output",
            returned.to_str().unwrap(),
        ],
    );
    let revision = result.revision.unwrap();
    let pin = revision.to_string();
    let receive = |path: &Path, expected: &str, generation: &str, key: &str| {
        cli(
            &original,
            &[
                "--experimental",
                "history",
                "receive",
                "--input",
                path.to_str().unwrap(),
                "--into",
                "incoming/task",
                "--revision",
                expected,
                "--expected-generation",
                generation,
                "--request-key",
                key,
            ],
        )
    };
    let corrupt = root.join("corrupt.avc");
    let mut bytes = fs::read(&returned).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&corrupt, bytes).unwrap();
    refused(receive(&corrupt, &pin, "0", "return"), "export checksum");
    refused(
        receive(&bundle, &parent.to_string(), "0", "return"),
        "requires clean authored source",
    );
    refused(
        receive(&returned, &parent.to_string(), "0", "return"),
        "does not match the pinned authored revision",
    );
    refused(receive(&returned, &pin, "1", "return"), "stale reference");

    // Deny the journal insert after object installation. Both must roll back.
    let db = rusqlite::Connection::open(original.join(".avc/store.sqlite")).unwrap();
    let count = || {
        db.query_row("SELECT count(*) FROM objects", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let before = count();
    db.execute_batch("CREATE TRIGGER deny_return BEFORE INSERT ON operations WHEN NEW.kind = 'receive-history' BEGIN SELECT RAISE(ABORT, 'deny return receipt'); END;").unwrap();
    refused(
        receive(&returned, &pin, "0", "return"),
        "deny return receipt",
    );
    assert_eq!(count(), before);
    assert_eq!(status(&original), original_now);
    let repo = Repository::open(&original).unwrap();
    let incoming = "incoming/task".parse().unwrap();
    assert!(repo.reference(&incoming).unwrap().is_none());
    assert!(repo.receipt("return").unwrap().is_none());
    assert!(repo.revision(revision).is_err());
    drop(repo);
    db.execute_batch("DROP TRIGGER deny_return").unwrap();

    let receipt = success(receive(&returned, &pin, "0", "return"));
    assert!(receipt.contains(&format!(
        "ref=incoming/task revision={pin} generation=1 request=return operation=receive-history"
    )));
    assert_eq!(status(&original), original_now);
    assert_eq!(fs::read(&note).unwrap(), b"keep these live edits");
    let mut repo = Repository::open(&original).unwrap();
    assert_eq!(
        repo.reference(&incoming).unwrap().unwrap().revision,
        revision
    );
    assert_eq!(repo.revision(revision).unwrap().parents, [parent]);
    assert_eq!(
        repo.reference(&"main".parse().unwrap())
            .unwrap()
            .unwrap()
            .revision,
        parent
    );
    let left = original_now.revision.unwrap();
    let left_root = repo.revision(left).unwrap().root;
    let base_root = repo.revision(parent).unwrap().root;
    repo.set_reference(&incoming, left, 1, "move-incoming")
        .unwrap();
    drop(repo);
    assert_eq!(success(receive(&returned, &pin, "0", "return")), receipt);
    assert_eq!(run(&original, &["receipt", "return"]), receipt);
    refused(receive(&corrupt, &pin, "0", "return"), "export checksum");
    refused(
        receive(&returned, &pin, "1", "stale-return"),
        "stale reference",
    );
    assert!(
        Repository::open(&original)
            .unwrap()
            .receipt("stale-return")
            .unwrap()
            .is_none()
    );
    refused(
        cli(
            &original,
            &[
                "--experimental",
                "ref",
                "set",
                "incoming/task",
                "--revision",
                &pin,
                "--expected-generation",
                "0",
                "--request-key",
                "return",
            ],
        ),
        "request key reused",
    );
    assert!(
        run(&original, &["ref", "show", "incoming/task"])
            .contains(&format!("revision={left} generation=2"))
    );

    // Review the exact returned commit regardless of the incoming name's move.
    let route = run(
        &original,
        &["history", "merge-base", &left.to_string(), &pin],
    );
    assert!(route.starts_with(&format!("base-revision={parent} base-root={base_root} ")));
    assert!(
        run(
            &original,
            &["diff", &base_root.to_string(), &result.root.to_string()]
        )
        .contains("note")
    );
    run(
        &original,
        &[
            "--experimental",
            "history",
            "undo",
            "dirty-original",
            "--expected-generation",
            "7",
            "--request-key",
            "park-original",
        ],
    );
    run(
        &original,
        &[
            "--experimental",
            "source",
            "merge",
            &base_root.to_string(),
            &left_root.to_string(),
            &result.root.to_string(),
            "--expected-generation",
            "8",
            "--request-key",
            "merge-return",
        ],
    );
    run(
        &original,
        &[
            "--experimental",
            "commit",
            "--merge-parent",
            &pin,
            "--author",
            "Example <example@test.invalid>",
            "-m",
            "Merge returned task",
            "--expected-generation",
            "9",
            "--request-key",
            "merge-authored",
        ],
    );
    let after_merge = status(&original);
    let repo = Repository::open(&original).unwrap();
    assert_eq!(
        repo.revision(after_merge.revision.unwrap())
            .unwrap()
            .parents,
        [left, revision]
    );
    assert_eq!(
        cli(&original, &["show", "different"]).stdout,
        b"different task"
    );
    assert_eq!(
        cli(&original, &["show", "note"]).stdout,
        b"finished independently\n"
    );
    assert_eq!(fs::read(&note).unwrap(), b"keep these live edits");

    // Damage the captured head's authored source rather than the dirty root.
    // A history transfer needs both, and must refuse before producing output.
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
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        let bad_fork = root.join("damaged-fork");
        refused(
            cli(
                &original,
                &[
                    "--experimental",
                    "history",
                    "fork",
                    "--capture",
                    key,
                    "--to",
                    bad_fork.to_str().unwrap(),
                ],
            ),
            "object hash mismatch",
        );
        assert!(!bad_fork.exists());
    }
    assert_eq!(status(&original), after_merge);
    assert_eq!(status(&resumed), result);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn fork_refuses_a_nested_destination_or_source_administration_binding() {
    use avc::{
        Entry,
        engine::{Edit, Engine},
    };

    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    fs::create_dir(&source).unwrap();
    let mut repo = Repository::init(&source).unwrap();
    let mut engine = Engine::new();
    let empty = engine.empty().unwrap();
    let fork = |revision: avc::Id, destination: &Path| {
        cli(
            &source,
            &[
                "--experimental",
                "history",
                "fork",
                "--revision",
                &revision.to_string(),
                "--to",
                destination.to_str().unwrap(),
            ],
        )
    };
    let base = repo
        .commit("Example <example@test.invalid>", "Base", 0, "base")
        .unwrap()
        .after;
    let nested = source.join("nested");
    refused(
        fork(base.revision.unwrap(), &nested),
        "must be outside the source project",
    );
    assert!(!nested.exists());
    for (i, name) in [".avc", ".GiT"].iter().enumerate() {
        let root = engine
            .edit(
                empty,
                &[Edit {
                    path: vec![name.as_bytes().to_vec()],
                    expected: Entry::Absent,
                    value: Entry::Directory(empty),
                }],
            )
            .unwrap();
        let selected = repo
            .commit_source(&engine, root, (1 + 2 * i) as u64, name)
            .unwrap()
            .after;
        let authored = repo
            .commit(
                "Example <example@test.invalid>",
                "Admin binding",
                selected.generation,
                &format!("commit-{i}"),
            )
            .unwrap()
            .after;
        let destination = scratch.path().join("refused");
        refused(
            fork(authored.revision.unwrap(), &destination),
            "top-level .avc or .git",
        );
        assert!(!destination.exists());
        assert_eq!(repo.status().unwrap(), authored);
    }
    assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 1);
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
    let store = Repository::open(&repo).unwrap();
    let selected = store.status().unwrap();
    refused(recover(saved_key, &damaged), "object hash mismatch");
    assert!(!damaged.exists());
    refused(cli(&repo, &["status"]), "object hash mismatch");
    assert_eq!(store.status().unwrap(), selected);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn primary_can_recover_a_lost_linked_capture_without_acquiring_its_selection() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let primary = root.join("primary");
    let task = root.join("task");
    let moved = root.join("moved-task");
    fs::create_dir(&primary).unwrap();
    success(cli(&primary, &["--experimental", "init"]));
    fs::write(primary.join("note"), b"shared base\n").unwrap();
    success(cli(
        &primary,
        &[
            "--experimental",
            "capture",
            "note",
            "--expected-generation",
            "0",
            "--request-key",
            "primary-capture",
        ],
    ));
    success(cli(
        &primary,
        &[
            "--experimental",
            "commit",
            "--saved",
            "--author",
            "Ada",
            "-m",
            "base",
        ],
    ));
    let store = Repository::open(&primary).unwrap();
    let unchanged = store.status().unwrap();
    Repository::add_worktree(&primary, None, &task).unwrap();
    fs::write(task.join("note"), b"saved in task\n").unwrap();
    let key = "task-capture";
    success(cli(
        &task,
        &[
            "--experimental",
            "capture",
            "note",
            "--expected-generation",
            "0",
            "--request-key",
            key,
        ],
    ));
    let saved = Repository::open(&task).unwrap().status().unwrap();
    let list = |dir: &Path| cli(dir, &["recover", "list", "--linked"]);
    let recover = |dir: &Path, key: &str, to: &Path, linked: bool| {
        let mut args = vec![
            "--experimental",
            "recover",
            "capture",
            key,
            "--to",
            to.to_str().unwrap(),
        ];
        if linked {
            args.push("--linked");
        }
        cli(dir, &args)
    };
    let output = root.join("recovered-task");
    refused(list(&task), "requires the primary worktree");
    refused(
        recover(&task, key, &output, true),
        "requires the primary worktree",
    );
    assert!(!output.exists());
    fs::write(task.join("note"), b"later unrecorded edit\n").unwrap();
    fs::rename(&task, &moved).unwrap();
    assert!(Repository::open(&moved).is_err());

    let listed = success(list(&primary));
    assert_eq!(
        listed,
        format!(
            "capture={key:?} root={} generation=1 revision={}\n",
            saved.root,
            saved.revision.unwrap()
        )
    );
    assert!(
        success(cli(
            &primary,
            &["recover", "list", "--linked", "--after", key]
        ))
        .is_empty()
    );
    let local = success(cli(&primary, &["recover", "list"]));
    assert!(local.contains("primary-capture") && !local.contains(key));
    refused(cli(&primary, &["receipt", key]), "request key reused");
    refused(recover(&primary, key, &output, false), "request key reused");
    refused(
        recover(&primary, "primary-capture", &output, true),
        "requires a committed capture receipt",
    );
    assert!(!output.exists());
    success(recover(&primary, key, &output, true));
    assert_eq!(fs::read(output.join("note")).unwrap(), b"saved in task\n");
    assert!(!output.join(".avc").exists());
    fs::write(output.join("note"), b"keep recovery edits\n").unwrap();
    refused(recover(&primary, key, &output, true), "exist");
    assert_eq!(
        fs::read(output.join("note")).unwrap(),
        b"keep recovery edits\n"
    );
    assert_eq!(
        fs::read(moved.join("note")).unwrap(),
        b"later unrecorded edit\n"
    );
    assert_eq!(fs::read(primary.join("note")).unwrap(), b"shared base\n");
    assert_eq!(store.status().unwrap(), unchanged);

    let artifact = root.join("backup.sqlite");
    let restored = root.join("restored");
    Repository::backup_to(&primary, &artifact).unwrap();
    Repository::restore_backup(&artifact, &restored).unwrap();
    assert_eq!(success(list(&restored)), listed);
    let copied = root.join("from-backup");
    success(recover(&restored, key, &copied, true));
    assert_eq!(fs::read(copied.join("note")).unwrap(), b"saved in task\n");
    assert_eq!(
        Repository::open(&restored).unwrap().status().unwrap(),
        unchanged
    );

    let db = rusqlite::Connection::open(primary.join(".avc/store.sqlite")).unwrap();
    let id = Object::Blob(b"saved in task\n".to_vec()).id().unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
            [id.to_bytes().unwrap().as_slice()]
        )
        .unwrap(),
        1
    );
    assert_eq!(success(list(&primary)), listed);
    let damaged = root.join("damaged");
    refused(
        recover(&primary, key, &damaged, true),
        "object hash mismatch",
    );
    assert!(!damaged.exists());
}
