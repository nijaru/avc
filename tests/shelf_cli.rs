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
fn including_untracked_frees_the_editor_for_a_branch_that_tracks_the_same_path() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let editor = root.join("editor");
    let other = root.join("other");
    fs::create_dir_all(editor.join("src")).unwrap();
    ok(&editor, &["--experimental", "init"]);
    fs::write(editor.join(".gitignore"), b"*.tmp\n/build/\n").unwrap();
    fs::write(editor.join("src/base"), b"base").unwrap();
    fs::write(editor.join("src/gone"), b"restore me").unwrap();
    ok(
        &editor,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "base",
            ".gitignore",
            "src",
        ],
    );
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    let repo = Repository::open(&editor).unwrap();
    let base = repo.status().unwrap();
    let inode = fs::metadata(&editor).unwrap().ino();
    Repository::add_worktree(&editor, base.revision, &other).unwrap();
    ok(&other, &["--experimental", "branch", "new", "other"]);
    fs::write(other.join("src/new"), b"new on other branch").unwrap();
    ok(
        &other,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "other's file",
            "src/new",
        ],
    );
    ok(&other, &["--experimental", "branch", "detach"]);
    fs::write(editor.join("src/base"), b"unsaved to history").unwrap();
    fs::remove_file(editor.join("src/gone")).unwrap();
    fs::write(editor.join("src/new"), b"new local bytes").unwrap();
    fs::write(editor.join("src/local.tmp"), b"ignored output").unwrap();
    fs::create_dir(editor.join("build")).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(editor.join("build/ignored-pipe"))
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir(editor.join("samples")).unwrap();
    fs::write(editor.join("samples/new"), b"a whole new directory").unwrap();
    fs::write(
        editor.join("samples/blocking.tmp"),
        b"must not move ignored children",
    )
    .unwrap();

    let shelf = [
        "--experimental",
        "shelf",
        "save",
        "--include-untracked",
        "--request-key",
        SAVE,
    ];
    refused(
        &editor,
        &[&shelf[..], &["src/new"]].concat(),
        "cannot be combined with paths",
    );
    refused(
        &editor,
        &["--experimental", "branch", "switch", "other"],
        "occupied path src/new",
    );
    refused(&editor, &shelf, "unexpected entry blocking.tmp");
    assert_eq!(repo.status().unwrap(), base);
    assert!(repo.receipt(SAVE).unwrap().is_none());
    assert!(Repository::list_shelves(&editor).unwrap().is_empty());
    assert!(Repository::pending_switch(&editor).unwrap().is_none());
    assert_eq!(
        fs::read(editor.join("samples/blocking.tmp")).unwrap(),
        b"must not move ignored children"
    );
    assert_eq!(
        fs::read(editor.join("src/base")).unwrap(),
        b"unsaved to history"
    );
    assert!(!editor.join("src/gone").exists());
    fs::rename(
        editor.join("samples/blocking.tmp"),
        editor.join("build/blocking.tmp"),
    )
    .unwrap();

    let saved = ok(&editor.join("src"), &shelf);
    assert_eq!(fs::read(editor.join("src/base")).unwrap(), b"base");
    assert_eq!(fs::read(editor.join("src/gone")).unwrap(), b"restore me");
    assert!(!editor.join("src/new").exists());
    assert!(!editor.join("samples").exists());
    assert_eq!(repo.status().unwrap().revision, base.revision);
    ok(&editor, &["--experimental", "branch", "switch", "other"]);
    assert_eq!(
        fs::read(editor.join("src/new")).unwrap(),
        b"new on other branch"
    );
    let other_selection = repo.status().unwrap();
    fs::write(editor.join("src/base"), b"later live bytes").unwrap();
    let report = ok(&editor, &["diff", "--shelf", SAVE, "--text"]);
    let [saved_entry] = Repository::list_shelves(&editor)
        .unwrap()
        .try_into()
        .unwrap();
    let roots = [base.root.to_string(), saved_entry.root.to_string()];
    assert_eq!(
        report,
        ok(&editor, &["diff", &roots[0], &roots[1], "--text"])
    );
    for expected in [
        "-base",
        "+unsaved to history",
        "-restore me",
        "+new local bytes",
        "+a whole new directory",
    ] {
        assert!(report.contains(expected), "{report}");
    }
    for excluded in [
        "new on other branch",
        "later live bytes",
        "ignored output",
        "blocking.tmp",
    ] {
        assert!(!report.contains(excluded), "{report}");
    }
    let scoped = ok(
        &editor.join("src"),
        &["diff", "--shelf", SAVE, "--text", "--path", "new"],
    );
    assert!(scoped.contains("+new local bytes") && !scoped.contains("unsaved to history"));
    for incompatible in [
        vec!["--saved"],
        vec!["--capture", SAVE],
        vec![&roots[0], &roots[1]],
        vec!["--hunks", "--path", "src/new"],
    ] {
        let words = [&["diff", "--shelf", SAVE][..], &incompatible].concat();
        let output = avc(&editor, &words);
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{words:?}: {output:?}"
        );
    }
    refused(&editor, &["diff", "--shelf", APPLY], "no such shelf save");
    assert_eq!(repo.status().unwrap(), other_selection);
    assert_eq!(
        fs::read(editor.join("src/base")).unwrap(),
        b"later live bytes"
    );
    fs::write(editor.join("src/base"), b"base").unwrap();
    ok(&editor, &["--experimental", "branch", "switch", "main"]);
    ok(
        &editor,
        &[
            "--experimental",
            "shelf",
            "apply",
            SAVE,
            "--request-key",
            APPLY,
        ],
    );
    assert_eq!(ok(&editor, &shelf), saved);
    refused(
        &editor,
        &["--experimental", "shelf", "save", "--request-key", SAVE],
        "reuse",
    );
    assert_eq!(repo.status().unwrap().revision, base.revision);
    assert_eq!(repo.status().unwrap().root, base.root);
    assert_eq!(fs::metadata(&editor).unwrap().ino(), inode);
    assert!(!editor.join("src/gone").exists());
    for (path, bytes) in [
        ("src/new", b"new local bytes".as_slice()),
        ("src/base", b"unsaved to history"),
        ("samples/new", b"a whole new directory"),
        ("src/local.tmp", b"ignored output"),
        ("build/blocking.tmp", b"must not move ignored children"),
    ] {
        assert_eq!(fs::read(editor.join(path)).unwrap(), bytes);
    }
    assert!(editor.join("build/ignored-pipe").exists());
    let listed = ok(&editor, &["shelf", "list"]);
    assert!(
        listed.contains(&format!("shelf={SAVE} state=saved")),
        "{listed}"
    );
}

