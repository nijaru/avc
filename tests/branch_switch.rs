#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{
    Entry,
    repository::{Operation, Receipt, Repository},
};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

fn avc(path: &Path, args: &[&str]) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_avc"))
        .current_dir(path)
        .env("PATH", "")
        .args(args)
        .output()
        .unwrap();
    let success = output.status.success();
    (
        success,
        String::from_utf8(if success {
            output.stdout
        } else {
            output.stderr
        })
        .unwrap(),
    )
}

fn ok(path: &Path, args: &[&str]) -> String {
    let (success, text) = avc(path, args);
    assert!(success, "{args:?}: {text}");
    text
}

fn refuse(path: &Path, args: &[&str], why: &str) {
    let (success, text) = avc(path, args);
    assert!(!success && text.contains(why), "{args:?}: {success} {text}");
}

fn write(path: &Path, relative: &str, bytes: &str) {
    fs::write(path.join(relative), bytes).unwrap();
}

fn read(path: &Path, relative: &str) -> String {
    fs::read_to_string(path.join(relative)).unwrap()
}

fn commit(path: &Path, message: &str, paths: &[&str]) {
    let mut args = vec!["--experimental", "commit", "--author", "Ada", "-m", message];
    args.extend(paths);
    ok(path, &args);
}

#[test]
fn restore_one_file_from_saved_source_keeps_the_editor_and_a_before_image() {
    const FIRST: &str = "local-00000000000000000000000000002001";
    const NOOP: &str = "local-00000000000000000000000000002002";
    let temp = tempfile::tempdir().unwrap();
    let editor = temp.path().canonicalize().unwrap();
    ok(&editor, &["--experimental", "init"]);
    write(&editor, "a", "authored");
    write(&editor, "b", "authored b");
    commit(&editor, "base", &["a", "b"]);
    write(&editor, "a", "saved draft");
    ok(&editor, &["--experimental", "capture", "a"]);
    let repo = Repository::open(&editor).unwrap();
    let saved = repo.status().unwrap();
    write(&editor, "a", "uncommitted editor bytes");
    write(&editor, "b", "unrelated live edit");
    let restore = |key| {
        ok(
            &editor,
            &[
                "--experimental",
                "restore",
                "--here",
                "a",
                "--request-key",
                key,
            ],
        )
    };
    restore(FIRST);
    assert_eq!(read(&editor, "a"), "saved draft");
    assert_eq!(read(&editor, "b"), "unrelated live edit");
    assert_eq!(
        ok(&editor, &["recover", "before-restore", FIRST]),
        "uncommitted editor bytes"
    );
    assert!(restore(NOOP).contains("No file exchange"));
    assert_eq!(repo.status().unwrap(), saved);
    write(&editor, "a", "later edit");
    restore(FIRST);
    restore(NOOP);
    assert_eq!(read(&editor, "a"), "later edit");
    refuse(
        &editor,
        &[
            "--experimental",
            "restore",
            "--here",
            "b",
            "--request-key",
            FIRST,
        ],
        "different identity",
    );

    fs::remove_file(editor.join("a")).unwrap();
    std::os::unix::fs::symlink("b", editor.join("a")).unwrap();
    refuse(
        &editor,
        &["--experimental", "restore", "--here", "a"],
        "regular file",
    );
    assert_eq!(fs::read_link(editor.join("a")).unwrap(), Path::new("b"));
    assert_eq!(read(&editor, "b"), "unrelated live edit");
    assert_eq!(repo.status().unwrap(), saved);
}

#[test]
fn author_explicit_directory_replacements_and_switch_back_in_the_same_folder() {
    let temp = tempfile::tempdir().unwrap();
    let editor = temp.path().canonicalize().unwrap();
    let ino = fs::metadata(&editor).unwrap().ino();
    ok(&editor, &["--experimental", "init"]);
    for name in ["tree", "link"] {
        fs::create_dir(editor.join(name)).unwrap();
        write(&editor, &format!("{name}/child"), name);
    }
    write(&editor, "notes", "original sibling");
    commit(&editor, "base", &["tree", "link", "notes"]);
    ok(&editor, &["--experimental", "branch", "new", "before"]);
    ok(&editor, &["--experimental", "branch", "new", "after"]);
    let repo = Repository::open(&editor).unwrap();
    let before = repo.status().unwrap();
    fs::remove_dir_all(editor.join("tree")).unwrap();
    fs::remove_dir_all(editor.join("link")).unwrap();
    write(&editor, "tree", "new regular file");
    std::os::unix::fs::symlink("missing-target", editor.join("link")).unwrap();
    write(&editor, "notes", "unsaved to history");
    refuse(
        &editor,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "implicit",
        ],
        "name this path explicitly",
    );
    refuse(
        &editor,
        &["--experimental", "capture", "--recursive", "tree"],
        "name this path explicitly",
    );
    assert_eq!(repo.status().unwrap(), before);

    commit(&editor, "replace directories", &["tree", "link"]);
    let after = repo.status().unwrap();
    assert_ne!(after.revision, before.revision);
    let engine = repo.load_root(after.root).unwrap();
    let old = repo.load_root(before.root).unwrap();
    assert_eq!(
        engine.read(after.root, &[b"notes".to_vec()]).unwrap(),
        old.read(before.root, &[b"notes".to_vec()]).unwrap()
    );
    ok(&editor, &["--experimental", "branch", "switch", "before"]);
    assert_eq!(read(&editor, "tree/child"), "tree");
    assert_eq!(read(&editor, "link/child"), "link");
    ok(&editor, &["--experimental", "branch", "switch", "after"]);
    assert_eq!(read(&editor, "tree"), "new regular file");
    assert_eq!(
        fs::read_link(editor.join("link")).unwrap(),
        Path::new("missing-target")
    );
    assert_eq!(read(&editor, "notes"), "unsaved to history");
    assert_eq!(fs::metadata(&editor).unwrap().ino(), ino);
}

