use avc::{
    Conflict, Entry, Id, Object, Revision,
    engine::{Edit, Engine},
    repository::{Error, Repository},
};
use std::collections::BTreeMap;

fn literal(root: Id, head: Id, records: &BTreeMap<Id, Vec<u8>>) -> Vec<u8> {
    let mut out = b"AVCHIS01".to_vec();
    out.extend(root.to_bytes().unwrap());
    out.push(1);
    out.extend(head.to_bytes().unwrap());
    out.extend((records.len() as u64).to_le_bytes());
    for (id, payload) in records {
        out.extend(id.to_bytes().unwrap());
        out.extend((payload.len() as u64).to_le_bytes());
        out.extend(payload);
    }
    out.extend(b"AVCHEND1");
    out.extend(blake3::hash(&out).as_bytes());
    out
}

#[test]
fn native_merge_graph_preserves_parents_and_conflicts_through_transfer_amend_and_undo() {
    let mut engine = Engine::new();
    let empty = engine.empty().unwrap();
    let mut root = |bytes: &[u8]| {
        let blob = engine.blob(bytes.to_vec()).unwrap();
        engine
            .edit(
                empty,
                &[Edit {
                    path: vec![b"f".to_vec()],
                    expected: Entry::Absent,
                    value: Entry::File {
                        blob,
                        executable: false,
                    },
                }],
            )
            .unwrap()
    };
    let left = root(b"left");
    let right = root(b"right");
    let mut records: BTreeMap<_, _> = engine
        .objects()
        .map(|(id, o)| (id, o.encode().unwrap()))
        .collect();
    let mut positive = vec![(Entry::Directory(left), 1), (Entry::Directory(right), 1)];
    positive.sort_by_key(|(e, _)| e.encode().unwrap());
    let conflict = Object::Conflict(Conflict {
        region: 1,
        positive,
        negative: vec![(Entry::Directory(empty), 1)],
    });
    let conflict_id = conflict.id().unwrap();
    records.insert(conflict_id, conflict.encode().unwrap());
    let mut revision = |root, parents, change| {
        let object = Object::Revision(Revision {
            root,
            parents,
            change: [change; 16],
            author: "Independent fixture".into(),
            message: "preserve exact graph".into(),
            time_ns: 0,
            timezone_minutes: 0,
            git_origin: None,
        });
        let id = object.id().unwrap();
        records.insert(id, object.encode().unwrap());
        id
    };
    let first = revision(left, vec![], 1);
    let second = revision(right, vec![], 2);
    let head = revision(conflict_id, vec![first, second], 3);
    let input = literal(left, head, &records);
    let fresh = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(fresh.path()).unwrap();
    let receipt = repo.import_history(input.as_slice(), "restore").unwrap();
    assert_eq!(receipt.after.revision, Some(head));
    assert_eq!(receipt.after.root, left);
    assert_eq!(repo.revision(head).unwrap().parents, vec![first, second]);
    assert_eq!(
        repo.log(None, 20)
            .unwrap()
            .iter()
            .map(|r| r.0)
            .collect::<Vec<_>>(),
        vec![head, first]
    );
    assert!(
        repo.log_path(Some(head), None, false, &[b"f".to_vec()], 10)
            .is_err()
    );
    let loaded = repo.load_root(head).unwrap();
    assert_eq!(loaded.object(conflict_id).unwrap(), &conflict);
    assert!(loaded.object(second).is_ok());
    assert!(loaded.object(empty).is_ok());
    let mut output = Vec::new();
    repo.export_history(&mut output).unwrap();
    assert_eq!(output, input);
    let changed_source = literal(right, head, &records);
    assert!(matches!(
        repo.import_history(changed_source.as_slice(), "restore"),
        Err(Error::RequestKeyReuse(_))
    ));
    let parent_records = repo
        .load_root(first)
        .unwrap()
        .objects()
        .map(|(id, o)| (id, o.encode().unwrap()))
        .collect();
    assert!(matches!(
        repo.import_history(literal(left, first, &parent_records).as_slice(), "restore"),
        Err(Error::RequestKeyReuse(_))
    ));
    assert_eq!(repo.status().unwrap(), receipt.after);
    // Losing a non-first parent is corruption, not a valid first-parent-only backup.
    records.remove(&second);
    let missing = literal(left, head, &records);
    let other = tempfile::tempdir().unwrap();
    let mut refused = Repository::init(other.path()).unwrap();
    assert!(refused.import_history(missing.as_slice(), "bad").is_err());
    assert_eq!(refused.status().unwrap().generation, 0);
    assert!(refused.receipt("bad").unwrap().is_none());
    // Amending an imported merge preserves both ordered parents and ChangeId,
    // without parenting the superseded conflicted tip.
    let amended = repo
        .amend("Author", "resolved selected source", 1, "amend")
        .unwrap();
    let revision = repo.revision(amended.after.revision.unwrap()).unwrap();
    assert_eq!(revision.parents, vec![first, second]);
    assert_eq!(revision.change, [3; 16]);
    assert_eq!(revision.root, left);
    assert_eq!(repo.revision(head).unwrap().root, conflict_id);
    let undo = repo.undo("amend", 2, "undo").unwrap();
    assert_eq!((undo.after.root, undo.after.revision), (left, Some(head)));
    repo.load_root(head).unwrap();
}