#[test]
fn explicit_shelf_saves_new_paths_and_binds_normalized_scope_on_retry() {
    let temp = tempfile::tempdir().unwrap();
    let editor = temp.path().canonicalize().unwrap();
    let inner = editor.join("src");
    fs::create_dir(&inner).unwrap();
    ok(&editor, &["--experimental", "init"]);
    fs::write(inner.join("base"), b"base").unwrap();
    fs::write(inner.join("obsolete"), b"restore me").unwrap();
    ok(
        &editor,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "base",
            "src",
        ],
    );
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    let repo = Repository::open(&editor).unwrap();
    let before = repo.status().unwrap();
    let inode = fs::metadata(&inner).unwrap().ino();
    fs::write(inner.join("base"), b"unshelved tracked edit").unwrap();
    fs::write(inner.join("new"), b"\0new\xff").unwrap();
    fs::write(inner.join("note"), b"unshelved note").unwrap();
    fs::remove_file(inner.join("obsolete")).unwrap();
    fs::create_dir(inner.join("fixture")).unwrap();
    fs::write(inner.join("fixture/sample"), b"nested new file").unwrap();
    refused(
        &editor,
        &["--experimental", "shelf", "save", "."],
        "below the project root",
    );
    refused(
        &inner,
        &[
            "--experimental",
            "shelf",
            "save",
            "fixture",
            "fixture/sample",
        ],
        "overlapping",
    );
    let saved = ok(
        &inner,
        &[
            "--experimental",
            "shelf",
            "save",
            "--request-key",
            SAVE,
            "new",
            "fixture",
            "obsolete",
        ],
    );
    assert!(!inner.join("new").exists());
    assert!(!inner.join("fixture").exists());
    assert_eq!(fs::read(inner.join("obsolete")).unwrap(), b"restore me");
    assert_eq!(
        fs::read(inner.join("base")).unwrap(),
        b"unshelved tracked edit"
    );
    assert_eq!(fs::read(inner.join("note")).unwrap(), b"unshelved note");
    let after_save = repo.status().unwrap();
    assert_eq!(
        (after_save.root, after_save.revision, after_save.generation),
        (before.root, before.revision, before.generation + 1)
    );

    fs::write(inner.join("new"), b"recreated editor bytes").unwrap();
    assert_eq!(
        ok(
            &editor,
            &[
                "--experimental",
                "shelf",
                "save",
                "--request-key",
                SAVE,
                "src/obsolete",
                "src/fixture",
                "src/./new"
            ]
        ),
        saved
    );
    refused(
        &inner,
        &[
            "--experimental",
            "shelf",
            "save",
            "--request-key",
            SAVE,
            "new",
        ],
        "reuse",
    );
    refused(
        &inner,
        &["--experimental", "shelf", "save", "--request-key", SAVE],
        "reuse",
    );
    assert_eq!(repo.status().unwrap(), after_save);
    let apply = [
        "--experimental",
        "shelf",
        "apply",
        SAVE,
        "--request-key",
        APPLY,
    ];
    refused(&inner, &apply, "occupied path src/new");
    assert_eq!(
        fs::read(inner.join("new")).unwrap(),
        b"recreated editor bytes"
    );
    assert_eq!(fs::read(inner.join("obsolete")).unwrap(), b"restore me");
    assert!(!inner.join("fixture").exists());
    fs::remove_file(inner.join("new")).unwrap();
    ok(&inner, &apply);
    assert_eq!(fs::read(inner.join("new")).unwrap(), b"\0new\xff");
    assert_eq!(
        fs::read(inner.join("fixture/sample")).unwrap(),
        b"nested new file"
    );
    assert!(!inner.join("obsolete").exists());
    assert_eq!(
        fs::read(inner.join("base")).unwrap(),
        b"unshelved tracked edit"
    );
    assert_eq!(fs::read(inner.join("note")).unwrap(), b"unshelved note");
    assert_eq!(fs::metadata(&inner).unwrap().ino(), inode);
    let after_apply = repo.status().unwrap();
    assert_eq!(
        (
            after_apply.root,
            after_apply.revision,
            after_apply.generation
        ),
        (before.root, before.revision, before.generation + 2)
    );
}