#[test]
fn restore_a_deleted_tracked_file_without_creating_its_parents_or_changing_history() {
    const KEY: &str = "local-00000000000000000000000000002003";
    let temp = tempfile::tempdir().unwrap();
    let editor = temp.path().canonicalize().unwrap();
    ok(&editor, &["--experimental", "init"]);
    fs::create_dir(editor.join("src")).unwrap();
    write(&editor, "src/run", "saved executable");
    fs::set_permissions(editor.join("src/run"), fs::Permissions::from_mode(0o755)).unwrap();
    commit(&editor, "base", &["src/run"]);
    write(&editor, "notes", "untracked editor work");
    let repo = Repository::open(&editor).unwrap();
    let saved = repo.status().unwrap();
    fs::remove_dir_all(editor.join("src")).unwrap();
    let args = [
        "--experimental",
        "restore",
        "--here",
        "src/run",
        "--request-key",
        KEY,
    ];
    refuse(&editor, &args, "src");
    assert!(!editor.join("src").exists());
    assert!(!editor.join(format!(".avc/restore-{KEY}")).exists());
    fs::create_dir(editor.join("src")).unwrap();
    ok(&editor, &args);
    assert_eq!(read(&editor, "src/run"), "saved executable");
    assert_ne!(
        fs::metadata(editor.join("src/run")).unwrap().mode() & 0o100,
        0
    );
    refuse(
        &editor,
        &["recover", "before-restore", KEY],
        "path was absent",
    );
    fs::remove_file(editor.join("src/run")).unwrap();
    ok(&editor, &args);
    assert!(
        !editor.join("src/run").exists(),
        "retry must not undo a later deletion"
    );
    assert_eq!(read(&editor, "notes"), "untracked editor work");
    assert_eq!(repo.status().unwrap(), saved);
}

#[test]
fn restore_from_an_exact_revision_without_rewinding_the_branch_or_saved_source() {
    const KEY: &str = "local-00000000000000000000000000002004";
    let temp = tempfile::tempdir().unwrap();
    let editor = temp.path().canonicalize().unwrap();
    ok(&editor, &["--experimental", "init"]);
    write(&editor, "a", "original authored");
    commit(&editor, "first", &["a"]);
    let repo = Repository::open(&editor).unwrap();
    let old = repo.status().unwrap().revision.unwrap().to_string();
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    write(&editor, "a", "current authored");
    write(&editor, "new", "not in first revision");
    commit(&editor, "second", &["a", "new"]);
    let tip = repo.status().unwrap().revision.unwrap().to_string();
    write(&editor, "a", "saved but uncommitted");
    ok(&editor, &["--experimental", "capture", "a"]);
    let saved = repo.status().unwrap();
    write(&editor, "a", "live editor bytes");
    refuse(
        &editor,
        &[
            "--experimental",
            "restore",
            "--here",
            "a",
            "--revision",
            &saved.root.to_string(),
        ],
        "expected a revision ID",
    );
    refuse(
        &editor,
        &[
            "--experimental",
            "restore",
            "--here",
            "new",
            "--revision",
            &old,
        ],
        "requires a regular file",
    );
    assert_eq!(read(&editor, "a"), "live editor bytes");
    assert_eq!(read(&editor, "new"), "not in first revision");
    let args = [
        "--experimental",
        "restore",
        "--here",
        "a",
        "--revision",
        &old,
        "--request-key",
        KEY,
    ];
    ok(&editor, &args);
    assert_eq!(read(&editor, "a"), "original authored");
    assert_eq!(
        ok(&editor, &["recover", "before-restore", KEY]),
        "live editor bytes"
    );
    assert_eq!(repo.status().unwrap(), saved);
    write(&editor, "a", "later editor bytes");
    refuse(
        &editor,
        &[
            "--experimental",
            "restore",
            "--here",
            "a",
            "--revision",
            &tip,
            "--request-key",
            KEY,
        ],
        "different identity",
    );
    refuse(
        &editor,
        &[
            "--experimental",
            "restore",
            "--here",
            "a",
            "--request-key",
            KEY,
        ],
        "different identity",
    );
    ok(&editor, &args);
    assert_eq!(read(&editor, "a"), "later editor bytes");
    assert_eq!(repo.status().unwrap(), saved);
}