#[test]
fn blame_reads_authored_lines_along_the_first_parent_with_no_git() {
    use std::{fs, process::Command};
    let mut engine = Engine::new();
    let empty = engine.empty().unwrap();
    let previous = b"keep\r\nreplace\rtail";
    let merged = b"added\nkeep\r\n\x1breplaced\rtail";
    let previous_blob = engine.blob(previous.to_vec()).unwrap();
    let merged_blob = engine.blob(merged.to_vec()).unwrap();
    let binary_blob = engine.blob(b"binary\0".to_vec()).unwrap();
    let mut root = |blob, executable| {
        engine
            .edit(
                empty,
                &[Edit {
                    path: vec![b"file".to_vec()],
                    expected: Entry::Absent,
                    value: Entry::File { blob, executable },
                }],
            )
            .unwrap()
    };
    let previous_root = root(previous_blob, false);
    let binary_root = root(binary_blob, false);
    let merged_root = root(merged_blob, false);
    let final_root = root(merged_blob, true);
    let mut records: BTreeMap<_, _> = engine
        .objects()
        .map(|(id, object)| (id, object.encode().unwrap()))
        .collect();
    let mut revision = |root, parents, change, author: &str| {
        let object = Object::Revision(Revision {
            root,
            parents,
            change: [change; 16],
            author: author.into(),
            message: "blame fixture".into(),
            time_ns: 0,
            timezone_minutes: 0,
            git_origin: None,
        });
        let id = object.id().unwrap();
        records.insert(id, object.encode().unwrap());
        id
    };
    let birth = revision(empty, vec![], 1, "Root");
    let original = revision(previous_root, vec![birth], 2, "Original");
    let binary = revision(binary_root, vec![birth], 3, "Binary");
    let second = revision(merged_root, vec![binary], 4, "Second parent");
    let merge = revision(merged_root, vec![original, second], 5, "Merger");
    let tip = revision(final_root, vec![merge], 6, "Mode only");
    let temp = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(temp.path()).unwrap();
    repo.import_history(literal(final_root, tip, &records).as_slice(), "seed")
        .unwrap();
    repo.commit_source(
        &engine,
        empty,
        repo.status().unwrap().generation,
        "saved-removal",
    )
    .unwrap();
    let selection = repo.status().unwrap();
    fs::write(temp.path().join("file"), b"different live bytes").unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(temp.path())
            .env("PATH", "")
            .args(["blame", "file"])
            .args(args)
            .output()
            .unwrap()
    };
    let out = cli(&[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!(
            concat!(
                "1\t{0}:1\t\"Merger\"\t\"added\\n\"\n",
                "2\t{1}:1\t\"Original\"\t\"keep\\r\\n\"\n",
                "3\t{0}:3\t\"Merger\"\t\"\\u{{1b}}replaced\\r\"\n",
                "4\t{1}:3\t\"Original\"\t\"tail\"\n",
            ),
            merge, original
        )
    );
    let explicit = cli(&["--revision", &original.to_string()]);
    assert!(explicit.status.success(), "{explicit:?}");
    assert!(
        String::from_utf8(explicit.stdout)
            .unwrap()
            .contains(&format!("2\t{original}:2"))
    );
    let refuse = |out: std::process::Output, diagnostic| {
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(diagnostic),
            "{out:?}"
        );
    };
    refuse(
        cli(&["--revision", &second.to_string()]),
        "binary or non-UTF-8",
    );
    assert_eq!(repo.status().unwrap(), selection);
    assert_eq!(
        fs::read(temp.path().join("file")).unwrap(),
        b"different live bytes"
    );
    // The second parent's binary blob was irrelevant in the successful run,
    // but even a single damaged byte on the first-parent route is fatal.
    let db = rusqlite::Connection::open(temp.path().join(".avc/store.sqlite")).unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    db.execute(
        "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
        [previous_blob.to_bytes().unwrap().as_slice()],
    )
    .unwrap();
    refuse(cli(&[]), "object hash mismatch");
}