#[test]
fn pull_then_apply_keeps_incoming_history_and_unrelated_editor_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let peer = root.join("peer");
    let holder = root.join("holder");
    let editor = root.join("editor");
    fs::create_dir(&peer).unwrap();
    fs::create_dir(&holder).unwrap();
    ok(&peer, &["--experimental", "init"]);
    ok(&holder, &["--experimental", "init"]);
    fs::write(peer.join("a"), b"base a").unwrap();
    fs::write(peer.join("b"), b"base b").unwrap();
    fs::write(peer.join("c"), b"base c").unwrap();
    ok(
        &peer,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "base",
            "a",
            "b",
            "c",
        ],
    );
    ok(&peer, &["--experimental", "branch", "new", "main"]);
    let publish = ["--experimental", "push", "../holder"];
    ok(&peer, &publish);
    ok(&root, &["--experimental", "clone", "holder", "editor"]);
    let repo = Repository::open(&editor).unwrap();
    let dir = fs::metadata(&editor).unwrap().ino();
    let base = repo.status().unwrap();
    fs::write(editor.join("a"), b"shelved a").unwrap();
    fs::remove_file(editor.join("b")).unwrap();
    ok(
        &editor,
        &["--experimental", "shelf", "save", "--request-key", SAVE],
    );
    let shelf = Repository::list_shelves(&editor).unwrap().remove(0);

    fs::write(peer.join("c"), b"incoming c").unwrap();
    ok(
        &peer,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "incoming",
        ],
    );
    let incoming = Repository::open(&peer).unwrap().status().unwrap();
    ok(&peer, &publish);
    ok(&editor, &["--experimental", "pull", "../holder"]);
    assert_ne!(incoming.revision, base.revision);
    let before_apply = repo.status().unwrap();
    assert_eq!(before_apply.revision, incoming.revision);
    assert_eq!(before_apply.root, incoming.root);
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"base a");
    assert_eq!(fs::read(editor.join("c")).unwrap(), b"incoming c");
    fs::write(editor.join("c"), b"live edit after pull").unwrap();
    let apply = [
        "--experimental",
        "shelf",
        "apply",
        SAVE,
        "--request-key",
        APPLY,
    ];
    let receipt = ok(&editor, &apply);
    assert!(receipt.contains("operation=shelf-apply"));
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"shelved a");
    assert!(!editor.join("b").exists());
    assert_eq!(fs::read(editor.join("c")).unwrap(), b"live edit after pull");
    assert_eq!(fs::metadata(&editor).unwrap().ino(), dir);
    let after_apply = repo.status().unwrap();
    assert_eq!(after_apply.revision, incoming.revision);
    assert_eq!(after_apply.root, incoming.root);
    assert_eq!(after_apply.generation, before_apply.generation + 1);
    assert_eq!(Repository::list_shelves(&editor).unwrap(), [shelf]);
    fs::write(editor.join("a"), b"later edits").unwrap();
    assert_eq!(ok(&editor, &apply), receipt);
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"later edits");
}