#[test]
fn file_restore_authenticates_the_route_and_blob_without_reading_unrelated_payloads() {
    const KEY: &str = "local-00000000000000000000000000002005";
    for damaged in ["root", "file", "sibling"] {
        let temp = tempfile::tempdir().unwrap();
        let editor = temp.path().canonicalize().unwrap();
        ok(&editor, &["--experimental", "init"]);
        fs::create_dir(editor.join("src")).unwrap();
        write(&editor, "src/file", "chosen bytes");
        write(&editor, "src/sibling", "different bytes");
        commit(&editor, "base", &["src/file", "src/sibling"]);
        let repo = Repository::open(&editor).unwrap();
        let (saved, engine) = repo.load().unwrap();
        let id = if damaged == "root" {
            saved.root
        } else {
            let Entry::File { blob, .. } = engine
                .read(saved.root, &[b"src".to_vec(), damaged.as_bytes().to_vec()])
                .unwrap()
            else {
                panic!("fixture path must be a file")
            };
            blob
        };
        let db = rusqlite::Connection::open(editor.join(".avc/store.sqlite")).unwrap();
        db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
        assert_eq!(
            db.execute(
                "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
                [id.to_bytes().unwrap().as_slice()]
            )
            .unwrap(),
            1
        );
        drop(db);
        write(&editor, "src/file", "live edits");
        let args = [
            "--experimental",
            "restore",
            "--here",
            "src/file",
            "--request-key",
            KEY,
        ];
        if damaged == "sibling" {
            ok(&editor, &args);
            assert_eq!(read(&editor, "src/file"), "chosen bytes");
            assert_eq!(read(&editor, "src/sibling"), "different bytes");
            assert_eq!(
                ok(&editor, &["recover", "before-restore", KEY]),
                "live edits"
            );
        } else {
            assert!(!avc(&editor, &args).0);
            assert_eq!(read(&editor, "src/file"), "live edits");
            assert!(!editor.join(format!(".avc/restore-{KEY}")).exists());
        }
        assert!(
            repo.verify(saved.root).is_err(),
            "restore is not full verification or repair"
        );
        assert_eq!(repo.status().unwrap(), saved);
    }
}

#[test]
fn receive_and_fast_forward_between_independent_native_projects() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let editor = root.join("editor");
    let peer = root.join("peer");
    fs::create_dir(&editor).unwrap();
    ok(&editor, &["--experimental", "init"]);
    write(&editor, "a", "first");
    write(&editor, "notes", "keep");
    commit(&editor, "base", &["a", "notes"]);
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    let repo = Repository::open(&editor).unwrap();
    let before = repo.status().unwrap();
    let base = before.revision.unwrap().to_string();
    ok(
        &editor,
        &[
            "--experimental",
            "history",
            "fork",
            "--revision",
            &base,
            "--to",
            "../peer",
        ],
    );
    write(&peer, "a", "second");
    commit(&peer, "edit", &[]);
    let tip = Repository::open(&peer)
        .unwrap()
        .status()
        .unwrap()
        .revision
        .unwrap()
        .to_string();
    ok(&peer, &["export", "--history", "--output", "../change.avc"]);
    ok(
        &editor,
        &[
            "--experimental",
            "history",
            "receive",
            "--input",
            "../change.avc",
            "--revision",
            &tip,
            "--into",
            "incoming/peer",
            "--expected-generation",
            "0",
            "--request-key",
            "receive-peer",
        ],
    );
    assert_eq!(repo.status().unwrap(), before);
    write(&editor, "notes", "editor draft");
    write(&editor, "a", "overlap");
    let key = "local-0000000000000000000000000000000a";
    let advance = [
        "--experimental",
        "branch",
        "advance",
        &tip,
        "--request-key",
        key,
    ];
    refuse(&editor, &advance, "preserve your local edits");
    assert!(Repository::pending_switch(&editor).unwrap().is_none());
    assert!(repo.receipt(key).unwrap().is_none());
    assert_eq!(read(&editor, "a"), "overlap");
    write(&editor, "a", "first");
    assert!(ok(&editor, &advance).contains("operation=branch-advance branch=main"));
    assert_eq!(repo.branch_context().unwrap().1.unwrap().as_str(), "main");
    assert_eq!(read(&editor, "a"), "second");
    assert_eq!(read(&editor, "notes"), "editor draft");
    assert_eq!(read(&editor, &format!(".avc/switch-{key}/0")), "first");
    let after = repo.status().unwrap();
    assert_eq!(after.generation, before.generation + 1);
    assert_eq!(after.revision.unwrap().to_string(), tip);
    assert!(ok(&editor, &advance).contains("operation=branch-advance"));
    assert!(ok(&editor, &["--experimental", "branch", "advance", &tip]).contains("Already at"));
    refuse(
        &editor,
        &[
            "--experimental",
            "branch",
            "advance",
            &base,
            "--request-key",
            key,
        ],
        "request key",
    );
    refuse(
        &editor,
        &["--experimental", "branch", "advance", &base],
        "not a fast-forward",
    );
    refuse(
        &editor,
        &["--experimental", "history", "undo"],
        "undo cannot reverse a workspace advance",
    );
    assert_eq!(repo.status().unwrap(), after);
}

struct Project {
    _temp: tempfile::TempDir,
    primary: PathBuf,
    topic: PathBuf,
}

impl Project {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let primary = root.join("project");
        let topic = root.join("parallel");
        fs::create_dir_all(primary.join("src")).unwrap();
        ok(&primary, &["--experimental", "init"]);
        for (path, bytes) in [
            ("src/main", "original"),
            ("src/delete", "obsolete"),
            ("tool", "tool"),
            ("notes", "notes"),
            (".gitignore", "build/\n"),
        ] {
            write(&primary, path, bytes);
        }
        commit(
            &primary,
            "initial",
            &["src/main", "src/delete", "tool", "notes", ".gitignore"],
        );
        ok(&primary, &["--experimental", "branch", "new", "main"]);
        ok(
            &primary,
            &["--experimental", "worktree", "add", "../parallel"],
        );
        ok(&topic, &["--experimental", "branch", "new", "topic"]);
        write(&topic, "src/main", "topic contents");
        write(&topic, "src/added", "new file");
        fs::remove_file(topic.join("src/delete")).unwrap();
        fs::set_permissions(topic.join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
        // A tracked commit detects the deletion and an explicit capture adds a new path.
        commit(&topic, "replacement, mode, and removal", &[]);
        commit(&topic, "addition", &["src/added"]);
        Self {
            _temp: temp,
            primary,
            topic,
        }
    }

