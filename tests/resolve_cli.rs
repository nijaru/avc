#![cfg(unix)]

use avc::{
    Conflict, Entry, Id, Object,
    engine::{Edit, Engine, Limits},
    repository::Repository,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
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

fn success(out: Output) -> Vec<u8> {
    assert!(out.status.success(), "{out:?}");
    out.stdout
}

fn refused(out: Output, message: &str) {
    assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(message),
        "{out:?}"
    );
}

fn edit(engine: &mut Engine, root: Id, name: &str, value: Entry) -> Id {
    let path = vec![name.as_bytes().to_vec()];
    let expected = engine.read(root, &path).unwrap();
    engine
        .edit(
            root,
            &[Edit {
                path,
                expected,
                value,
            }],
        )
        .unwrap()
}

fn file(engine: &mut Engine, root: Id, name: &str, bytes: &[u8], executable: bool) -> Id {
    let blob = engine.blob(bytes.to_vec()).unwrap();
    edit(engine, root, name, Entry::File { blob, executable })
}

fn author(repo: &mut Repository, engine: &Engine, root: Id, key: &str) -> Id {
    let current = repo.status().unwrap();
    let selected = repo
        .commit_source(engine, root, current.generation, &format!("source-{key}"))
        .unwrap();
    repo.commit(
        "Example <example@test.invalid>",
        key,
        selected.after.generation,
        key,
    )
    .unwrap()
    .after
    .revision
    .unwrap()
}

fn resolve(
    repo: &Path,
    path: Option<&str>,
    expected: &str,
    take: &str,
    generation: &str,
    key: &str,
) -> Output {
    let mut args = vec!["--experimental", "source", "resolve"];
    args.extend(path);
    args.extend([
        "--expect",
        expected,
        "--take",
        take,
        "--expected-generation",
        generation,
        "--request-key",
        key,
    ]);
    cli(repo, &args)
}

#[test]
fn reverting_an_overlapping_change_preserves_exact_conflict_terms_and_the_live_file() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path();
    let mut repo = Repository::init(path).unwrap();
    let mut engine = Engine::new();
    let empty = engine.empty().unwrap();
    let base = file(&mut engine, empty, "file", b"before\0", false);
    let base_id = author(&mut repo, &engine, base, "base");
    let regression = file(&mut engine, base, "file", b"introduced\0", false);
    let target = author(&mut repo, &engine, regression, "target");
    let later = file(&mut engine, regression, "file", b"later\0", false);
    author(&mut repo, &engine, later, "later");
    let current = repo.status().unwrap();
    fs::write(path.join("file"), b"unsaved changes").unwrap();

    let revert = |id: Id| {
        cli(
            path,
            &["--experimental", "source", "revert", &id.to_string()],
        )
    };
    refused(revert(base_id), "requires one native parent");
    assert_eq!(repo.status().unwrap(), current);
    success(revert(target));
    let saved = repo.status().unwrap();
    assert_eq!(saved.revision, current.revision);
    assert_eq!(saved.generation, current.generation + 1);
    let engine = repo.load_root(saved.root).unwrap();
    let Entry::Conflict(conflict) = engine.read(saved.root, &[b"file".to_vec()]).unwrap() else {
        panic!("overlapping inverse should retain a typed conflict")
    };
    let id = |bytes: &[u8]| Object::Blob(bytes.to_vec()).id().unwrap().to_string();
    for bytes in [b"before\0".as_slice(), b"introduced\0", b"later\0"] {
        assert_eq!(
            success(cli(path, &["show", "file", "--variant", &id(bytes)])),
            bytes
        );
    }
    refused(revert(target), "selected-but-uncommitted source");
    assert_eq!(repo.status().unwrap(), saved);
    let choice = path.join("chosen");
    fs::write(&choice, b"reconciled\0").unwrap();
    success(cli(
        path,
        &[
            "--experimental",
            "source",
            "resolve",
            "file",
            "--expect",
            &conflict.to_string(),
            "--file",
            choice.to_str().unwrap(),
            "--expected-generation",
            &saved.generation.to_string(),
            "--request-key",
            "resolution",
        ],
    ));
    assert_eq!(success(cli(path, &["show", "file"])), b"reconciled\0");
    assert_eq!(fs::read(path.join("file")).unwrap(), b"unsaved changes");
}