#[test]
fn path_log_filters_exact_bindings_without_reading_file_payloads() {
    use std::{fs, process::Command};
    let mut engine = Engine::new();
    let empty = engine.empty().unwrap();
    let blob = engine.blob(b"same file bytes".to_vec()).unwrap();
    let mut dir = |executable| {
        engine
            .edit(
                empty,
                &[Edit {
                    path: vec![b"file".to_vec()],
                    expected: Entry::Absent,
                    value: Entry::File { blob, executable },
                }],
            )
            .unwrap()
    };
    let ordinary = dir(false);
    let executable = dir(true);
    let mut root = |entry, unrelated| {
        let mut edits = vec![Edit {
            path: vec![b"dir".to_vec()],
            expected: Entry::Absent,
            value: entry,
        }];
        if unrelated {
            edits.push(Edit {
                path: vec![b"note".to_vec()],
                expected: Entry::Absent,
                value: Entry::File {
                    blob,
                    executable: false,
                },
            });
        }
        engine.edit(empty, &edits).unwrap()
    };
    let a = root(Entry::Directory(ordinary), false);
    let b = root(Entry::Directory(ordinary), true);
    let c = root(Entry::Directory(executable), false);
    let d = root(
        Entry::File {
            blob,
            executable: false,
        },
        false,
    );
    let e = root(
        Entry::File {
            blob,
            executable: false,
        },
        true,
    );
    let mut records: BTreeMap<_, _> = engine
        .objects()
        .map(|(id, o)| (id, o.encode().unwrap()))
        .collect();
    let mut revision = |root, parents, change| {
        let obj = Object::Revision(Revision {
            root,
            parents,
            change: [change; 16],
            author: "Ada".into(),
            message: "path fixture".into(),
            time_ns: 0,
            timezone_minutes: 0,
            git_origin: None,
        });
        let id = obj.id().unwrap();
        records.insert(id, obj.encode().unwrap());
        id
    };
    let base = revision(a, vec![], 1);
    let note = revision(b, vec![base], 2);
    let mode = revision(c, vec![base], 3);
    let merge = revision(c, vec![note, mode], 4);
    let removal = revision(d, vec![merge], 5);
    let tip = revision(e, vec![removal], 6);
    records.remove(&empty);
    let temp = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(temp.path()).unwrap();
    repo.import_history(literal(e, tip, &records).as_slice(), "seed")
        .unwrap();
    let selection = repo.status().unwrap();
    fs::write(temp.path().join("dir"), b"live file, not the authored path").unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(temp.path())
            .env("PATH", "")
            .args(["log", "--path", "dir/file"])
            .args(args)
            .output()
            .unwrap()
    };
    let ids = |args: &[&str]| -> Vec<Id> {
        let result = cli(args);
        assert!(result.status.success(), "{result:?}");
        String::from_utf8(result.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| {
                line.strip_prefix("Revision: ")
                    .map(|id| id.parse().unwrap())
            })
            .collect()
    };
    assert_eq!(ids(&[]), [removal, merge, base]);
    assert_eq!(ids(&["--limit", "1"]), [removal]);
    assert_eq!(ids(&["--all-parents"]), [removal, merge, mode, base]);
    assert_eq!(ids(&["--exclude", &mode.to_string()]), [removal, merge]);
    assert_eq!(
        ids(&["--exclude", &note.to_string()]),
        [removal, merge, mode]
    );
    assert_eq!(repo.status().unwrap(), selection);
    assert_eq!(
        fs::read(temp.path().join("dir")).unwrap(),
        b"live file, not the authored path"
    );
    let db = rusqlite::Connection::open(temp.path().join(".avc/store.sqlite")).unwrap();
    db.execute_batch("DROP TRIGGER objects_no_delete").unwrap();
    let remove = |id: Id| {
        assert_eq!(
            db.execute(
                "DELETE FROM objects WHERE id = ?1",
                [id.to_bytes().unwrap().as_slice()]
            )
            .unwrap(),
            1
        )
    };
    remove(blob);
    assert!(repo.verify(tip).is_err());
    assert_eq!(ids(&[]), [removal, merge, base]);
    remove(ordinary);
    let broken = cli(&[]);
    assert!(
        !broken.status.success() && broken.stdout.is_empty(),
        "{broken:?}"
    );
    assert!(String::from_utf8_lossy(&broken.stderr).contains(&ordinary.to_string()));
}