    fn detach_topic(&self) {
        ok(&self.topic, &["--experimental", "branch", "detach"]);
    }
}

#[test]
fn switch_from_an_editor_folder_changes_only_the_branch_delta() {
    let p = Project::new();
    let path = &p.primary;
    let src = path.join("src");
    let ino = fs::metadata(path).unwrap().ino();
    let src_ino = fs::metadata(&src).unwrap().ino();
    let before = Repository::open(path).unwrap().status().unwrap();
    let topic = Repository::open(&p.topic).unwrap().status().unwrap();
    let switch = ["--experimental", "branch", "switch", "topic"];
    refuse(path, &switch, "already attached");
    p.detach_topic();
    refuse(
        path,
        &["branch", "switch", "topic"],
        "require --experimental",
    );
    write(path, "notes", "uncommitted unrelated edit");
    let notes_ino = fs::metadata(path.join("notes")).unwrap().ino();
    fs::create_dir(path.join("build")).unwrap();
    write(path, "build/data", "ignored build data");
    write(path, "src/scratch", "new untracked file");
    let mut editor = OpenOptions::new()
        .append(true)
        .open(path.join("src/main"))
        .unwrap();
    let original_ino = editor.metadata().unwrap().ino();
    let result = ok(&src, &switch);
    let key = result
        .split_whitespace()
        .find_map(|word| word.strip_prefix("request="))
        .unwrap();
    let repo = Repository::open(path).unwrap();
    let Some(Receipt::Selection(receipt)) = repo.receipt(key).unwrap() else {
        panic!("expected switch receipt");
    };
    assert_eq!(
        receipt.operation,
        Operation::BranchSwitch {
            name: "topic".parse().unwrap()
        }
    );
    assert_eq!(receipt.before, before);
    assert_eq!(receipt.after.revision, topic.revision);
    assert_eq!(receipt.after.generation, before.generation + 1);
    assert_eq!(
        repo.branch_context().unwrap(),
        (receipt.after, Some("topic".parse().unwrap()))
    );
    assert_eq!(fs::metadata(path).unwrap().ino(), ino);
    assert_eq!(fs::metadata(&src).unwrap().ino(), src_ino);
    assert_eq!(read(path, "src/main"), "topic contents");
    assert_eq!(read(path, "src/added"), "new file");
    assert!(!src.join("delete").exists());
    assert_ne!(fs::metadata(path.join("tool")).unwrap().mode() & 0o100, 0);
    assert_eq!(read(path, "notes"), "uncommitted unrelated edit");
    assert_eq!(fs::metadata(path.join("notes")).unwrap().ino(), notes_ino);
    assert_eq!(read(path, "build/data"), "ignored build data");
    assert_eq!(read(path, "src/scratch"), "new untracked file");
    assert_eq!(read(&p.topic, "src/main"), "topic contents");
    // The open editor FD still names the displaced file. Its subsequent save
    // survives in escrow without changing the new branch's bytes.
    editor.write_all(b" + late save").unwrap();
    let stage = path.join(format!(".avc/switch-{key}"));
    let map = read(&stage, "paths.txt");
    let slot = map
        .lines()
        .find_map(|line| line.strip_suffix(": src/main"))
        .unwrap();
    assert_eq!(fs::metadata(stage.join(slot)).unwrap().ino(), original_ino);
    assert_eq!(read(&stage, slot), "original + late save");
    assert_eq!(read(path, "src/main"), "topic contents");
    assert_eq!(
        Repository::switch_branch(path, &"topic".parse().unwrap(), key).unwrap(),
        Some(receipt)
    );
    assert!(ok(path, &switch).contains("Already on topic"));
    refuse(
        path,
        &["--experimental", "history", "undo"],
        "undo does not change branch",
    );
    ok(path, &["--experimental", "branch", "switch", "main"]);
    assert_eq!(read(path, "src/main"), "original");
    assert_eq!(read(path, "src/delete"), "obsolete");
    assert!(!src.join("added").exists());
    assert_eq!(read(path, "notes"), "uncommitted unrelated edit");
    assert_eq!(read(&stage, slot), "original + late save");
}

#[test]
fn checks_unchanged_retained_files_before_any_live_effects() {
    let p = Project::new();
    p.detach_topic();
    let path = &p.primary;
    let repo = Repository::open(path).unwrap();
    let (before, engine) = repo.load().unwrap();
    let Entry::File { blob, .. } = engine.read(before.root, &[b"notes".to_vec()]).unwrap() else {
        panic!("expected notes blob");
    };
    let db = rusqlite::Connection::open(path.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
            [blob.to_bytes().unwrap().as_slice()]
        )
        .unwrap(),
        1
    );
    drop(db);
    refuse(
        path,
        &["--experimental", "branch", "switch", "topic"],
        "object hash mismatch",
    );
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(Repository::pending_switch(path).unwrap(), None);
    assert_eq!(read(path, "src/main"), "original");
    assert_eq!(read(path, "src/delete"), "obsolete");
    assert!(!path.join("src/added").exists());
}

