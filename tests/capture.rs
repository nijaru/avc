#![cfg(unix)]
use avc::{
    Entry, Object,
    repository::{CaptureScope, Error, Operation, Repository, StatusInspection},
};
use rusqlite::{Connection, OptionalExtension};
use std::{
    fs,
    path::Path,
    process::Command,
    sync::{Arc, Barrier},
};
fn paths(names: &[&str]) -> Vec<Vec<Vec<u8>>> {
    names
        .iter()
        .map(|s| s.split('/').map(|s| s.as_bytes().to_vec()).collect())
        .collect()
}
fn scope(dir: &Path, names: &[&str]) -> CaptureScope {
    CaptureScope::new(dir, paths(names)).unwrap()
}
fn bytes(repo: &Repository, root: avc::Id, name: &str) -> Vec<u8> {
    let engine = repo.load_root(root).unwrap();
    let Entry::File { blob, .. } = engine.read(root, &paths(&[name])[0]).unwrap() else {
        panic!("not file")
    };
    let Object::Blob(bytes) = engine.object(blob).unwrap() else {
        panic!("not blob")
    };
    bytes.clone()
}
fn database(dir: &Path) -> Connection {
    Connection::open(dir.join(".avc/store.sqlite")).unwrap()
}
#[test]
fn status_inspection_keeps_its_selection_when_another_connection_commits() {
    let project = tempfile::tempdir().unwrap();
    let path = project.path();
    let mut repo = Repository::init(path).unwrap();
    fs::write(path.join("note"), b"saved bytes").unwrap();
    let saved = repo
        .capture(&scope(path, &["note"]), 0, "save")
        .unwrap()
        .after;
    let inspection = StatusInspection::open(path).unwrap();
    assert_eq!(inspection.pending_switch(), None);
    assert_eq!(inspection.pending_file_restore(), None);
    let committed = repo
        .commit("Ada", "publish the saved note", saved.generation, "author")
        .unwrap();

    let pinned = inspection.report(None).unwrap();
    assert_eq!(pinned.selected, saved);
    assert_eq!(pinned.saved.len(), 1);
    assert_eq!(pinned.saved[0].path, paths(&["note"])[0]);
    let newest = Repository::inspect_status(path, None).unwrap();
    assert_eq!(newest.selected, committed.after);
    assert!(newest.saved.is_empty());
}

#[test]
fn capture_pins_source_and_scope_retry_never_rereads_files_or_changes_later_selection() {
    let project = tempfile::tempdir().unwrap();
    let input = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(project.path()).unwrap();
    fs::write(input.path().join("a"), b"preview\0\r\n").unwrap();
    fs::write(input.path().join("b"), b"unselected").unwrap();
    let scope = scope(input.path(), &["a"]);
    let receipt = repo.capture(&scope, 0, "observe").unwrap();
    assert_eq!(receipt.after.revision, None);
    assert_eq!(
        receipt.operation,
        Operation::Capture {
            scope: scope.clone()
        }
    );
    assert_eq!(bytes(&repo, receipt.after.root, "a"), b"preview\0\r\n");
    assert!(
        !repo
            .capture_observation("observe")
            .unwrap()
            .unwrap()
            .is_empty()
    );
    fs::write(input.path().join("a"), b"later live edit").unwrap();
    let commit = repo
        .commit("A <a@example.com>", "pinned", 1, "author")
        .unwrap();
    assert_eq!(
        repo.revision(commit.after.revision.unwrap()).unwrap().root,
        receipt.after.root
    );
    assert_eq!(
        fs::read(input.path().join("a")).unwrap(),
        b"later live edit"
    );
    fs::remove_dir_all(input.path()).unwrap();
    let later = repo.status().unwrap();
    assert_eq!(repo.capture(&scope, 0, "observe").unwrap(), receipt);
    assert_eq!(repo.status().unwrap(), later);
    assert!(matches!(
        repo.capture(&scope, 1, "observe"),
        Err(Error::RequestKeyReuse(_))
    ));
    let different = self::scope(input.path(), &["b"]);
    assert!(matches!(
        repo.capture(&different, 0, "observe"),
        Err(Error::RequestKeyReuse(_))
    ));
    assert!(matches!(
        repo.capture(&scope, 0, "author"),
        Err(Error::RequestKeyReuse(_))
    ));
    drop(repo);
    let mut repo = Repository::open(project.path()).unwrap();
    assert_eq!(repo.capture(&scope, 0, "observe").unwrap(), receipt);
}
#[test]
fn recapture_preserves_authored_head_and_unselected_native_bytes() {
    let project = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(project.path()).unwrap();
    fs::write(project.path().join("a"), b"a1").unwrap();
    fs::write(project.path().join("b"), b"b1").unwrap();
    repo.capture(&scope(project.path(), &["a", "b"]), 0, "both")
        .unwrap();
    let authored = repo
        .commit("A <a@example.com>", "initial", 1, "author")
        .unwrap();
    fs::write(project.path().join("a"), b"a2").unwrap();
    fs::write(project.path().join("b"), b"b2 live only").unwrap();
    let capture = repo
        .capture(&scope(project.path(), &["a"]), 2, "one")
        .unwrap();
    assert_eq!(capture.after.revision, authored.after.revision);
    assert_eq!(bytes(&repo, capture.after.root, "a"), b"a2");
    assert_eq!(bytes(&repo, capture.after.root, "b"), b"b1");
    assert_eq!(fs::read(project.path().join("b")).unwrap(), b"b2 live only");
    let commit = repo
        .commit("A <a@example.com>", "one selected file", 3, "next")
        .unwrap();
    assert_eq!(
        repo.revision(commit.after.revision.unwrap())
            .unwrap()
            .parents,
        vec![authored.after.revision.unwrap()]
    );
}
#[test]
fn capture_matches_the_eager_observer_for_reused_and_new_payloads() {
    for whole in [false, true] {
        verify_capture_observation(whole);
    }
}