#[test]
fn a_conflicting_shelf_can_be_resolved_in_the_editor_without_authoring() {
    const PREP: &str = "local-00000000000000000000000000003003";
    const CANCEL: &str = "local-00000000000000000000000000003004";
    const AGAIN: &str = "local-00000000000000000000000000003005";
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let editor = root.join("editor");
    fs::create_dir(&editor).unwrap();
    let inode = fs::metadata(&editor).unwrap().ino();
    ok(&editor, &["--experimental", "init"]);
    fs::write(editor.join("a"), b"original\0").unwrap();
    fs::write(editor.join("b"), b"before b").unwrap();
    let commit = |message| {
        ok(
            &editor,
            &[
                "--experimental",
                "commit",
                "--author",
                "Ada",
                "-m",
                message,
                "a",
                "b",
            ],
        );
    };
    commit("base");
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    fs::write(editor.join("a"), b"shelved\0").unwrap();
    fs::write(editor.join("b"), b"shelved b").unwrap();
    ok(
        &editor,
        &["--experimental", "shelf", "save", "--request-key", SAVE],
    );
    fs::write(editor.join("a"), b"intervening commit\0").unwrap();
    commit("advance");
    fs::write(editor.join("note"), b"unrelated work").unwrap();
    let repo = Repository::open(&editor).unwrap();
    let before = repo.status().unwrap();
    let shelves = Repository::list_shelves(&editor).unwrap();
    let apply = [
        "--experimental",
        "shelf",
        "apply",
        SAVE,
        "--request-key",
        APPLY,
    ];
    refused(&editor, &apply, "--prepare");
    assert_eq!(repo.status().unwrap(), before);
    assert!(repo.receipt(APPLY).unwrap().is_none());
    let prepare = |key| {
        [
            "--experimental",
            "shelf",
            "apply",
            SAVE,
            "--prepare",
            "--request-key",
            key,
        ]
    };
    let first = ok(&editor, &prepare(PREP));
    assert_eq!(ok(&editor, &prepare(PREP)), first);
    assert!(first.contains("operation=shelf-prepare"));
    assert!(ok(&editor, &["status"]).contains(&format!("shelf finish {PREP}")));
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"intervening commit\0");
    assert_eq!(fs::read(editor.join("b")).unwrap(), b"before b");
    refused(
        &editor,
        &["--experimental", "history", "undo"],
        "shelf cancel",
    );
    refused(
        &editor,
        &["--experimental", "revert", "--cancel", PREP],
        "not the active revert preparation",
    );
    let cancel = [
        "--experimental",
        "shelf",
        "cancel",
        PREP,
        "--request-key",
        CANCEL,
    ];
    let cancelled = ok(&editor, &cancel);
    assert_eq!(ok(&editor, &cancel), cancelled);
    assert!(cancelled.contains("operation=shelf-cancel"));
    assert_eq!(repo.status().unwrap().root, before.root);
    assert_eq!(Repository::list_shelves(&editor).unwrap(), shelves);

    ok(&editor, &prepare(AGAIN));
    let finish = [
        "--experimental",
        "shelf",
        "finish",
        AGAIN,
        "--request-key",
        APPLY,
    ];
    refused(&editor, &finish, "resolve all saved shelf conflicts");
    assert!(Repository::pending_switch(&editor).unwrap().is_none());
    let (draft, engine) = repo.load().unwrap();
    let avc::Entry::Conflict(conflict) = engine.read(draft.root, &[b"a".to_vec()]).unwrap() else {
        panic!("expected typed saved conflict");
    };
    fs::write(root.join("resolved"), b"resolved\0").unwrap();
    ok(
        &editor,
        &[
            "--experimental",
            "source",
            "resolve",
            "a",
            "--expect",
            &conflict.to_string(),
            "--file",
            "../resolved",
        ],
    );
    let resolved = repo.status().unwrap();
    assert_ne!(resolved.root, before.root);
    fs::write(editor.join("a"), b"live overlapping edit").unwrap();
    let failed = avc(&editor, &finish);
    assert!(!failed.status.success(), "obstruction must refuse");
    assert_eq!(repo.status().unwrap(), resolved);
    assert!(Repository::pending_switch(&editor).unwrap().is_none());
    assert_eq!(fs::read(editor.join("b")).unwrap(), b"before b");
    fs::write(editor.join("a"), b"intervening commit\0").unwrap();
    let applied = ok(&editor, &finish);
    assert!(applied.contains(&format!("shelf={SAVE} preparation={AGAIN}")));
    let after = repo.status().unwrap();
    assert_eq!(after.generation, resolved.generation + 1);
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.root, before.root);
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"resolved\0");
    assert_eq!(fs::read(editor.join("b")).unwrap(), b"shelved b");
    assert_eq!(fs::read(editor.join("note")).unwrap(), b"unrelated work");
    assert_eq!(fs::metadata(&editor).unwrap().ino(), inode);
    assert_eq!(Repository::list_shelves(&editor).unwrap(), shelves);
    assert!(!ok(&editor, &["status"]).contains("Shelf application prepared"));
    refused(&editor, &apply, "request key");
    fs::write(editor.join("a"), b"edit after applying shelf").unwrap();
    assert_eq!(ok(&editor, &finish), applied);
    assert_eq!(
        fs::read(editor.join("a")).unwrap(),
        b"edit after applying shelf"
    );
}