#[test]
fn create_commit_and_return_without_leaving_the_editor_folder() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    ok(&path, &["--experimental", "init"]);
    write(&path, "note", "main text");
    commit(&path, "start", &["note"]);
    ok(&path, &["--experimental", "branch", "new", "main"]);
    let repo = Repository::open(&path).unwrap();
    let main = repo.status().unwrap();
    write(&path, "note", "in-progress editor change");
    let inode = fs::metadata(path.join("note")).unwrap().ino();
    ok(&path, &["--experimental", "branch", "new", "fix"]);
    assert_eq!(fs::metadata(path.join("note")).unwrap().ino(), inode);
    assert_eq!(read(&path, "note"), "in-progress editor change");
    refuse(
        &path,
        &["--experimental", "branch", "new", "main"],
        "already exists",
    );
    commit(&path, "edit", &[]);
    let (fix, attached) = repo.branch_context().unwrap();
    assert_eq!(attached.unwrap().as_str(), "fix");
    assert_eq!(
        repo.revision(fix.revision.unwrap()).unwrap().parents,
        vec![main.revision.unwrap()]
    );
    ok(&path, &["--experimental", "branch", "switch", "main"]);
    assert_eq!(repo.status().unwrap().revision, main.revision);
    assert_eq!(read(&path, "note"), "main text");
    ok(&path, &["--experimental", "branch", "switch", "fix"]);
    assert_eq!(repo.status().unwrap().revision, fix.revision);
    assert_eq!(read(&path, "note"), "in-progress editor change");
}

#[test]
fn detach_rename_merge_and_delete_preserve_the_editor_and_history() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    ok(&path, &["--experimental", "init"]);
    write(&path, "base", "original");
    commit(&path, "base", &["base"]);
    ok(&path, &["--experimental", "branch", "new", "main"]);
    ok(&path, &["--experimental", "branch", "new", "topic"]);
    write(&path, "payload", "topic content");
    commit(&path, "topic", &["payload"]);
    let mut repo = Repository::open(&path).unwrap();
    let topic = repo.status().unwrap().revision.unwrap();
    refuse(
        &path,
        &["--experimental", "branch", "rename", "topic", "feature"],
        "branch is attached",
    );
    let switched = ok(&path, &["--experimental", "branch", "switch", "main"]);
    let switch_key = switched
        .split_whitespace()
        .find_map(|term| term.strip_prefix("request="))
        .unwrap();
    let switch_key = switch_key.trim_matches('"');
    let original_switch = repo.receipt(switch_key).unwrap().unwrap();
    write(&path, "base", "unrelated edit");
    let before = repo.status().unwrap();
    refuse(
        &path,
        &["--experimental", "branch", "delete", "topic"],
        "not in the current branch",
    );
    refuse(
        &path,
        &["--experimental", "branch", "rename", "topic", "main"],
        "already exists",
    );
    let rename = [
        "--experimental",
        "branch",
        "rename",
        "topic",
        "feature",
        "--request-key",
        "rename",
    ];
    let renamed = ok(&path, &rename);
    assert!(renamed.contains(&topic.to_string()));
    assert_eq!(ok(&path, &["branch", "receipt", "rename"]), renamed);
    assert_eq!(ok(&path, &rename), renamed);
    assert_eq!(repo.status().unwrap(), before);
    write(&path, "independent", "main content");
    commit(&path, "independent change", &["independent"]);
    let left = repo.status().unwrap().revision.unwrap();
    ok(
        &path,
        &[
            "--experimental",
            "merge",
            &topic.to_string(),
            "-m",
            "merge topic",
            "--author",
            "Ada",
        ],
    );
    let merged = repo.status().unwrap();
    assert_eq!(
        repo.revision(merged.revision.unwrap()).unwrap().parents,
        [left, topic]
    );

    let delete = [
        "--experimental",
        "branch",
        "delete",
        "feature",
        "--request-key",
        "retire",
    ];
    let retired = ok(&path, &delete);
    assert!(retired.contains(&topic.to_string()));
    assert_eq!(ok(&path, &["branch", "receipt", "retire"]), retired);
    let names = ok(&path, &["branch", "list"]);
    assert!(
        !names.contains("topic") && !names.contains("feature"),
        "{names}"
    );
    assert_eq!(repo.status().unwrap(), merged);
    assert_eq!(read(&path, "payload"), "topic content");
    assert_eq!(read(&path, "base"), "unrelated edit");
    assert_eq!(repo.receipt(switch_key).unwrap(), Some(original_switch));

    // Both names are reusable, but replaying an old removal cannot delete a
    // new branch that has since taken the same name.
    ok(&path, &["--experimental", "branch", "new", "feature"]);
    assert_eq!(ok(&path, &delete), retired);
    assert_eq!(
        repo.branch_context().unwrap().1.unwrap().as_str(),
        "feature"
    );
    refuse(
        &path,
        &[
            "--experimental",
            "branch",
            "delete",
            "main",
            "--request-key",
            "retire",
        ],
        "request key reused",
    );
    let key = "no-uncommitted-label";
    let topic_name = "main".parse().unwrap();
    let denied = avc::repository::BranchNameChange::Rename("blocked".parse().unwrap());
    // An insert failure must leave the branch name and its receipt together.
    let db = rusqlite::Connection::open(path.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER test_deny_name_receipt BEFORE INSERT ON branch_name_changes BEGIN SELECT RAISE(ABORT, 'test name receipt failure'); END").unwrap();
    assert!(
        repo.change_detached_branch_name(&topic_name, denied, key)
            .unwrap_err()
            .to_string()
            .contains("test name receipt failure")
    );
    assert!(repo.branch_name_receipt(key).unwrap().is_none());
    let names = ok(&path, &["branch", "list"]);
    assert!(
        names.contains("main") && !names.contains("blocked"),
        "{names}"
    );
}