fn verify_capture_observation(whole: bool) {
    let project = tempfile::tempdir().unwrap();
    let live = tempfile::tempdir().unwrap();
    let directory = live.path().canonicalize().unwrap();
    let mut repo = Repository::init(project.path()).unwrap();
    fs::write(directory.join("known"), b"retained bytes").unwrap();
    fs::write(directory.join("removed"), b"only old bytes").unwrap();
    let base = repo
        .capture(&scope(&directory, &["known", "removed"]), 0, "base")
        .unwrap()
        .after;
    let retained = repo.load_root(base.root).unwrap();
    fs::remove_file(directory.join("removed")).unwrap();
    fs::create_dir(directory.join("new")).unwrap();
    fs::write(directory.join("new/copy"), b"retained bytes").unwrap();
    fs::write(directory.join("new/first"), b"one new body").unwrap();
    fs::write(directory.join("new/second"), b"one new body").unwrap();
    let requested = if whole {
        vec![vec![]]
    } else {
        paths(&["new", "removed"])
    };
    let scope = CaptureScope::recursive_removing_missing(&directory, requested.clone()).unwrap();
    let mut engine = retained;
    let eager = avc::capture::observe(
        &mut engine,
        base.root,
        &directory,
        &requested,
        avc::capture::CaptureMode::RecursiveRemovingMissing,
    )
    .unwrap();
    let capture = repo.capture(&scope, base.generation, "edit").unwrap();
    assert_eq!(capture.after.root, eager.root);
    let witnesses = repo.capture_observation("edit").unwrap().unwrap();
    assert_eq!(
        avc::capture::report(&witnesses).unwrap(),
        avc::capture::report(&eager.witnesses).unwrap(),
    );
    assert_eq!(
        bytes(&repo, capture.after.root, "new/copy"),
        b"retained bytes"
    );
    assert_eq!(
        bytes(&repo, capture.after.root, "new/first"),
        b"one new body"
    );
    assert_eq!(
        bytes(&repo, capture.after.root, "new/second"),
        b"one new body"
    );
    assert!(!directory.join("removed").exists());
}

