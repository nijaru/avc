use avc::{Entry, Node, Object, repository::Repository};
use rusqlite::Connection;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn cli(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_avc"))
        .arg("--repository")
        .arg(project)
        .args(args)
        .env("PATH", "")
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(reason), "{stderr}");
}

fn db(project: &Path) -> Connection {
    Connection::open(project.join(".avc/store.sqlite")).unwrap()
}

#[test]
fn backup_copies_committed_wal_and_recovers_refs_receipts_and_identity_without_source() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    fs::create_dir(&project).unwrap();
    ok(cli(&project, &["--experimental", "init"]));
    let file = project.join("file");
    fs::write(&file, b"captured bytes\n").unwrap();
    ok(cli(
        &project,
        &[
            "--experimental",
            "capture",
            "--from",
            project.to_str().unwrap(),
            "--expected-generation",
            "0",
            "--request-key",
            "capture",
            "file",
        ],
    ));
    let mut repo = Repository::open(&project).unwrap();
    let (captured, mut engine) = repo.load().unwrap();
    let capture = repo.receipt("capture").unwrap();
    fs::write(&file, b"unobserved live bytes").unwrap();

    // Hold a reader behind future committed WAL frames. Reopening through the
    // usual write-capable FULL fence could not pass while this reader is pinned.
    let reader = db(&project);
    reader.execute_batch("BEGIN").unwrap();
    let generation = || {
        reader
            .query_row("SELECT generation FROM selection", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(generation(), 1);
    let instance = reader
        .query_row("SELECT instance FROM repository", [], |row| {
            row.get::<_, Vec<u8>>(0)
        })
        .unwrap();
    let commit = repo.commit("Author", "Captured", 1, "commit").unwrap();
    let pin = commit.after.revision.unwrap();
    let name = "saved/main".parse().unwrap();
    let named = repo.set_reference(&name, pin, 0, "pin").unwrap();
    let empty = engine.empty().unwrap();
    let dirty = repo
        .commit_source(&engine, empty, 2, "dirty")
        .unwrap()
        .after;
    assert_ne!(dirty.root, captured.root);
    assert_eq!(generation(), 1);
    assert!(
        fs::metadata(project.join(".avc/store.sqlite-wal"))
            .unwrap()
            .len()
            > 32
    );

    let count = |connection: &Connection| {
        connection
            .query_row("SELECT count(*) FROM objects", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    let latest_count = count(&db(&project));
    assert!(latest_count > count(&reader));
    let audit = ok(cli(&project, &["verify", "--storage"]));
    assert!(audit.contains(&format!("{latest_count} native object records")));
    assert_eq!(repo.status().unwrap(), dirty);
    assert_eq!(generation(), 1);
    assert_eq!(fs::read(&file).unwrap(), b"unobserved live bytes");
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);

    let artifact = temp.path().join("backup %? #.sqlite");
    let report = ok(cli(
        &project,
        &["backup", "create", "--output", artifact.to_str().unwrap()],
    ));
    assert!(report.contains(&format!("root={} generation=3 revision={pin}", dirty.root)));
    assert_eq!(repo.status().unwrap(), dirty);
    assert_eq!(fs::read(&file).unwrap(), b"unobserved live bytes");
    assert_eq!(generation(), 1);
    for name in [
        "backup %? #.sqlite-wal",
        "backup %? #.sqlite-shm",
        "backup %? #.sqlite-journal",
    ] {
        assert!(!temp.path().join(name).exists());
    }
    drop(reader);
    drop(repo);
    // Recovery must not be able to rely on the original database or filesystem.
    fs::remove_dir_all(&project).unwrap();
    let restored = temp.path().join("restored");
    let restore = [
        "backup",
        "restore",
        "--input",
        artifact.to_str().unwrap(),
        "--to",
        restored.to_str().unwrap(),
    ];
    refused(cli(&project, &restore), "require --experimental");
    assert!(!restored.exists());
    let before = fs::read(&artifact).unwrap();
    assert_eq!(
        ok(cli(&project, &[&["--experimental"][..], &restore].concat())),
        report
    );
    assert_eq!(fs::read(&artifact).unwrap(), before);
    assert!(!restored.join("file").exists());
    let mut fresh = Repository::open(&restored).unwrap();
    assert_eq!(fresh.status().unwrap(), dirty);
    let restored_instance: Vec<u8> = db(&restored)
        .query_row("SELECT instance FROM repository", [], |row| row.get(0))
        .unwrap();
    assert_eq!(restored_instance, instance);
    assert_eq!(fresh.reference(&name).unwrap(), Some(named.after));
    assert_eq!(fresh.set_reference(&name, pin, 0, "pin").unwrap(), named);
    assert_eq!(
        fresh.commit("Author", "Captured", 1, "commit").unwrap(),
        commit
    );
    assert_eq!(fresh.receipt("capture").unwrap(), capture);

    let files = temp.path().canonicalize().unwrap().join("captured");
    ok(cli(
        &restored,
        &[
            "--experimental",
            "recover",
            "capture",
            "capture",
            "--to",
            files.to_str().unwrap(),
        ],
    ));
    assert_eq!(fs::read(files.join("file")).unwrap(), b"captured bytes\n");
    refused(
        cli(&restored, &[&["--experimental"][..], &restore].concat()),
        "already exists",
    );
    refused(
        cli(
            &restored,
            &["backup", "create", "--output", artifact.to_str().unwrap()],
        ),
        "already exists",
    );
    assert_eq!(fs::read(&artifact).unwrap(), before);
    assert_eq!(fresh.status().unwrap(), dirty);
}

#[test]
fn backup_checks_the_distinct_authored_source_in_context() {
    let scratch = tempfile::tempdir().unwrap();
    let project = scratch.path().join("project");
    fs::create_dir(&project).unwrap();
    let mut repo = Repository::init(&project).unwrap();
    let selected = repo
        .commit("Author", "Empty revision", 0, "head")
        .unwrap()
        .after;
    let mut head = repo.revision(selected.revision.unwrap()).unwrap();
    drop(repo);

    let backup = |output: &Path| {
        cli(
            &project,
            &["backup", "create", "--output", output.to_str().unwrap()],
        )
    };
    let artifact = scratch.path().join("backup");
    ok(backup(&artifact));
    // An odd nibble suffix can be valid in a radix child, not as a
    // complete name in the authored root. All object rows and owning edges
    // will still pass the physical audit. The selected source stays valid.
    let blob = Object::Blob(b"present file".to_vec());
    let root = Object::Map(Node::Leaf(vec![(
        vec![1],
        Entry::File {
            blob: blob.id().unwrap(),
            executable: false,
        },
    )]));
    head.root = root.id().unwrap();
    let head = Object::Revision(head);
    let damage_context = |conn: Connection| {
        for object in [&blob, &root, &head] {
            let id = object.id().unwrap().to_bytes().unwrap();
            let payload = object.encode().unwrap();
            conn.execute(
                "INSERT INTO objects (id, length, payload) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    id.as_slice(),
                    i64::try_from(payload.len()).unwrap(),
                    payload
                ],
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE selection SET revision = ?1 WHERE worktree = 1",
            [head.id().unwrap().to_bytes().unwrap().as_slice()],
        )
        .unwrap();
    };
    damage_context(db(&project));
    ok(cli(&project, &["verify", "--storage"]));
    ok(cli(
        &project,
        &["verify", "--root", &selected.root.to_string()],
    ));
    let refused_output = scratch.path().join("refused");
    refused(backup(&refused_output), "invalid complete nibble key");
    assert!(!refused_output.exists());

    damage_context(Connection::open(&artifact).unwrap());
    let restored = scratch.path().join("restored");
    refused(
        cli(
            &project,
            &[
                "--experimental",
                "backup",
                "restore",
                "--input",
                artifact.to_str().unwrap(),
                "--to",
                restored.to_str().unwrap(),
            ],
        ),
        "invalid complete nibble key",
    );
    assert!(!restored.exists());
}

#[test]
fn raw_db_and_corrupt_copies_refuse_before_installing_or_clobbering() {
    let scratch = tempfile::tempdir().unwrap();
    let project = scratch.path().join("project");
    fs::create_dir(&project).unwrap();
    ok(cli(&project, &["--experimental", "init"]));
    fs::write(project.join("old"), b"historical blob").unwrap();
    ok(cli(
        &project,
        &[
            "--experimental",
            "capture",
            "--from",
            project.to_str().unwrap(),
            "--expected-generation",
            "0",
            "--request-key",
            "old",
            "old",
        ],
    ));
    let mut repo = Repository::open(&project).unwrap();
    let (old, mut engine) = repo.load().unwrap();
    let empty = engine.empty().unwrap();
    repo.commit_source(&engine, empty, old.generation, "discard")
        .unwrap();
    drop(repo);
    let raw = project.join(".avc/store.sqlite");
    let destination = scratch.path().join("restored");
    let restore = |input: &Path| {
        cli(
            &project,
            &[
                "--experimental",
                "backup",
                "restore",
                "--input",
                input.to_str().unwrap(),
                "--to",
                destination.to_str().unwrap(),
            ],
        )
    };
    let raw_bytes = fs::read(&raw).unwrap();
    refused(restore(&raw), "not an AVC backup file");
    assert_eq!(fs::read(&raw).unwrap(), raw_bytes);
    assert!(!project.join(".avc/store.sqlite-shm").exists());
    assert!(!destination.exists());

    let artifact = scratch.path().join("snapshot");
    ok(cli(
        &project,
        &["backup", "create", "--output", artifact.to_str().unwrap()],
    ));
    let malformed = scratch.path().join("malformed");
    fs::copy(&artifact, &malformed).unwrap();
    let historical = Object::Blob(b"historical blob".to_vec())
        .id()
        .unwrap()
        .to_bytes()
        .unwrap();
    let damage = |conn: Connection| {
        conn.execute_batch("DROP TRIGGER objects_no_update")
            .unwrap();
        assert_eq!(
            conn.execute(
                "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
                [historical.as_slice()]
            )
            .unwrap(),
            1
        );
    };
    damage(Connection::open(&malformed).unwrap());
    refused(restore(&malformed), "object hash mismatch");
    assert!(!destination.exists());
    damage(db(&project));
    ok(cli(&project, &["verify"])); // The damaged row isn't in the selected source.
    refused(
        cli(&project, &["verify", "--storage"]),
        "object hash mismatch",
    );
    refused(
        cli(
            &project,
            &["verify", "--storage", "--root", &empty.to_string()],
        ),
        "cannot be used with",
    );
    let refused_output = scratch.path().join("refused");
    refused(
        cli(
            &project,
            &[
                "backup",
                "create",
                "--output",
                refused_output.to_str().unwrap(),
            ],
        ),
        "object hash mismatch",
    );
    assert!(!refused_output.exists());
    assert!(fs::read_dir(scratch.path()).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".avc-stage-")
    }));
    ok(restore(&artifact));
}