#[test]
fn create_detached_at_exact_history_preserves_the_current_editor() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    let editor = path.join("editor");
    fs::create_dir(&editor).unwrap();
    ok(&editor, &["--experimental", "init"]);
    write(&editor, "payload", "initial bytes");
    commit(&editor, "initial", &["payload"]);
    let repo = Repository::open(&editor).unwrap();
    let old = repo.status().unwrap().revision.unwrap().to_string();
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    write(&editor, "payload", "new authored bytes");
    commit(&editor, "advance", &["payload"]);
    write(&editor, "payload", "saved draft");
    ok(&editor, &["--experimental", "capture", "payload"]);
    write(&editor, "payload", "later live bytes");
    let saved = repo.branch_context().unwrap();
    let head = saved.0.revision.unwrap().to_string();
    let inode = fs::metadata(editor.join("payload")).unwrap().ino();
    let create = |name, revision, key| {
        avc(
            &editor,
            &[
                "--experimental",
                "branch",
                "create",
                name,
                revision,
                "--request-key",
                key,
            ],
        )
    };
    let (success, created) = create("base", &old, "create-base");
    assert!(success && created.contains(&old), "{created}");
    assert_eq!(ok(&editor, &["branch", "receipt", "create-base"]), created);
    assert_eq!(repo.branch_context().unwrap(), saved);
    assert_eq!(read(&editor, "payload"), "later live bytes");
    assert_eq!(fs::metadata(editor.join("payload")).unwrap().ino(), inode);
    let (success, message) = create("base", &head, "create-base");
    assert!(
        !success && message.contains("request key reused"),
        "{message}"
    );
    let (success, message) = create("base", &head, "new-key");
    assert!(!success && message.contains("already exists"), "{message}");

    let db = rusqlite::Connection::open(editor.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER test_deny_creation BEFORE INSERT ON branch_name_changes BEGIN SELECT RAISE(ABORT, 'test creation receipt failure'); END").unwrap();
    let (success, message) = create("blocked", &old, "blocked");
    assert!(
        !success && message.contains("test creation receipt failure"),
        "{message}"
    );
    assert_eq!(repo.branch_tip(&"blocked".parse().unwrap()).unwrap(), None);
    assert!(repo.branch_name_receipt("blocked").unwrap().is_none());
    db.execute_batch("DROP TRIGGER test_deny_creation").unwrap();

    std::thread::scope(|scope| {
        let left = scope.spawn(|| create("race", &old, "race-old"));
        let right = scope.spawn(|| create("race", &head, "race-head"));
        let (left, right) = (left.join().unwrap(), right.join().unwrap());
        // Competing opens can fail a durability fence before taking the write
        // lease. Replay the same request after both processes have exited.
        let verify = |result: (bool, String), revision, key| {
            if !result.0 && result.1.contains("WAL durability checkpoint incomplete") {
                create("race", revision, key)
            } else {
                result
            }
        };
        let left = verify(left, &old, "race-old");
        let right = verify(right, &head, "race-head");
        assert_ne!(left.0, right.0, "{left:?} {right:?}");
        let (winner, rejection) = if left.0 { (&old, right) } else { (&head, left) };
        assert!(rejection.1.contains("already exists"), "{rejection:?}");
        assert_eq!(
            repo.branch_tip(&"race".parse().unwrap())
                .unwrap()
                .unwrap()
                .to_string(),
            *winner
        );
    });

    let linked = path.join("linked");
    ok(
        &editor,
        &[
            "--experimental",
            "worktree",
            "add",
            linked.to_str().unwrap(),
            "--branch",
            "base",
        ],
    );
    assert_eq!(read(&linked, "payload"), "initial bytes");
    assert_eq!(
        Repository::open(&linked)
            .unwrap()
            .status()
            .unwrap()
            .revision
            .unwrap()
            .to_string(),
        old
    );
    ok(&linked, &["--experimental", "branch", "detach"]);
    ok(
        &editor,
        &["--experimental", "branch", "rename", "base", "old-base"],
    );
    assert!(create("base", &head, "new-base").0);
    assert_eq!(create("base", &old, "create-base"), (true, created));
    assert_eq!(
        repo.branch_tip(&"base".parse().unwrap()).unwrap(),
        saved.0.revision
    );

    // An intact revision row and map cannot stand in for damaged ancestry.
    let blob = avc::Id::hash(avc::BLOB_KIND, b"initial bytes").unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
            [blob.to_bytes().unwrap().as_slice()]
        )
        .unwrap(),
        1
    );
    let (success, message) = create("damaged", &head, "damaged");
    assert!(!success && message.contains("hash mismatch"), "{message}");
    assert_eq!(repo.branch_tip(&"damaged".parse().unwrap()).unwrap(), None);
    assert_eq!(repo.branch_context().unwrap(), saved);
    assert_eq!(read(&editor, "payload"), "later live bytes");
}