#[test]
fn scoped_capture_does_not_create_temporary_names_in_the_live_scope() {
    let project = tempfile::tempdir().unwrap();
    let directory = project.path().canonicalize().unwrap();
    Repository::init(&directory).unwrap();
    let subtree = directory.join("src");
    fs::create_dir(&subtree).unwrap();
    fs::write(subtree.join("file"), b"new observed bytes").unwrap();
    let before = fs::metadata(&subtree).unwrap().modified().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_avc"))
        .current_dir(&directory)
        .env("TMPDIR", &subtree)
        .args(["--experimental", "capture", "--recursive", "src"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(fs::metadata(&subtree).unwrap().modified().unwrap(), before);
    let repo = Repository::open(&directory).unwrap();
    assert_eq!(
        bytes(&repo, repo.status().unwrap().root, "src/file"),
        b"new observed bytes"
    );
}

#[test]
fn cli_capture_reuses_only_objects_verified_in_the_current_base() {
    for (damage_bytes, remove, reason) in [
        (b"sibling  ", false, "object hash mismatch"),
        (b"sibling  ", true, "missing retained object"),
        (b"old bytes", false, "object hash mismatch"),
    ] {
        let project = tempfile::tempdir().unwrap();
        let dir = project.path();
        fs::write(dir.join("a"), b"old bytes").unwrap();
        fs::write(dir.join("b"), b"sibling  ").unwrap();
        let mut repo = Repository::init(dir).unwrap();
        repo.capture(&scope(dir, &["a", "b"]), 0, "initial")
            .unwrap();
        fs::write(dir.join("a"), b"new bytes").unwrap();
        drop(repo);

        let run = |generation: &str, key: &str| {
            Command::new(env!("CARGO_BIN_EXE_avc"))
                .arg("--repository")
                .arg(dir)
                .args([
                    "--experimental",
                    "capture",
                    "--expected-generation",
                    generation,
                    "--request-key",
                    key,
                    "a",
                ])
                .output()
                .unwrap()
        };
        let edit = run("1", "edit");
        assert!(edit.status.success(), "{edit:?}");
        let repo = Repository::open(dir).unwrap();
        let before = repo.status().unwrap();
        assert_eq!(before.generation, 2);
        assert_eq!(bytes(&repo, before.root, "a"), b"new bytes");
        assert_eq!(bytes(&repo, before.root, "b"), b"sibling  ");
        drop(repo);

        // Damage either an unedited base sibling or a prior (still retained)
        // blob that will be referenced by the new candidate but not the base.
        let id = Object::Blob(damage_bytes.to_vec())
            .id()
            .unwrap()
            .to_bytes()
            .unwrap();
        let corrupt = Object::Blob(b"bad bytes".to_vec()).encode().unwrap();
        let db = database(dir);
        db.execute_batch("DROP TRIGGER objects_no_update; DROP TRIGGER objects_no_delete")
            .unwrap();
        let changed = if remove {
            db.execute("DELETE FROM objects WHERE id = ?1", [id.as_slice()])
        } else {
            db.execute(
                "UPDATE objects SET payload = ?2 WHERE id = ?1",
                rusqlite::params![id.as_slice(), corrupt],
            )
        };
        assert_eq!(changed.unwrap(), 1);
        let count = || {
            db.query_row("SELECT count(*) FROM objects", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        let objects = count();
        fs::write(dir.join("a"), b"old bytes").unwrap();
        let refused = run("2", "refused");
        assert!(!refused.status.success(), "{refused:?}");
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains(reason),
            "{refused:?}"
        );
        assert_eq!(count(), objects);
        let payload: Option<Vec<u8>> = db
            .query_row(
                "SELECT payload FROM objects WHERE id = ?1",
                [id.as_slice()],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(payload.as_deref(), (!remove).then_some(corrupt.as_slice()));
        let repo = Repository::open(dir).unwrap();
        assert_eq!(repo.status().unwrap(), before);
        assert!(repo.receipt("refused").unwrap().is_none());
        drop(repo);

        fs::remove_file(dir.join("a")).unwrap();
        let retry = run("1", "edit");
        assert!(retry.status.success(), "{retry:?}");
        assert_eq!(retry.stdout, edit.stdout);
        assert_eq!(count(), objects);
    }
}
#[test]
fn cli_capture_rejects_validly_hashed_but_invalid_off_path_map() {
    use avc::Node;

    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    let repo = Repository::init(dir).unwrap();
    let empty = repo.status().unwrap().root;
    drop(repo);
    let db = database(dir);
    let insert = |object: Object| {
        let id = object.id().unwrap();
        let payload = object.encode().unwrap();
        assert_eq!(Object::decode(id, &payload).unwrap(), object);
        db.execute(
            "INSERT INTO objects VALUES (?1, ?2, ?3)",
            rusqlite::params![
                id.to_bytes().unwrap().as_slice(),
                payload.len() as i64,
                payload
            ],
        )
        .unwrap();
        id
    };
    // A one-nibble radix suffix is legal in the codec but not as a complete
    // name at the root of a directory. Both forged rows own existing objects.
    let off_path = insert(Object::Map(Node::Leaf(vec![(
        vec![6],
        Entry::Directory(empty),
    )])));
    let root = insert(Object::Map(Node::Leaf(vec![(
        vec![6, 2],
        Entry::Directory(off_path),
    )])));
    db.execute(
        "UPDATE selection SET root = ?1",
        [root.to_bytes().unwrap().as_slice()],
    )
    .unwrap();

    fs::write(dir.join("a"), b"new file").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_avc"))
        .arg("--repository")
        .arg(dir)
        .args([
            "--experimental",
            "capture",
            "--expected-generation",
            "0",
            "--request-key",
            "bad-base",
            "a",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid complete nibble key"),
        "{out:?}"
    );
    let repo = Repository::open(dir).unwrap();
    let selection = repo.status().unwrap();
    assert_eq!((selection.root, selection.generation), (root, 0));
    assert!(repo.receipt("bad-base").unwrap().is_none());
}
#[test]
fn cancel_capture_restores_source_not_live_files_and_authors_nothing() {
    let project = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(project.path()).unwrap();
    fs::write(project.path().join("a"), b"captured").unwrap();
    fs::write(project.path().join("b"), b"not selected").unwrap();
    let before = repo.status().unwrap();
    let capture = repo
        .capture(&scope(project.path(), &["a"]), 0, "capture")
        .unwrap();
    fs::write(project.path().join("a"), b"later").unwrap();
    let undo = repo.undo("capture", 1, "cancel").unwrap();
    assert_eq!(undo.after.root, before.root);
    assert_eq!(undo.after.revision, None);
    assert!(repo.log(None, 10).unwrap().is_empty());
    assert_eq!(fs::read(project.path().join("a")).unwrap(), b"later");
    assert_eq!(fs::read(project.path().join("b")).unwrap(), b"not selected");
    assert_eq!(bytes(&repo, capture.after.root, "a"), b"captured");
    assert!(repo.capture_observation("capture").unwrap().is_some());
}
#[test]
fn failed_reads_and_rejected_scopes_admit_nothing_and_do_not_infer_deletion() {
    let project = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(project.path()).unwrap();
    fs::write(project.path().join("a"), b"existing").unwrap();
    repo.capture(&scope(project.path(), &["a"]), 0, "first")
        .unwrap();
    let before = repo.status().unwrap();
    let db = database(project.path());
    let counts = || {
        db.query_row("SELECT (SELECT count(*) FROM objects), (SELECT count(*) FROM operations), (SELECT count(*) FROM capture_observations)", [], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?))).unwrap()
    };
    let initial = counts();
    fs::remove_file(project.path().join("a")).unwrap();
    assert!(
        repo.capture(&scope(project.path(), &["a"]), 1, "missing")
            .is_err()
    );
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(counts(), initial);
    assert_eq!(bytes(&repo, before.root, "a"), b"existing");
    assert!(CaptureScope::new(project.path(), paths(&[".avc/store.sqlite"])).is_err());
    assert!(CaptureScope::new(project.path(), paths(&["x/../a"])).is_err());
    assert!(CaptureScope::new(project.path(), paths(&["a", "a"])).is_err());
    assert!(CaptureScope::new(project.path(), vec![]).is_err());
    assert!(
        repo.capture(&scope(project.path(), &["a"]), 0, "stale")
            .is_err()
    );
    assert_eq!(counts(), initial);
}
#[test]
fn receipt_failure_rolls_back_source_objects_and_witnesses_together() {
    let project = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(project.path()).unwrap();
    fs::write(project.path().join("a"), b"new object").unwrap();
    let before = repo.status().unwrap();
    let db = database(project.path());
    db.execute_batch("CREATE TRIGGER deny_capture BEFORE INSERT ON operations WHEN NEW.kind = 'capture' BEGIN SELECT RAISE(ABORT, 'deny capture'); END;").unwrap();
    assert!(
        repo.capture(&scope(project.path(), &["a"]), 0, "blocked")
            .is_err()
    );
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(
        db.query_row::<i64, _, _>("SELECT count(*) FROM objects", [], |r| r.get(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.query_row::<i64, _, _>("SELECT count(*) FROM capture_observations", [], |r| r
            .get(0))
            .unwrap(),
        0
    );
    assert!(repo.receipt("blocked").unwrap().is_none());
    db.execute_batch("DROP TRIGGER deny_capture").unwrap();
    repo.capture(&scope(project.path(), &["a"]), 0, "blocked")
        .unwrap();
}
#[test]
fn witness_inspection_detects_damage_but_receipt_recovery_is_not_a_health_certificate() {
    let project = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(project.path()).unwrap();
    fs::write(project.path().join("a"), b"a").unwrap();
    let scope = scope(project.path(), &["a"]);
    let receipt = repo.capture(&scope, 0, "observe").unwrap();
    let db = database(project.path());
    assert!(
        db.execute("UPDATE capture_observations SET witnesses = X'00'", [])
            .is_err()
    );
    db.execute_batch("DROP TRIGGER capture_observations_no_update; UPDATE capture_observations SET witnesses = X'00';").unwrap();
    assert!(repo.capture_observation("observe").is_err());
    fs::remove_file(project.path().join("a")).unwrap();
    assert_eq!(repo.capture(&scope, 0, "observe").unwrap(), receipt);
}
#[test]
fn concurrent_same_capture_returns_one_original_observation() {
    let project = tempfile::tempdir().unwrap();
    drop(Repository::init(project.path()).unwrap());
    fs::write(project.path().join("a"), b"a").unwrap();
    let barrier = Arc::new(Barrier::new(2));
    // Opening performs its own FULL checkpoint and may legitimately refuse a
    // concurrent busy checkpoint. This race tests capture, not startup; finish
    // fallible setup before either worker can wait at the barrier.
    let repositories = [
        Repository::open(project.path()).unwrap(),
        Repository::open(project.path()).unwrap(),
    ];
    let workers: Vec<_> = repositories
        .into_iter()
        .map(|mut repo| {
            let scope = scope(project.path(), &["a"]);
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                repo.capture(&scope, 0, "same").unwrap()
            })
        })
        .collect();
    let results: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
    assert_eq!(results[0], results[1]);
    let db = database(project.path());
    assert_eq!(
        db.query_row::<i64, _, _>("SELECT count(*) FROM capture_observations", [], |r| r
            .get(0))
            .unwrap(),
        1
    );
}
#[test]
fn emitted_cancel_command_is_executable_and_does_not_author_or_touch_live_files() {
    let project = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .arg("--repository")
            .arg(project.path())
            .args(args)
            .output()
            .unwrap()
    };
    assert!(run(&["--experimental", "init"]).status.success());
    fs::write(project.path().join("a"), b"selected").unwrap();
    let output = run(&[
        "--experimental",
        "capture",
        "--expected-generation",
        "0",
        "--request-key",
        "capture",
        "a",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::write(project.path().join("a"), b"later").unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let command = stdout
        .lines()
        .find_map(|line| line.strip_prefix("Cancel: avc "))
        .expect("actionable cancellation guidance");
    let args: Vec<_> = command
        .split_whitespace()
        .map(|s| match s {
            "CAPTURE_KEY" => "capture",
            "NEW_KEY" => "cancel",
            s => s,
        })
        .collect();
    let output = run(&args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let repo = Repository::open(project.path()).unwrap();
    assert_eq!(repo.status().unwrap().revision, None);
    assert_eq!(
        repo.load_root(repo.status().unwrap().root)
            .unwrap()
            .read(repo.status().unwrap().root, &paths(&["a"])[0])
            .unwrap(),
        Entry::Absent
    );
    assert_eq!(fs::read(project.path().join("a")).unwrap(), b"later");
}
#[test]
fn cli_reports_raw_directory_bytes_without_lossy_scope_substitution() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let project = tempfile::tempdir().unwrap();
    let input = tempfile::tempdir().unwrap();
    let raw = input.path().join(OsStr::from_bytes(b"source-\xc3\xbf"));
    fs::create_dir(&raw).unwrap();
    fs::write(raw.join("a"), b"raw").unwrap();
    drop(Repository::init(project.path()).unwrap());
    let output = Command::new(env!("CARGO_BIN_EXE_avc"))
        .arg("--repository")
        .arg(project.path())
        .args(["--experimental", "capture", "--from"])
        .arg(&raw)
        .args(["--expected-generation", "0", "--request-key", "raw", "a"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("source-\\xc3\\xbf"));
    assert!(!text.contains('\u{fffd}'));
    let repo = Repository::open(project.path()).unwrap();
    let avc::repository::Receipt::Selection(receipt) = repo.receipt("raw").unwrap().unwrap() else {
        panic!("expected selection receipt");
    };
    let Operation::Capture { scope } = receipt.operation else {
        panic!("not capture");
    };
    assert_eq!(
        scope.directory().as_os_str().as_bytes(),
        std::path::absolute(raw).unwrap().as_os_str().as_bytes()
    );
}
#[test]
fn nested_cli_capture_does_not_admit_intermediate_source_roots() {
    use std::collections::BTreeSet;

    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    let repo = Repository::init(dir).unwrap();
    let empty = repo.status().unwrap().root.to_bytes().unwrap().to_vec();
    drop(repo);
    fs::create_dir_all(dir.join("src/nested")).unwrap();
    let path = "src/nested/leaf";
    fs::write(dir.join(path), b"exact\0\xff").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_avc"))
        .arg("--repository")
        .arg(dir)
        .args([
            "--experimental",
            "capture",
            "--expected-generation",
            "0",
            "--request-key",
            "nested",
            path,
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let repo = Repository::open(dir).unwrap();
    let root = repo.status().unwrap().root;
    assert_eq!(bytes(&repo, root, path), b"exact\0\xff");
    let selected = repo.load_root(root).unwrap();
    let expected: BTreeSet<_> = selected
        .objects()
        .map(|(id, _)| id.to_bytes().unwrap().to_vec())
        .chain([empty])
        .collect();
    let db = database(dir);
    let mut query = db.prepare("SELECT id FROM objects").unwrap();
    let actual: BTreeSet<Vec<u8>> = query
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn actual_cli_capture_review_commit_does_not_rescan_and_requires_opt_in() {
    let project = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .arg("--repository")
            .arg(project.path())
            .args(args)
            .output()
            .unwrap()
    };
    assert!(run(&["--experimental", "init"]).status.success());
    fs::write(project.path().join("a"), b"preview").unwrap();
    assert!(
        !run(&[
            "capture",
            "--expected-generation",
            "0",
            "--request-key",
            "capture",
            "a"
        ])
        .status
        .success()
    );
    let capture = run(&["--experimental", "capture", "a"]);
    assert!(
        capture.status.success(),
        "{}",
        String::from_utf8_lossy(&capture.stderr)
    );
    let output = String::from_utf8(capture.stdout).unwrap();
    assert!(output.contains("Captured: a"));
    let key = output
        .lines()
        .find_map(|line| line.strip_prefix("Review: avc diff --text --capture "))
        .unwrap();
    assert!(key.starts_with("local-"));
    fs::write(project.path().join("a"), b"later").unwrap();
    let review = run(&["diff", "--text", "--capture", key]);
    assert!(review.status.success(), "{review:?}");
    let review = String::from_utf8(review.stdout).unwrap();
    assert!(
        review.contains("+preview") && !review.contains("later"),
        "{review}"
    );
    assert!(
        run(&[
            "--experimental",
            "commit",
            "--author",
            "A <a@example.com>",
            "-m",
            "preview",
            "--capture",
            key,
        ])
        .status
        .success()
    );
    let repo = Repository::open(project.path()).unwrap();
    assert_eq!(bytes(&repo, repo.status().unwrap().root, "a"), b"preview");
    assert_eq!(fs::read(project.path().join("a")).unwrap(), b"later");
    assert!(run(&["receipt", key]).status.success());
    assert!(run(&["capture", "--help"]).status.success());
}

#[test]
fn a_closed_output_pipe_does_not_panic_or_discard_a_committed_capture() {
    use std::process::Stdio;

    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    let repo = Repository::init(project).unwrap();
    fs::write(project.join("file"), b"captured without line ending").unwrap();
    let command = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_avc"));
        command.arg("--repository").arg(project).args(args);
        command
    };
    let closed = |args| {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = command(args).stdout(Stdio::from(writer)).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Broken pipe") && !stderr.contains("panicked"),
            "{stderr}"
        );
    };
    let args = [
        "--experimental",
        "capture",
        "file",
        "--expected-generation",
        "0",
        "--request-key",
        "closed-output",
    ];
    closed(&args);
    let committed = repo.captured_source("closed-output").unwrap();
    assert_eq!(repo.status().unwrap(), committed);
    assert_eq!(committed.generation, 1);
    fs::remove_file(project.join("file")).unwrap();
    let replay = command(&args).output().unwrap();
    assert!(replay.status.success(), "{replay:?}");
    assert!(String::from_utf8_lossy(&replay.stdout).contains("request=closed-output"));
    assert_eq!(repo.status().unwrap(), committed);

    // Raw `show` can leave bytes buffered if there is no newline to flush.
    closed(&["show", "file"]);
    assert_eq!(
        command(&["show", "file"]).output().unwrap().stdout,
        b"captured without line ending"
    );
}