#[test]
fn an_equal_tree_on_an_unrelated_revision_is_not_a_shelf_base() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let editor = root.join("editor");
    let sibling = root.join("sibling");
    fs::create_dir(&editor).unwrap();
    ok(&editor, &["--experimental", "init"]);
    fs::write(editor.join("a"), b"common a").unwrap();
    ok(
        &editor,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "common",
            "a",
        ],
    );
    let repo = Repository::open(&editor).unwrap();
    let common = repo.status().unwrap().revision;
    Repository::add_worktree(&editor, common, &sibling).unwrap();
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    ok(&sibling, &["--experimental", "branch", "new", "other"]);
    for (dir, message) in [(&editor, "first"), (&sibling, "second")] {
        fs::write(dir.join("a"), b"equal source").unwrap();
        ok(
            dir,
            &["--experimental", "commit", "--author", "Ada", "-m", message],
        );
    }
    let saved_base = repo.status().unwrap();
    let other = Repository::open(&sibling).unwrap().status().unwrap();
    assert_eq!(saved_base.root, other.root);
    assert_ne!(saved_base.revision, other.revision);
    fs::write(editor.join("a"), b"shelved a").unwrap();
    ok(
        &editor,
        &["--experimental", "shelf", "save", "--request-key", SAVE],
    );
    refused(
        &sibling,
        &["--experimental", "shelf", "apply", SAVE],
        "does not descend from the shelf's exact authored base",
    );
    assert_eq!(fs::read(sibling.join("a")).unwrap(), b"equal source");
    assert_eq!(Repository::open(&sibling).unwrap().status().unwrap(), other);
    assert!(Repository::pending_switch(&sibling).unwrap().is_none());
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
    let before_conflict = repo.status().unwrap();
    refused(
        &inner,
        &apply,
        "shelf conflicts with changes committed since it was saved",
    );
    assert_eq!(repo.status().unwrap(), before_conflict);
    assert!(Repository::pending_switch(project).unwrap().is_none());
    assert!(
        !project
            .join(".avc")
            .join(format!("switch-{APPLY}"))
            .exists()
    );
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