#[test]
fn switching_entry_types_keeps_the_old_inode_and_checks_each_directory() {
    use avc::engine::Edit;
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let editor = temp.path().join("editor");
    let author = temp.path().join("author");
    fs::create_dir(&editor).unwrap();
    ok(&editor, &["--experimental", "init"]);
    write(&editor, "a", "original file");
    symlink("a", editor.join("b")).unwrap();
    fs::create_dir(editor.join("c")).unwrap();
    write(&editor, "c/child", "original child");
    write(&editor, ".gitignore", "scratch\n");
    commit(&editor, "original types", &["a", "b", "c", ".gitignore"]);
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    Repository::add_worktree(&editor, None, &author).unwrap();
    ok(&author, &["--experimental", "branch", "new", "replacement"]);
    let mut sibling = Repository::open(&author).unwrap();
    let (before, mut engine) = sibling.load().unwrap();
    let new_file = Entry::File {
        blob: engine.blob(b"replacement contents".to_vec()).unwrap(),
        executable: false,
    };
    let empty = engine.empty().unwrap();
    let new_dir = engine
        .edit(
            empty,
            &[Edit {
                path: vec![b"child".to_vec()],
                expected: Entry::Absent,
                value: new_file.clone(),
            }],
        )
        .unwrap();
    let new_link = engine.blob(b"a/child".to_vec()).unwrap();
    let edits = [
        (b'a', Entry::Directory(new_dir)),
        (b'b', new_file),
        (b'c', Entry::Symlink(new_link)),
    ]
    .into_iter()
    .map(|(name, value)| {
        let path = vec![vec![name]];
        let expected = engine.read(before.root, &path).unwrap();
        Edit {
            path,
            expected,
            value,
        }
    })
    .collect::<Vec<_>>();
    let root = engine.edit(before.root, &edits).unwrap();
    sibling
        .commit_source(&engine, root, before.generation, "new types")
        .unwrap();
    ok(
        &author,
        &[
            "--experimental",
            "commit",
            "--saved",
            "--author",
            "Ada",
            "-m",
            "new types",
        ],
    );
    ok(&author, &["--experimental", "branch", "detach"]);

    let repo = Repository::open(&editor).unwrap();
    let before = repo.status().unwrap();
    let folder = fs::metadata(&editor).unwrap().ino();
    let mut original = OpenOptions::new()
        .append(true)
        .open(editor.join("a"))
        .unwrap();
    let inode = original.metadata().unwrap().ino();
    let switch = ["--experimental", "branch", "switch", "replacement"];
    write(&editor, "c/scratch", "ignored editor bytes");
    refuse(&editor, &switch, "unexpected entry scratch");
    assert_eq!(repo.status().unwrap(), before);
    assert!(Repository::pending_switch(&editor).unwrap().is_none());
    assert_eq!(read(&editor, "a"), "original file");
    assert_eq!(read(&editor, "c/scratch"), "ignored editor bytes");
    fs::remove_file(editor.join("c/scratch")).unwrap();
    let result = ok(&editor, &switch);
    let key = result
        .split_whitespace()
        .find_map(|word| word.strip_prefix("request="))
        .unwrap();
    assert_eq!(fs::metadata(&editor).unwrap().ino(), folder);
    assert_eq!(read(&editor, "a/child"), "replacement contents");
    assert_eq!(read(&editor, "b"), "replacement contents");
    assert_eq!(
        fs::metadata(editor.join("b")).unwrap().mode() & 0o777,
        0o644
    );
    assert_eq!(
        fs::read_link(editor.join("c")).unwrap(),
        Path::new("a/child")
    );
    let escrow = editor.join(format!(".avc/switch-{key}"));
    original.write_all(b" plus a late save").unwrap();
    assert_eq!(fs::metadata(escrow.join("0")).unwrap().ino(), inode);
    assert_eq!(read(&escrow, "0"), "original file plus a late save");
    assert_eq!(fs::read_link(escrow.join("1")).unwrap(), Path::new("a"));
    assert_eq!(read(&escrow, "2/child"), "original child");
    ok(&editor, &["--experimental", "branch", "switch", "main"]);
    assert_eq!(read(&editor, "a"), "original file");
    assert_eq!(fs::read_link(editor.join("b")).unwrap(), Path::new("a"));
    assert_eq!(read(&editor, "c/child"), "original child");
    assert_eq!(read(&escrow, "0"), "original file plus a late save");

    // The editable slot map is not the authority for recovery.
    write(&escrow, "paths.txt", "0: b\n1: a\n");
    let recovered = editor.canonicalize().unwrap().join("recovered");
    let copy = [
        "--experimental",
        "recover",
        "displaced",
        key,
        "a",
        "--to",
        recovered.to_str().unwrap(),
    ];
    let current = repo.branch_context().unwrap();
    assert!(ok(&editor, &["recover", "workspace"]).contains("No workspace move is pending"));
    ok(&editor, &copy);
    assert_eq!(read(&recovered, "a"), "original file plus a late save");
    assert_eq!(repo.branch_context().unwrap(), current);
    assert_eq!(read(&editor, "a"), "original file");
    assert_eq!(read(&escrow, "0"), "original file plus a late save");
    refuse(&editor, &copy, "exists");
    assert_eq!(read(&recovered, "a"), "original file plus a late save");
    refuse(
        &editor,
        &[
            "--experimental",
            "recover",
            "displaced",
            key,
            "b",
            "--to",
            "bad-type",
        ],
        "original regular file",
    );
    assert!(!editor.join("bad-type").exists());
    std::os::unix::fs::symlink(&recovered, editor.join("recover-link")).unwrap();
    let mut aliased = copy;
    aliased[6] = "recover-link/unsafe-output";
    refuse(&editor, &aliased, "without following symlinks");
    assert!(!recovered.join("unsafe-output").exists());
}