#[test]
fn merge_conflict_can_take_absence_or_exact_directory_then_author_and_restore() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path();
    let mut repo = Repository::init(path).unwrap();
    let mut engine = Engine::new();
    let empty = engine.empty().unwrap();
    let base = file(&mut engine, empty, "slot", b"old file", false);
    let base = file(&mut engine, base, "opaque", b"unmodified", false);
    let left = edit(&mut engine, base, "slot", Entry::Absent);
    let dir = file(&mut engine, empty, "run", b"\x00\xff\r\n", true);
    let target = engine.blob(b"run".to_vec()).unwrap();
    let dir = edit(&mut engine, dir, "link", Entry::Symlink(target));
    let right = edit(&mut engine, base, "slot", Entry::Directory(dir));
    let base_revision = author(&mut repo, &engine, base, "base");
    let left_revision = author(&mut repo, &engine, left, "left");
    repo.select_revision(base_revision, 4, "fork").unwrap();
    let right_revision = author(&mut repo, &engine, right, "right");
    repo.select_revision(left_revision, 7, "onto-left").unwrap();
    drop(repo);

    fs::write(path.join("slot"), b"independent live bytes").unwrap();
    let out = cli(
        path,
        &[
            "--experimental",
            "source",
            "merge",
            &base.to_string(),
            &left.to_string(),
            &right.to_string(),
            "--expected-generation",
            "8",
            "--request-key",
            "compose",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("Unresolved typed source"));
    let preview = String::from_utf8(success(cli(path, &["show", "slot"]))).unwrap();
    let mut lines = preview.lines();
    let conflict = lines.next().unwrap().strip_prefix("Conflict ").unwrap();
    assert_eq!(lines.next(), Some("take=1 +1 absent"));
    assert_eq!(lines.next().unwrap(), format!("take=2 +1 directory {dir}"));
    assert!(lines.next().unwrap().starts_with("-1 file "));
    let repo = Repository::open(path).unwrap();
    let before = repo.status().unwrap();
    drop(repo);
    assert_eq!(before.revision, Some(left_revision));
    assert_eq!(before.generation, 9);

    let wrong = Id::hash(avc::CONFLICT_KIND, b"different witness").unwrap();
    refused(
        resolve(
            path,
            Some("slot"),
            &wrong.to_string(),
            "1",
            "9",
            "stale-witness",
        ),
        "stale witness",
    );
    for choice in ["0", "3"] {
        refused(
            resolve(path, Some("slot"), conflict, choice, "9", "invalid-choice"),
            "listed positive term",
        );
    }
    refused(
        resolve(path, Some("slot"), conflict, "1", "8", "stale-selection"),
        "stale selection",
    );
    let repo = Repository::open(path).unwrap();
    assert_eq!(repo.status().unwrap(), before);
    for key in ["stale-witness", "invalid-choice", "stale-selection"] {
        assert!(repo.receipt(key).unwrap().is_none());
    }
    drop(repo);

    success(resolve(
        path,
        Some("slot"),
        conflict,
        "1",
        "9",
        "delete-by-choice",
    ));
    refused(cli(path, &["show", "slot"]), "path is absent");
    success(cli(
        path,
        &[
            "--experimental",
            "history",
            "undo",
            "delete-by-choice",
            "--expected-generation",
            "10",
            "--request-key",
            "try-directory",
        ],
    ));
    let resolved = success(resolve(path, Some("slot"), conflict, "2", "11", "resolve"));
    assert_eq!(
        resolved,
        success(resolve(path, Some("slot"), conflict, "2", "11", "resolve"))
    );
    refused(
        resolve(path, Some("slot"), conflict, "1", "11", "resolve"),
        "request key reused",
    );
    let repo = Repository::open(path).unwrap();
    let after = repo.status().unwrap();
    assert_eq!(
        (after.root, after.generation, after.revision),
        (right, 12, Some(left_revision))
    );
    drop(repo);
    assert_eq!(success(cli(path, &["show", "slot/run"])), b"\x00\xff\r\n");
    assert_eq!(success(cli(path, &["show", "opaque"])), b"unmodified");
    assert_eq!(
        success(cli(
            path,
            &["show", "--root", &before.root.to_string(), "slot"]
        )),
        preview.as_bytes()
    );

    success(cli(
        path,
        &[
            "--experimental",
            "commit",
            "--merge-parent",
            &right_revision.to_string(),
            "--author",
            "Example <example@test.invalid>",
            "-m",
            "Reviewed merge",
            "--expected-generation",
            "12",
            "--request-key",
            "merged",
        ],
    ));
    let repo = Repository::open(path).unwrap();
    let after = repo.status().unwrap();
    assert_eq!(
        repo.revision(after.revision.unwrap()).unwrap().parents,
        [left_revision, right_revision]
    );
    let dest = path.canonicalize().unwrap().join("restored");
    success(cli(
        path,
        &["--experimental", "restore", "--to", dest.to_str().unwrap()],
    ));
    assert_eq!(fs::read(dest.join("slot/run")).unwrap(), b"\x00\xff\r\n");
    assert_ne!(
        fs::metadata(dest.join("slot/run"))
            .unwrap()
            .permissions()
            .mode()
            & 0o100,
        0
    );
    assert_eq!(
        fs::read_link(dest.join("slot/link")).unwrap(),
        Path::new("run")
    );
    assert_eq!(
        fs::read(path.join("slot")).unwrap(),
        b"independent live bytes"
    );
}