#[test]
fn log_reviews_incoming_and_local_tips_without_selecting_or_following_git() {
    use avc::repository::BranchAction;
    use std::{fs, process::Command};

    let mut engine = Engine::new();
    let root = engine.empty().unwrap();
    let mut records: BTreeMap<_, _> = engine
        .objects()
        .map(|(id, object)| (id, object.encode().unwrap()))
        .collect();
    let mut revision = |change, parents| {
        let object = Object::Revision(Revision {
            root,
            parents,
            change: [change; 16],
            author: "Reviewer".into(),
            message: "native metadata".into(),
            // Deliberately give the oldest revisions the latest timestamps.
            time_ns: 6 - i64::from(change),
            timezone_minutes: 0,
            git_origin: None,
        });
        let id = object.id().unwrap();
        records.insert(id, object.encode().unwrap());
        id
    };
    let base = revision(1, vec![]);
    let left = revision(2, vec![base]);
    let right = revision(3, vec![base]);
    let merge = revision(4, vec![left, right]);
    // The first parent is also reachable through the second. A first-discovery
    // or distance sort can put it before one of its descendants.
    let tip = revision(5, vec![left, merge]);
    let project = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(project.path()).unwrap();
    repo.import_history(literal(root, tip, &records).as_slice(), "history")
        .unwrap();
    repo.set_reference(&"review".parse().unwrap(), tip, 0, "incoming")
        .unwrap();
    let selected = repo.select_revision(left, 1, "local-head").unwrap().after;
    let local = repo
        .change_branch(
            BranchAction::New,
            &"review".parse().unwrap(),
            selected.generation,
            "local-name",
        )
        .unwrap()
        .after;
    fs::write(project.path().join("note"), b"unsaved to history").unwrap();
    let log = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(project.path())
            .env("PATH", "")
            .arg("log")
            .args(args)
            .output()
            .unwrap()
    };
    let ids = |args: &[&str]| -> Vec<Id> {
        let result = log(args);
        assert!(result.status.success(), "{result:?}");
        String::from_utf8(result.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| {
                line.strip_prefix("Revision: ")
                    .map(|id| id.parse().unwrap())
            })
            .collect()
    };
    assert_eq!(ids(&["--branch", "review"]), [left, base]);
    assert_eq!(ids(&["--ref", "review"]), [tip, left, base]);
    assert_eq!(
        ids(&["--ref", "review", "--all-parents"]),
        [tip, merge, left, right, base]
    );
    assert_eq!(
        ids(&["--ref", "review", "--exclude", &left.to_string()]),
        [tip, merge, right]
    );
    assert_eq!(ids(&["--ref", "review", "--exclude", &tip.to_string()]), []);
    assert_eq!(
        ids(&[
            "--revision",
            &tip.to_string(),
            "--all-parents",
            "--limit",
            "2"
        ]),
        [tip, merge]
    );
    for args in [
        &["--ref", "absent"][..],
        &["--branch", "review", "--ref", "review"],
    ] {
        let result = log(args);
        assert!(!result.status.success(), "{result:?}");
        assert!(result.stdout.is_empty());
    }
    assert_eq!(repo.status().unwrap(), local);
    assert_eq!(
        fs::read(project.path().join("note")).unwrap(),
        b"unsaved to history"
    );

    // A missing second-parent record anywhere in the reviewed range is not
    // hidden by the display limit. First-parent log still reports its own path.
    let db = rusqlite::Connection::open(project.path().join(".avc/store.sqlite")).unwrap();
    db.execute_batch("DROP TRIGGER objects_no_delete").unwrap();
    db.execute(
        "DELETE FROM objects WHERE id = ?1",
        [right.to_bytes().unwrap().as_slice()],
    )
    .unwrap();
    let broken = log(&["--ref", "review", "--all-parents", "--limit", "1"]);
    assert!(!broken.status.success(), "{broken:?}");
    assert!(broken.stdout.is_empty());
    assert!(String::from_utf8_lossy(&broken.stderr).contains(&right.to_string()));
    let broken_exclude = log(&["--branch", "review", "--exclude", &merge.to_string()]);
    assert!(!broken_exclude.status.success(), "{broken_exclude:?}");
    assert!(broken_exclude.stdout.is_empty());
    assert_eq!(ids(&["--ref", "review"]), [tip, left, base]);
}