#[test]
fn switching_projects_with_new_directories_and_symlinks_checks_the_whole_delta() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    ok(&path, &["--experimental", "init"]);
    fs::create_dir(path.join("src")).unwrap();
    write(&path, "src/main", "original");
    write(&path, ".gitignore", "scratch\n");
    symlink("src/main", path.join("active")).unwrap();
    commit(&path, "start", &["src/main", "active", ".gitignore"]);
    ok(&path, &["--experimental", "branch", "new", "main"]);
    ok(&path, &["--experimental", "branch", "new", "module"]);
    fs::create_dir_all(path.join("src/module/empty")).unwrap();
    fs::create_dir(path.join("src/module/tools")).unwrap();
    write(&path, "src/module/tools/start", "#!/bin/sh\n");
    fs::set_permissions(
        path.join("src/module/tools/start"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    symlink("tools/start", path.join("src/module/run")).unwrap();
    fs::remove_file(path.join("active")).unwrap();
    symlink("src/module/run", path.join("active")).unwrap();
    ok(
        &path,
        &[
            "--experimental",
            "capture",
            "--recursive",
            "src/module",
            "active",
        ],
    );
    ok(
        &path,
        &[
            "--experimental",
            "commit",
            "--saved",
            "--author",
            "Ada",
            "-m",
            "add module",
        ],
    );
    let repo = Repository::open(&path).unwrap();
    let before = repo.status().unwrap();
    let src_inode = fs::metadata(path.join("src")).unwrap().ino();
    let main = ["--experimental", "branch", "switch", "main"];
    let module = ["--experimental", "branch", "switch", "module"];
    write(
        &path,
        "src/module/empty/scratch",
        "ignored but not disposable",
    );
    refuse(&path, &main, "unexpected entry scratch");
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(Repository::pending_switch(&path).unwrap(), None);
    assert_eq!(
        fs::read_link(path.join("active")).unwrap(),
        Path::new("src/module/run")
    );
    assert_eq!(
        read(&path, "src/module/empty/scratch"),
        "ignored but not disposable"
    );
    fs::remove_file(path.join("src/module/empty/scratch")).unwrap();
    ok(&path, &main);
    assert_eq!(
        fs::read_link(path.join("active")).unwrap(),
        Path::new("src/main")
    );
    assert!(!path.join("src/module").exists());
    fs::create_dir(path.join("src/module")).unwrap();
    refuse(&path, &module, "occupied path src/module");
    assert!(
        fs::read_dir(path.join("src/module"))
            .unwrap()
            .next()
            .is_none()
    );
    fs::remove_dir(path.join("src/module")).unwrap();
    ok(&path, &module);
    assert_eq!(repo.status().unwrap().revision, before.revision);
    assert_eq!(fs::metadata(path.join("src")).unwrap().ino(), src_inode);
    assert_eq!(read(&path, "src/module/tools/start"), "#!/bin/sh\n");
    assert_ne!(
        fs::metadata(path.join("src/module/tools/start"))
            .unwrap()
            .mode()
            & 0o100,
        0
    );
    assert!(
        fs::read_dir(path.join("src/module/empty"))
            .unwrap()
            .next()
            .is_none()
    );
    assert_eq!(
        fs::read_link(path.join("src/module/run")).unwrap(),
        Path::new("tools/start")
    );
    assert_eq!(
        fs::read_link(path.join("active")).unwrap(),
        Path::new("src/module/run")
    );
}

#[test]
fn overlapping_edits_obstacles_and_saved_drafts_never_start_the_switch() {
    let p = Project::new();
    let path = &p.primary;
    p.detach_topic();
    let repo = Repository::open(path).unwrap();
    let selected = repo.status().unwrap();
    let switch = ["--experimental", "branch", "switch", "topic"];
    write(path, "src/main", "overlapping live edit");
    refuse(path, &switch, "local edits");
    assert_eq!(read(path, "src/main"), "overlapping live edit");
    write(path, "src/main", "original");
    write(path, "src/added", "untracked obstacle");
    refuse(path, &switch, "occupied path src/added");
    assert_eq!(read(path, "src/added"), "untracked obstacle");
    fs::remove_file(path.join("src/added")).unwrap();
    fs::remove_file(path.join("src/main")).unwrap();
    std::os::unix::fs::symlink("../notes", path.join("src/main")).unwrap();
    refuse(path, &switch, "local edits");
    assert!(
        fs::symlink_metadata(path.join("src/main"))
            .unwrap()
            .is_symlink()
    );
    fs::remove_file(path.join("src/main")).unwrap();
    write(path, "src/main", "original");
    assert_eq!(repo.status().unwrap(), selected);
    write(path, "notes", "saved draft");
    ok(path, &["--experimental", "capture", "notes"]);
    refuse(path, &switch, "selected-but-uncommitted");
    assert_eq!(read(path, "src/delete"), "obsolete");
    assert_eq!(read(path, "src/main"), "original");
    assert_eq!(repo.status().unwrap().revision, selected.revision);
    assert_eq!(Repository::pending_switch(path).unwrap(), None);
    assert!(fs::read_dir(path.join(".avc")).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .as_encoded_bytes()
            .starts_with(b"switch-")
    }));
}