#[test]
fn whole_root_choice_selects_exact_directory_without_skipping_damaged_alternatives() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path();
    let mut repo = Repository::init(path).unwrap();
    let mut engine = Engine::new();
    let base = engine.empty().unwrap();
    let a = file(&mut engine, base, "a", b"left bytes", false);
    let b = file(&mut engine, base, "b", b"right bytes", false);
    let mut terms = [a, b];
    terms.sort_unstable();
    let conflict = Object::Conflict(Conflict {
        region: 1,
        positive: terms
            .iter()
            .map(|&root| (Entry::Directory(root), 1))
            .collect(),
        negative: vec![(Entry::Directory(base), 1)],
    });
    let id = conflict.id().unwrap();
    let graph: Vec<_> = engine
        .objects()
        .map(|(id, object)| (id, object.encode().unwrap()))
        .chain([(id, conflict.encode().unwrap())])
        .collect();
    engine.import(graph, id, Limits::default()).unwrap();
    repo.commit_source(&engine, id, 0, "conflict").unwrap();
    drop(repo);
    let id_arg = id.to_string();
    let preview = String::from_utf8(success(cli(path, &["show"]))).unwrap();
    assert!(preview.contains(&format!("take=1 +1 directory {}", terms[0])));
    let a_choice = if terms[0] == a { "1" } else { "2" };
    success(resolve(path, None, &id_arg, a_choice, "1", "root"));
    let repo = Repository::open(path).unwrap();
    assert_eq!(repo.status().unwrap().root, a);
    drop(repo);

    // Restore the unresolved root, then damage the positive alternative we
    // are NOT taking. Fresh resolution must still verify the full before-root.
    success(cli(
        path,
        &[
            "--experimental",
            "history",
            "undo",
            "root",
            "--expected-generation",
            "2",
            "--request-key",
            "undo",
        ],
    ));
    let bad = Object::Blob(b"right bytes".to_vec()).id().unwrap();
    let db = rusqlite::Connection::open(path.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    db.execute(
        "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
        [bad.to_bytes().unwrap().as_slice()],
    )
    .unwrap();
    refused(
        resolve(path, None, &id_arg, a_choice, "3", "damage"),
        "object hash mismatch",
    );
    let repo = Repository::open(path).unwrap();
    assert_eq!(repo.status().unwrap().root, id);
    assert!(repo.receipt("damage").unwrap().is_none());
    success(cli(path, &["receipt", "root"]));
}
