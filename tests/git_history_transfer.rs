//! Independent portable-origin wire construction and stock-Git/actual-CLI oracles.
use avc::{
    Entry, Id, Object, Revision,
    engine::Edit,
    git::GitOid,
    repository::{Error, FileReplacement, Repository},
};
use rusqlite::{Connection, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Barrier},
};

fn git(dir: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}
fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap().trim().to_owned()
}
fn hash(dir: &Path, kind: &str, bytes: &[u8]) -> String {
    text(git(
        dir,
        &["hash-object", "-w", "-t", kind, "--stdin"],
        bytes,
    ))
}
fn bare(parent: &Path, name: &str) -> PathBuf {
    let path = parent.join(name);
    git(parent, &["init", "--bare", path.to_str().unwrap()], b"");
    path
}
fn objects(dir: &Path) -> BTreeSet<String> {
    text(git(
        dir,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
        b"",
    ))
    .lines()
    .map(str::to_owned)
    .collect()
}
fn cli(project: &Path, args: &[&str], path: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_avc"));
    command
        .arg("--repository")
        .arg(project)
        .args(args)
        .env_remove("AVC_AUTHOR");
    if let Some(path) = path {
        command.env("PATH", path);
    }
    command.output().unwrap()
}
fn success(output: Output) -> Vec<u8> {
    assert!(output.status.success(), "{output:?}");
    output.stdout
}
fn put(repo: &mut Repository, key: &str, bytes: &[u8]) {
    let (selected, mut engine) = repo.load().unwrap();
    let path = vec![b"native".to_vec()];
    let expected = engine.read(selected.root, &path).unwrap();
    let blob = engine.blob(bytes.to_vec()).unwrap();
    let root = engine
        .edit(
            selected.root,
            &[Edit {
                path,
                expected,
                value: Entry::File {
                    blob,
                    executable: false,
                },
            }],
        )
        .unwrap();
    repo.commit_source(&engine, root, selected.generation, key)
        .unwrap();
}
fn author(repo: &mut Repository, key: &str) -> Id {
    repo.commit(
        "Native <native@example.test>",
        key,
        repo.status().unwrap().generation,
        key,
    )
    .unwrap()
    .after
    .revision
    .unwrap()
}
struct Fixture {
    temp: tempfile::TempDir,
    git: PathBuf,
    native: PathBuf,
    repo: Repository,
    anchor: Id,
    head: Id,
    oid: GitOid,
    raw: Vec<u8>,
    tree: String,
    frontier: String,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let git_dir = bare(temp.path(), "original.git");
        let mut listing = Vec::new();
        for (mode, name, bytes) in [
            ("100644", "binary", &[0, 255, 13, 10][..]),
            ("100755", "run", &b"#!/bin/sh\nexit 0\n"[..]),
            ("120000", "link", &b"binary"[..]),
        ] {
            let oid = hash(&git_dir, "blob", bytes);
            listing.extend(format!("{mode} blob {oid}\t{name}\0").as_bytes());
        }
        let blob = hash(&git_dir, "blob", b"nested\0payload");
        let subtree = text(git(
            &git_dir,
            &["mktree", "-z"],
            format!("100644 blob {blob}\tfile\0").as_bytes(),
        ));
        listing.extend(format!("040000 tree {subtree}\tdir\0").as_bytes());
        let tree = text(git(&git_dir, &["mktree", "-z"], &listing));
        // A valid foreign parent identity, deliberately never materialized.
        let frontier = "1111111111111111111111111111111111111111".to_owned();
        let raw = format!("tree {tree}\nparent {frontier}\nauthor Original <author@example.test> 1700000000 -0230\ncommitter Collector <collector@example.test> 1700000001 +0545\nx-opaque retained\n continuation\nencoding UTF-8\n\nExact λ\n\nno terminal newline").into_bytes();
        let oid = hash(&git_dir, "commit", &raw).parse().unwrap();
        let native = temp.path().join("original-native");
        fs::create_dir(&native).unwrap();
        fs::write(native.join("live"), b"untouched original").unwrap();
        let mut repo = Repository::init(&native).unwrap();
        let anchor = repo
            .import_git(&git_dir, oid, "foreign")
            .unwrap()
            .after
            .revision
            .unwrap();
        put(&mut repo, "child-source", b"authored\0child");
        let head = author(&mut repo, "child");
        put(&mut repo, "dirty-source", b"dirty selected bytes\r\n");
        Self {
            temp,
            git: git_dir,
            native,
            repo,
            anchor,
            head,
            oid,
            raw,
            tree,
            frontier,
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn native_peers_preserve_git_evidence_without_running_git() {
    let mut f = Fixture::new();
    let holder = f.temp.path().join("holder");
    let clone = f.temp.path().join("clone");
    fs::create_dir(&holder).unwrap();
    let peer = Repository::init(&holder).unwrap();
    let main = "main".parse().unwrap();
    let holder_path = holder.to_str().unwrap();
    let head = f.head.to_string();
    let push = [
        "--experimental",
        "push",
        holder_path,
        "--revision",
        &head,
        "--expect",
        "absent",
        "--request-key",
        "send-exact-origin",
    ];
    success(cli(&f.native, &push, Some(Path::new(""))));
    let before = peer.reference(&main).unwrap().unwrap();
    assert_eq!(before.revision, f.head);
    assert_eq!(
        peer.git_origin(f.anchor).unwrap().unwrap().raw_commit,
        f.raw
    );
    let out = Command::new(env!("CARGO_BIN_EXE_avc"))
        .args(["--experimental", "clone"])
        .arg(&holder)
        .arg(&clone)
        .env("PATH", "")
        .output()
        .unwrap();
    success(out);
    assert_eq!(fs::read(clone.join("native")).unwrap(), b"authored\0child");
    assert!(!clone.join("live").exists());
    let copied = Repository::open(&clone).unwrap();
    assert_eq!(copied.status().unwrap().revision, Some(f.head));
    assert_eq!(
        copied.git_origin(f.anchor).unwrap(),
        f.repo.git_origin(f.anchor).unwrap()
    );

    // The valid input can reconcile a historical acknowledgement, but a new
    // publication must not mint a receipt over damaged retained evidence.
    let db = Connection::open(holder.join(".avc/store.sqlite")).unwrap();
    db.execute_batch(
        "DROP TRIGGER git_origins_no_update; UPDATE git_origins SET checksum = zeroblob(32);",
    )
    .unwrap();
    success(cli(&f.native, &push, Some(Path::new(""))));
    let later = author(&mut f.repo, "later").to_string();
    let lease = format!("1:{head}");
    let refused = cli(
        &f.native,
        &[
            "--experimental",
            "push",
            holder_path,
            "--revision",
            &later,
            "--expect",
            &lease,
            "--request-key",
            "must-not-publish",
        ],
        Some(Path::new("")),
    );
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("Git origin checksum"),
        "{refused:?}"
    );
    assert_eq!(peer.reference(&main).unwrap(), Some(before));
    assert!(peer.receipt("must-not-publish").unwrap().is_none());
    assert!(peer.revision(later.parse().unwrap()).is_err());
    assert!(peer.status().unwrap().revision.is_none());
}

#[derive(Clone)]
struct Claim {
    revision: Id,
    oid: GitOid,
    raw: Vec<u8>,
}
type Records = BTreeMap<Id, Vec<u8>>;
fn origin_records(repo: &Repository, root: Id, head: Option<Id>) -> Records {
    let mut records = BTreeMap::new();
    for root in std::iter::once(root).chain(head) {
        for (id, object) in repo.load_root(root).unwrap().objects() {
            records.insert(id, object.encode().unwrap());
        }
    }
    records
}
// Literal wire grammar: deliberately independent of the production writer.
fn literal(root: Id, head: Option<Id>, records: &Records, claims: Option<&[Claim]>) -> Vec<u8> {
    let mut out = if claims.is_some() {
        b"AVCHIS03".to_vec()
    } else {
        b"AVCHIS01".to_vec()
    };
    out.extend(root.to_bytes().unwrap());
    out.push(u8::from(head.is_some()));
    if let Some(head) = head {
        out.extend(head.to_bytes().unwrap());
    }
    out.extend((records.len() as u64).to_le_bytes());
    for (id, payload) in records {
        out.extend(id.to_bytes().unwrap());
        out.extend((payload.len() as u64).to_le_bytes());
        out.extend(payload);
    }
    if let Some(claims) = claims {
        out.extend((claims.len() as u64).to_le_bytes());
        for claim in claims {
            out.extend(claim.revision.to_bytes().unwrap());
            out.extend(claim.oid.to_bytes());
            out.extend((claim.raw.len() as u64).to_le_bytes());
            out.extend(&claim.raw);
        }
        out.extend(b"AVCHEND3");
    } else {
        out.extend(b"AVCHEND1");
    }
    out.extend(blake3::hash(&out).as_bytes());
    out
}

fn literal_source(root: Id, records: &Records) -> Vec<u8> {
    let mut out = b"AVCEXP01".to_vec();
    out.extend(root.to_bytes().unwrap());
    out.extend((records.len() as u64).to_le_bytes());
    for (id, payload) in records {
        out.extend(id.to_bytes().unwrap());
        out.extend((payload.len() as u64).to_le_bytes());
        out.extend(payload);
    }
    out.extend(b"AVCEND01");
    out.extend(blake3::hash(&out).as_bytes());
    out
}
fn fixture_claim(f: &Fixture) -> Claim {
    Claim {
        revision: f.anchor,
        oid: f.oid,
        raw: f.raw.clone(),
    }
}
fn fixture_wire(f: &Fixture) -> Vec<u8> {
    let selected = f.repo.status().unwrap();
    literal(
        selected.root,
        selected.revision,
        &origin_records(&f.repo, selected.root, selected.revision),
        Some(&[fixture_claim(f)]),
    )
}
fn db(project: &Path) -> Connection {
    Connection::open(project.join(".avc/store.sqlite")).unwrap()
}
// Read through SQLite connections, including during deliberate SQL-level damage.
fn durable_rows(connection: &Connection) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
    [
        "objects",
        "git_origins",
        "git_exports",
        "selection",
        "operations",
    ]
    .into_iter()
    .map(|table| {
        let mut statement = connection
            .prepare(&format!("SELECT * FROM {table} ORDER BY 1"))
            .unwrap();
        let columns = statement.column_count();
        statement
            .query_map([], |row| {
                (0..columns)
                    .map(|i| row.get(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    })
    .collect()
}
fn manifest(claims: &[Claim]) -> Vec<u8> {
    let mut out = b"AVCGOR01".to_vec();
    out.extend((claims.len() as u32).to_le_bytes());
    for claim in claims {
        out.extend(claim.revision.to_bytes().unwrap());
        out.extend(claim.oid.to_bytes());
        out.extend(blake3::hash(&claim.raw).as_bytes());
    }
    let mut hash = blake3::Hasher::new();
    hash.update(b"AVC-HISTORY-ORIGINS\0v1\0");
    hash.update(&out);
    out.extend(hash.finalize().as_bytes());
    out
}

#[test]
fn native_only_and_source_only_keep_literal_v1_bytes_and_empty_origin_scope() {
    let native = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(native.path()).unwrap();
    put(&mut repo, "source", b"native-only");
    author(&mut repo, "native-born");
    let selected = repo.status().unwrap();
    let mut wire = Vec::new();
    repo.export_history(&mut wire).unwrap();
    assert_eq!(
        wire,
        literal(
            selected.root,
            selected.revision,
            &origin_records(&repo, selected.root, selected.revision),
            None
        )
    );
    let fresh = tempfile::tempdir().unwrap();
    let mut restored = Repository::init(fresh.path()).unwrap();
    restored.import_history(wire.as_slice(), "v1").unwrap();
    let connection = db(fresh.path());
    connection
        .execute_batch("DROP TRIGGER operations_no_update")
        .unwrap();
    assert!(
        connection
            .execute(
                "UPDATE operations SET import_origins = NULL WHERE request_key = 'v1'",
                []
            )
            .is_err()
    );
    let scope: Vec<u8> = connection
        .query_row(
            "SELECT import_origins FROM operations WHERE request_key = 'v1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(scope, manifest(&[]));
    let f = Fixture::new();
    let root = f.repo.status().unwrap().root;
    let mut source = Vec::new();
    f.repo.export(root, &mut source).unwrap();
    assert_eq!(
        source,
        literal_source(root, &origin_records(&f.repo, root, None))
    );
    let plain = tempfile::tempdir().unwrap();
    let mut plain_repo = Repository::init(plain.path()).unwrap();
    plain_repo.import(source.as_slice(), "source-only").unwrap();
    let mut again = Vec::new();
    plain_repo.export(root, &mut again).unwrap();
    assert_eq!(source, again);
    assert!(plain_repo.status().unwrap().revision.is_none());
    let connection = db(plain.path());
    assert_eq!(
        connection
            .query_row::<i64, _, _>("SELECT count(*) FROM git_origins", [], |r| r.get(0))
            .unwrap(),
        0
    );
    connection
        .execute_batch("DROP TRIGGER operations_no_update")
        .unwrap();
    assert!(
        connection
            .execute(
                "UPDATE operations SET import_origins = ?1 WHERE request_key = 'source-only'",
                [manifest(&[])]
            )
            .is_err()
    );
    assert!(
        connection
            .query_row::<Option<Vec<u8>>, _, _>(
                "SELECT import_origins FROM operations WHERE request_key = 'source-only'",
                [],
                |r| r.get(0)
            )
            .unwrap()
            .is_none()
    );
}

#[test]
fn complete_origin_scope_recovers_ack_but_cannot_turn_an_anchor_into_an_authored_root() {
    let f = Fixture::new();
    let wire = fixture_wire(&f);
    let selected = f.repo.status().unwrap();
    let records = origin_records(&f.repo, selected.root, selected.revision);
    let v1 = literal(selected.root, selected.revision, &records, None);
    for missing in [false, true] {
        let fresh = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(fresh.path()).unwrap();
        let receipt = repo.import_history(wire.as_slice(), "restore").unwrap();
        let connection = db(fresh.path());
        let scope: Vec<u8> = connection
            .query_row(
                "SELECT import_origins FROM operations WHERE request_key = 'restore'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(scope, manifest(&[fixture_claim(&f)]));
        assert_eq!(scope.len(), 8 + 4 + 86 + 32);
        let retained: Vec<u8> = connection
            .query_row("SELECT raw_commit FROM git_origins", [], |r| r.get(0))
            .unwrap();
        assert_eq!(retained, f.raw);
        put(&mut repo, "later-source", b"later edits");
        author(&mut repo, "later-author");
        let current = repo.status().unwrap();
        connection
            .execute_batch(
                "DROP TRIGGER git_origins_no_update; DROP TRIGGER git_origins_no_delete;",
            )
            .unwrap();
        if missing {
            connection.execute("DELETE FROM git_origins", []).unwrap();
        } else {
            connection
                .execute("UPDATE git_origins SET raw_commit = X'00'", [])
                .unwrap();
        }
        let before = durable_rows(&connection);
        assert_eq!(
            repo.import_history(wire.as_slice(), "restore").unwrap(),
            receipt
        );
        assert_eq!(
            repo.receipt("restore").unwrap(),
            Some(avc::repository::Receipt::Selection(receipt))
        );
        assert_eq!(repo.status().unwrap(), current);
        assert_eq!(durable_rows(&connection), before); // ACK recovery does not repair custody.
        assert!(matches!(
            repo.import_history(v1.as_slice(), "restore"),
            Err(Error::Invalid(message)) if message.contains("missing required Git origin")
        ));
        assert_eq!(durable_rows(&connection), before);
        assert!(repo.git_origin(f.anchor).is_err());
        assert!(repo.git_origins(f.head).is_err());
    }
    // Valid framing/checksum is not enough, even in a fresh independent store.
    let fresh = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(fresh.path()).unwrap();
    let connection = db(fresh.path());
    let before = durable_rows(&connection);
    assert!(matches!(
        repo.import_history(v1.as_slice(), "restore"),
        Err(Error::Invalid(message)) if message.contains("missing required Git origin")
    ));
    assert_eq!(durable_rows(&connection), before);
    assert!(repo.receipt("restore").unwrap().is_none());
    repo.import_history(wire.as_slice(), "restore").unwrap();
    assert_eq!(repo.git_origins(f.head).unwrap()[0].raw_commit, f.raw);
}

#[test]
fn damaged_origin_custody_never_becomes_native_root_or_writes_outputs() {
    let f = Fixture::new();
    let root = f.repo.revision(f.anchor).unwrap().root;
    let input = literal(
        root,
        Some(f.anchor),
        &origin_records(&f.repo, root, Some(f.anchor)),
        Some(&[fixture_claim(&f)]),
    );
    for damage in ["missing raw", "corrupt raw", "manifest bitrot"] {
        let fresh = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(fresh.path()).unwrap();
        repo.import_history(input.as_slice(), "restore").unwrap();
        let connection = db(fresh.path());
        connection.execute_batch("DROP TRIGGER git_origins_no_update; DROP TRIGGER git_origins_no_delete; DROP TRIGGER operations_no_update;").unwrap();
        match damage {
            "missing raw" => {
                connection.execute("DELETE FROM git_origins", []).unwrap();
            }
            "corrupt raw" => {
                connection
                    .execute("UPDATE git_origins SET raw_commit = X'00'", [])
                    .unwrap();
            }
            _ => {
                let mut scope = manifest(&[fixture_claim(&f)]);
                scope[20] ^= 1;
                connection
                    .execute(
                        "UPDATE operations SET import_origins = ?1 WHERE request_key = 'restore'",
                        [scope],
                    )
                    .unwrap();
                assert!(
                    repo.import_history(input.as_slice(), "restore").is_err(),
                    "bitrot must not recover a root/head-only ACK"
                );
            }
        }
        let before = durable_rows(&connection);
        let selected = repo.status().unwrap();
        assert!(repo.git_origin(f.anchor).is_err(), "{damage}");
        assert!(repo.git_origins(f.anchor).is_err(), "{damage}");
        let mut output = Vec::new();
        assert!(repo.export_history(&mut output).is_err(), "{damage}");
        assert!(output.is_empty());
        let history = fresh.path().join("must-not-create.avc");
        assert!(repo.export_history_file(&history).is_err(), "{damage}");
        assert!(!history.exists());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let fork = f.temp.path().join("must-not-fork");
            assert!(
                Repository::fork_to(
                    fresh.path(),
                    avc::repository::ForkPoint::Revision(f.anchor),
                    &fork
                )
                .is_err(),
                "{damage}"
            );
            assert!(!fork.exists());
        }
        let target = bare(fresh.path(), "target.git");
        assert!(repo.export_git(&target, f.anchor).is_err(), "{damage}");
        assert!(objects(&target).is_empty());
        assert!(
            repo.amend(
                "Native <native@example.test>",
                "no",
                selected.generation,
                "amend"
            )
            .is_err(),
            "{damage}"
        );
        assert!(
            repo.rebase(f.anchor, selected.generation, "rebase")
                .is_err(),
            "{damage}"
        );
        assert_eq!(repo.status().unwrap(), selected);
        assert_eq!(durable_rows(&connection), before);
    }
}

#[test]
fn denied_origin_history_receipt_rolls_back_every_admission_and_can_retry() {
    let f = Fixture::new();
    let input = fixture_wire(&f);
    let fresh = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(fresh.path()).unwrap();
    let connection = db(fresh.path());
    let before = durable_rows(&connection);
    connection.execute_batch("CREATE TRIGGER deny_history BEFORE INSERT ON operations WHEN NEW.kind = 'import-history' BEGIN SELECT RAISE(ABORT, 'denied history'); END;").unwrap();
    let error = repo
        .import_history(input.as_slice(), "restore")
        .unwrap_err()
        .to_string();
    assert!(error.contains("denied history"), "{error}");
    assert_eq!(durable_rows(&connection), before);
    assert_eq!(repo.status().unwrap().generation, 0);
    assert!(repo.receipt("restore").unwrap().is_none());
    connection
        .execute_batch("DROP TRIGGER deny_history")
        .unwrap();
    repo.import_history(input.as_slice(), "restore").unwrap();
    assert_eq!(
        repo.git_origin(f.anchor).unwrap().unwrap().raw_commit,
        f.raw
    );
}

#[test]
fn concurrent_origin_history_import_has_one_receipt_or_one_not_empty() {
    let f = Fixture::new();
    let input = fixture_wire(&f);
    for same_key in [false, true] {
        let fresh = tempfile::tempdir().unwrap();
        drop(Repository::init(fresh.path()).unwrap());
        // All connections finish open/setup before either worker can publish.
        let handles = (0..2)
            .map(|_| Repository::open(fresh.path()).unwrap())
            .collect::<Vec<_>>();
        let barrier = Arc::new(Barrier::new(2));
        let workers = handles
            .into_iter()
            .enumerate()
            .map(|(i, mut repo)| {
                let barrier = barrier.clone();
                let input = input.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    repo.import_history(
                        input.as_slice(),
                        if same_key || i == 0 { "one" } else { "two" },
                    )
                })
            })
            .collect::<Vec<_>>();
        let results = workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<Vec<_>>();
        if same_key {
            assert_eq!(results[0].as_ref().unwrap(), results[1].as_ref().unwrap());
        } else {
            assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
            assert!(results.iter().any(|r| matches!(r, Err(Error::NotEmpty))));
        }
        let repo = Repository::open(fresh.path()).unwrap();
        assert_eq!(repo.status().unwrap().generation, 1);
        assert_eq!(repo.git_origins(f.head).unwrap().len(), 1);
        assert_eq!(
            db(fresh.path())
                .query_row::<i64, _, _>("SELECT count(*) FROM operations", [], |r| r.get(0))
                .unwrap(),
            1
        );
    }
}

fn bind_anchor(template: &Revision, oid: GitOid, raw: &[u8]) -> Revision {
    let mut revision = template.clone();
    let mut domain = b"AVC-GIT-ANCHOR\0v1\0".to_vec();
    domain.extend([1, 20]);
    domain.extend(&oid.to_bytes()[1..]);
    revision
        .change
        .copy_from_slice(&blake3::hash(&domain).as_bytes()[..16]);
    revision.git_origin = Some(*blake3::hash(raw).as_bytes());
    revision
}
fn add_revision(records: &mut Records, revision: Revision) -> Id {
    let object = Object::Revision(revision);
    let id = object.id().unwrap();
    records.insert(id, object.encode().unwrap());
    id
}
fn resign(bytes: &mut [u8]) {
    let end = bytes.len() - 32;
    let checksum = blake3::hash(&bytes[..end]);
    bytes[end..].copy_from_slice(checksum.as_bytes());
}

#[test]
fn literal_v3_rejects_malformed_origins_and_source_binding_before_any_admission() {
    let f = Fixture::new();
    let selected = f.repo.status().unwrap();
    let records = origin_records(&f.repo, selected.root, selected.revision);
    let claim = fixture_claim(&f);
    let valid = literal(
        selected.root,
        selected.revision,
        &records,
        Some(std::slice::from_ref(&claim)),
    );
    let v1 = literal(selected.root, selected.revision, &records, None);
    let origin_offset = v1.len() - 40;
    assert_eq!(&valid[8..origin_offset], &v1[8..origin_offset]);
    let mut old_format = valid.clone();
    old_format[..8].copy_from_slice(b"AVCHIS02");
    resign(&mut old_format);
    let mut cases = vec![("old untyped history format", old_format)];
    cases.push((
        "zero origins",
        literal(selected.root, selected.revision, &records, Some(&[])),
    ));
    cases.push((
        "duplicate origins",
        literal(
            selected.root,
            selected.revision,
            &records,
            Some(&[claim.clone(), claim.clone()]),
        ),
    ));
    let mut oversized_count = valid.clone();
    oversized_count[origin_offset..origin_offset + 8].copy_from_slice(&100001u64.to_le_bytes());
    resign(&mut oversized_count);
    cases.push(("overbound count", oversized_count));
    let mut enormous_count = valid.clone();
    enormous_count[origin_offset..origin_offset + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    resign(&mut enormous_count);
    cases.push(("overflow count", enormous_count));
    let mut oversized_raw = valid.clone();
    let raw_len_offset = origin_offset + 8 + 33 + 21;
    oversized_raw[raw_len_offset..raw_len_offset + 8].copy_from_slice(&16777217u64.to_le_bytes());
    resign(&mut oversized_raw);
    cases.push(("overbound raw length", oversized_raw));
    let mut unknown_algorithm = valid.clone();
    unknown_algorithm[origin_offset + 8 + 33] = 2;
    resign(&mut unknown_algorithm);
    cases.push(("unknown OID algorithm", unknown_algorithm));
    let mut invalid_kind = valid.clone();
    invalid_kind[origin_offset + 8] = selected.root.to_bytes().unwrap()[0];
    resign(&mut invalid_kind);
    cases.push(("nonrevision origin ID", invalid_kind));
    let mut wrong_raw = claim.clone();
    wrong_raw.raw.push(b'!');
    cases.push((
        "raw OID mismatch",
        literal(
            selected.root,
            selected.revision,
            &records,
            Some(&[wrong_raw]),
        ),
    ));
    let outside = Claim {
        revision: f.head,
        ..claim.clone()
    };
    let anchor_root = f.repo.revision(f.anchor).unwrap().root;
    let anchor_records = origin_records(&f.repo, anchor_root, Some(f.anchor));
    cases.push((
        "origin outside head ancestry",
        literal(
            anchor_root,
            Some(f.anchor),
            &anchor_records,
            Some(&[outside]),
        ),
    ));
    cases.push((
        "origin with nonzero native parents",
        literal(
            selected.root,
            selected.revision,
            &records,
            Some(&[Claim {
                revision: f.head,
                ..claim.clone()
            }]),
        ),
    ));
    let template = f.repo.revision(f.anchor).unwrap();
    let mut wrong_edge = template.clone();
    wrong_edge.parents = vec![f.head];
    let mut wrong_edge_records = records.clone();
    let wrong_edge_id = add_revision(&mut wrong_edge_records, wrong_edge);
    let mut wrong_edge_claims = [
        claim.clone(),
        Claim {
            revision: wrong_edge_id,
            ..claim.clone()
        },
    ];
    wrong_edge_claims.sort_by_key(|claim| claim.revision);
    cases.push((
        "complete typed continuation with the wrong projected parent",
        literal(
            selected.root,
            Some(wrong_edge_id),
            &wrong_edge_records,
            Some(&wrong_edge_claims),
        ),
    ));
    let mut wrong_digest = template.clone();
    wrong_digest.git_origin.as_mut().unwrap()[0] ^= 1;
    let mut wrong_digest_records = anchor_records.clone();
    wrong_digest_records.remove(&f.anchor);
    let wrong_digest_id = add_revision(&mut wrong_digest_records, wrong_digest);
    cases.push((
        "true Git OID and matching metadata but wrong committed raw digest",
        literal(
            anchor_root,
            Some(wrong_digest_id),
            &wrong_digest_records,
            Some(&[Claim {
                revision: wrong_digest_id,
                ..claim.clone()
            }]),
        ),
    ));
    let mut unbound = template.clone();
    unbound.author = "Different <different@example.test>".into();
    let mut unbound_records = anchor_records.clone();
    unbound_records.remove(&f.anchor);
    let unbound_id = add_revision(&mut unbound_records, unbound);
    cases.push((
        "full anchor metadata mismatch",
        literal(
            anchor_root,
            Some(unbound_id),
            &unbound_records,
            Some(&[Claim {
                revision: unbound_id,
                ..claim.clone()
            }]),
        ),
    ));
    for (name, raw) in [
        (
            "invalid Git metadata with valid raw OID",
            String::from_utf8(f.raw.clone())
                .unwrap()
                .replace("1700000001 +0545", "not-a-time +0545")
                .into_bytes(),
        ),
        (
            "source tree mismatch with valid OID and canonical anchor",
            {
                let empty_tree = text(git(&f.git, &["mktree"], b""));
                String::from_utf8(f.raw.clone())
                    .unwrap()
                    .replace(&f.tree, &empty_tree)
                    .into_bytes()
            },
        ),
    ] {
        // --literally permits the intentionally malformed metadata while stock
        // Git still supplies an independent SHA-1 object-framing oracle.
        let oid = text(git(
            &f.git,
            &[
                "hash-object",
                "--literally",
                "-w",
                "-t",
                "commit",
                "--stdin",
            ],
            &raw,
        ))
        .parse()
        .unwrap();
        let revision = bind_anchor(&template, oid, &raw);
        let mut altered = anchor_records.clone();
        altered.remove(&f.anchor);
        let id = add_revision(&mut altered, revision);
        cases.push((
            name,
            literal(
                anchor_root,
                Some(id),
                &altered,
                Some(&[Claim {
                    revision: id,
                    oid,
                    raw,
                }]),
            ),
        ));
    }
    let mut checksum = valid.clone();
    *checksum.last_mut().unwrap() ^= 1;
    cases.push(("checksum", checksum));
    let mut footer = valid.clone();
    let footer_offset = footer.len() - 40;
    footer[footer_offset + 7] = b'1';
    resign(&mut footer);
    cases.push(("wrong footer", footer));
    cases.push(("truncated checksum", valid[..valid.len() - 1].to_vec()));
    cases.push(("truncated raw", valid[..raw_len_offset + 9].to_vec()));
    let mut trailing = valid.clone();
    trailing.push(0);
    cases.push(("trailing bytes", trailing));
    // Two independently canonical anchors under one native merge isolate order.
    let mut raw2 = f.raw.clone();
    raw2.extend(b" second anchor");
    let oid2 = hash(&f.git, "commit", &raw2).parse().unwrap();
    let mut multi = anchor_records.clone();
    let mut anchor2 = bind_anchor(&template, oid2, &raw2);
    anchor2.message.push_str(" second anchor");
    let id2 = add_revision(&mut multi, anchor2);
    let mut merge = template.clone();
    merge.parents = vec![f.anchor, id2];
    merge.change = [93; 16];
    merge.git_origin = None;
    let merge_id = add_revision(&mut multi, merge);
    let mut claims = vec![
        claim,
        Claim {
            revision: id2,
            oid: oid2,
            raw: raw2,
        },
    ];
    claims.sort_by_key(|c| c.revision);
    let ordered = literal(anchor_root, Some(merge_id), &multi, Some(&claims));
    // Positive controls prevent an unsupported v3 reader from passing negatives.
    // Construct every stock-Git fixture first so baseline runs also check them.
    let control = tempfile::tempdir().unwrap();
    Repository::init(control.path())
        .unwrap()
        .import_history(valid.as_slice(), "valid")
        .unwrap();
    let ordered_target = tempfile::tempdir().unwrap();
    let mut ordered_repo = Repository::init(ordered_target.path()).unwrap();
    ordered_repo
        .import_history(ordered.as_slice(), "ordered")
        .unwrap();
    let mut ordered_export = Vec::new();
    ordered_repo.export_history(&mut ordered_export).unwrap();
    assert_eq!(ordered_export, ordered);
    cases.push((
        "omitted one reachable origin",
        literal(anchor_root, Some(merge_id), &multi, Some(&claims[..1])),
    ));
    claims.reverse();
    cases.push((
        "unsorted origins",
        literal(anchor_root, Some(merge_id), &multi, Some(&claims)),
    ));
    let fresh = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(fresh.path()).unwrap();
    let connection = db(fresh.path());
    let before = durable_rows(&connection);
    for (name, bytes) in cases {
        assert!(
            repo.import_history(bytes.as_slice(), "bad").is_err(),
            "accepted {name}"
        );
        assert_eq!(durable_rows(&connection), before, "admitted {name}");
        assert_eq!(repo.status().unwrap().generation, 0, "{name}");
        assert!(repo.receipt("bad").unwrap().is_none(), "{name}");
    }
    repo.import_history(valid.as_slice(), "bad").unwrap();
}

fn loose_path(git_dir: &Path, oid: &str) -> PathBuf {
    git_dir.join("objects").join(&oid[..2]).join(&oid[2..])
}
fn loose_files(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut result = BTreeMap::new();
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            result.extend(loose_files(&path));
        } else {
            result.insert(path.clone(), fs::read(path).unwrap());
        }
    }
    result
}

#[test]
fn foreign_target_preflight_refuses_corruption_before_child_writes_but_fills_missing_closure() {
    let mut f = Fixture::new();
    let wire = fixture_wire(&f);
    let original_objects = objects(&f.git);
    let original = f.oid.to_string().replace("sha1:", "");
    let blob = text(git(
        &f.git,
        &["rev-parse", &format!("{original}:binary")],
        b"",
    ));
    let expected = f.repo.export_git(&f.git, f.head).unwrap();
    for oid in [&original, &f.tree, &blob] {
        for corrupt in [false, true] {
            let fresh = tempfile::tempdir().unwrap();
            let mut repo = Repository::init(fresh.path()).unwrap();
            repo.import_history(wire.as_slice(), "restore").unwrap();
            let target = bare(fresh.path(), "target.git");
            // Seed with stock Git, not the export implementation under test.
            for object in &original_objects {
                let kind = text(git(&f.git, &["cat-file", "-t", object], b""));
                let bytes = git(&f.git, &["cat-file", &kind, object], b"");
                assert_eq!(hash(&target, &kind, &bytes), *object);
            }
            let path = loose_path(&target, oid);
            // Stock Git installs loose objects read-only. Replace this owned
            // fixture inode instead of assuming its mode permits overwriting.
            fs::remove_file(&path).unwrap();
            if corrupt {
                fs::write(path, b"not a valid loose Git object").unwrap();
            }
            let selected = repo.status().unwrap();
            let before = durable_rows(&db(fresh.path()));
            let files = loose_files(&target.join("objects"));
            if corrupt {
                assert!(repo.export_git(&target, f.head).is_err(), "corrupt {oid}");
                assert_eq!(
                    loose_files(&target.join("objects")),
                    files,
                    "wrote before rejecting {oid}"
                );
                assert_eq!(durable_rows(&db(fresh.path())), before);
            } else {
                assert_eq!(
                    repo.export_git(&target, f.head).unwrap(),
                    expected,
                    "missing {oid}"
                );
                assert_eq!(git(&target, &["cat-file", "commit", &original], b""), f.raw);
                assert_eq!(objects(&target), objects(&f.git));
            }
            assert_eq!(repo.status().unwrap(), selected);
            assert_eq!(text(git(&target, &["for-each-ref"], b"")), "");
        }
    }
}

#[test]
fn exact_git_empty_directories_rehydrate_but_native_unchanged_child_still_obeys_policy_one() {
    let f = Fixture::new();
    let empty = text(git(&f.git, &["mktree"], b""));
    let nested = text(git(
        &f.git,
        &["mktree", "-z"],
        format!("040000 tree {empty}\tinside\0").as_bytes(),
    ));
    let mut listing = git(&f.git, &["ls-tree", "-z", &f.tree], b"");
    listing.extend(format!("040000 tree {nested}\tempty-nested\0").as_bytes());
    let tree = text(git(&f.git, &["mktree", "-z"], &listing));
    let raw = String::from_utf8(f.raw.clone())
        .unwrap()
        .replace(&f.tree, &tree)
        .into_bytes();
    let oid = hash(&f.git, "commit", &raw).parse().unwrap();
    let original = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(original.path()).unwrap();
    let anchor = repo
        .import_git(&f.git, oid, "foreign-empty")
        .unwrap()
        .after
        .revision
        .unwrap();
    let mut wire = Vec::new();
    repo.export_history(&mut wire).unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let mut restored = Repository::init(fresh.path()).unwrap();
    restored.import_history(wire.as_slice(), "restore").unwrap();
    let target = bare(fresh.path(), "target.git");
    assert_eq!(restored.export_git(&target, anchor).unwrap(), oid);
    assert_eq!(
        git(
            &target,
            &["cat-file", "commit", &oid.to_string().replace("sha1:", "")],
            b""
        ),
        raw
    );
    assert_eq!(
        git(&target, &["ls-tree", "-rz", &tree], b""),
        git(&f.git, &["ls-tree", "-rz", &tree], b"")
    );
    // Origin reconstruction is not a cache exemption for native policy v1.
    let child = author(&mut restored, "unchanged-native-child");
    assert_eq!(
        restored.revision(child).unwrap().root,
        restored.revision(anchor).unwrap().root
    );
    let before = loose_files(&target.join("objects"));
    for cached in [false, true] {
        if cached {
            db(fresh.path()).execute("INSERT INTO git_exports (revision, algorithm, policy, commit_oid) VALUES (?1, 1, 1, ?2)", params![child.to_bytes().unwrap().as_slice(), oid.to_bytes().as_slice()]).unwrap();
        }
        let error = restored.export_git(&target, child).unwrap_err().to_string();
        assert!(error.contains("empty director"), "{error}");
        assert_eq!(loose_files(&target.join("objects")), before);
    }
}

#[test]
fn native_receive_keeps_git_ancestry_out_even_if_the_claim_is_omitted() {
    let mut f = Fixture::new();
    let root = f.repo.revision(f.head).unwrap().root;
    let records = origin_records(&f.repo, root, Some(f.head));
    let before = durable_rows(&db(&f.native));
    let name = "incoming".parse().unwrap();
    for (claims, reason) in [
        (Some([fixture_claim(&f)]), "does not admit Git origins"),
        (None, "missing required Git origin"),
    ] {
        let wire = literal(
            root,
            Some(f.head),
            &records,
            claims.as_ref().map(|c| c.as_slice()),
        );
        let error = f
            .repo
            .receive_history(wire.as_slice(), &name, f.head, 0, "return")
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert_eq!(durable_rows(&db(&f.native)), before);
    }

    let lease = f
        .repo
        .set_reference(&name, f.head, 0, "ordinary-ref")
        .unwrap()
        .after;
    let path = vec![b"native".to_vec()];
    let full = f.repo.load_root(f.head).unwrap();
    let proof = full.prove_file_path(root, &path).unwrap();
    let verified = avc::engine::VerifiedFilePath::verify(root, &path, &proof).unwrap();
    let bytes = b"replacement";
    let proposed = verified
        .replace(verified.entry(), bytes, false)
        .unwrap()
        .root();
    let child = Revision {
        root: proposed,
        parents: vec![f.head],
        change: [0x42; 16],
        author: "Author".to_owned(),
        message: "replace a file".to_owned(),
        time_ns: 0,
        timezone_minutes: 0,
        git_origin: None,
    };
    let before = durable_rows(&db(&f.native));
    let edit = || FileReplacement {
        path: &path,
        expected: verified.entry(),
        bytes,
        executable: false,
    };
    // Private archival preserves the Git anchor, but does not turn it into
    // a shared native root eligible for named publication.
    let request = f.temp.path().join("private-request");
    let archive = f.temp.path().join("private-history");
    let proposed_id = f
        .repo
        .save_file_proposal(
            &request,
            &name,
            lease,
            child.clone(),
            &[edit()],
            "return-file",
        )
        .unwrap();
    avc::repository::SavedFileProposal::open(&request)
        .unwrap()
        .export_history_file(&f.repo, &archive)
        .unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let mut recovered = Repository::init(fresh.path()).unwrap();
    let selected = recovered
        .import_history(fs::File::open(archive).unwrap(), "recover")
        .unwrap()
        .after;
    assert_eq!(selected.revision, Some(proposed_id));
    assert_eq!(
        recovered.git_origin(f.anchor).unwrap().unwrap().raw_commit,
        f.raw
    );
    assert_eq!(recovered.revision(proposed_id).unwrap(), child);
    let error = f
        .repo
        .receive_file_replacement(&name, lease, child, edit(), "return-file")
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("requires shared native ancestry roots"),
        "{error}"
    );
    assert_eq!(durable_rows(&db(&f.native)), before);
}

#[test]
fn origin_history_transfers_offline_and_exits_exactly_to_git_beyond_the_buffer_limit() {
    use avc::{
        BLOB_KIND, Node,
        repository::{MAX_CLOSURE_BYTES, MAX_OBJECT_BYTES},
    };
    use std::io::BufWriter;

    let scope = tempfile::tempdir().unwrap();
    let git_dir = bare(scope.path(), "fixture.git");
    let large = MAX_OBJECT_BYTES - 1024;
    let count = MAX_CLOSURE_BYTES / large + 1;
    // SHA1CD over hundreds of MiB in an unoptimized process is expensive.
    // Both builds check the same continuation graph; release crosses 256 MiB.
    let len = if cfg!(debug_assertions) { 1024 } else { large };
    let git_id = |kind: &str, payload: &[u8]| -> GitOid {
        text(git(
            &git_dir,
            &["hash-object", "-t", kind, "--stdin"],
            payload,
        ))
        .parse()
        .unwrap()
    };
    let mut claims = Vec::new();
    let mut records = BTreeMap::new();
    let mut blobs = BTreeMap::new();
    let mut head = None;
    let mut root = None;
    let identity = "Author <a@example.test>";
    let mut prior_git = None;
    let mut seed = None;
    for i in 0..=count {
        let byte = u8::try_from(i).unwrap();
        // Keep the current source small in both builds; only historical
        // payloads require long-history traversal.
        let len = if i == count { 16 } else { len };
        let payload = vec![byte; len];
        let blob = Id::hash(BLOB_KIND, &payload).unwrap();
        blobs.insert(blob, (byte, len));
        let mut raw_tree = b"100644 f\0".to_vec();
        raw_tree.extend_from_slice(&git_id("blob", &payload).to_bytes()[1..]);
        let tree = git_id("tree", &raw_tree).to_string();
        let parent = prior_git.take().map_or(String::new(), |oid: String| {
            format!("parent {}\n", &oid[5..])
        });
        let message = format!("version {i}");
        let raw = format!(
            "tree {}\n{parent}author {identity} 0 +0000\ncommitter {identity} 0 +0000\n\n{message}",
            &tree[5..]
        )
        .into_bytes();
        let oid = git_id("commit", &raw);
        let oid_text = oid.to_string();
        if i == 0 {
            seed = Some((oid_text.clone(), raw_tree, raw.clone()));
        }
        prior_git = Some(oid_text);
        let map = Object::Map(Node::Leaf(vec![(
            vec![6, 6],
            Entry::File {
                blob,
                executable: false,
            },
        )]));
        let source = map.id().unwrap();
        records.insert(source, map.encode().unwrap());
        let revision = bind_anchor(
            &Revision {
                root: source,
                parents: head.into_iter().collect(),
                change: [0; 16],
                author: identity.into(),
                message,
                time_ns: 0,
                timezone_minutes: 0,
                git_origin: None,
            },
            oid,
            &raw,
        );
        let id = add_revision(&mut records, revision);
        claims.push(Claim {
            revision: id,
            oid,
            raw,
        });
        head = Some(id);
        root = Some(source);
    }
    let (root, head) = (root.unwrap(), head.unwrap());
    claims.sort_by_key(|c| c.revision);
    let wire = scope.path().join("large.avc");
    let mut writer = BufWriter::new(fs::File::create(&wire).unwrap());
    let mut digest = blake3::Hasher::new();
    let mut write = |bytes: &[u8]| {
        writer.write_all(bytes).unwrap();
        digest.update(bytes);
    };
    write(b"AVCHIS03");
    write(&root.to_bytes().unwrap());
    write(&[1]);
    write(&head.to_bytes().unwrap());
    write(&((blobs.len() + records.len()) as u64).to_le_bytes());
    for (&id, &(byte, len)) in &blobs {
        write(&id.to_bytes().unwrap());
        write(&(len as u64).to_le_bytes());
        write(&vec![byte; len]);
    }
    for (id, payload) in records {
        assert!(id.kind > BLOB_KIND);
        write(&id.to_bytes().unwrap());
        write(&(payload.len() as u64).to_le_bytes());
        write(&payload);
    }
    write(&(claims.len() as u64).to_le_bytes());
    for claim in &claims {
        write(&claim.revision.to_bytes().unwrap());
        write(&claim.oid.to_bytes());
        write(&(claim.raw.len() as u64).to_le_bytes());
        write(&claim.raw);
    }
    write(b"AVCHEND3");
    writer.write_all(digest.finalize().as_bytes()).unwrap();
    writer.into_inner().unwrap().sync_all().unwrap();

    let restored = scope.path().join("restored");
    fs::create_dir(&restored).unwrap();
    drop(Repository::init(&restored).unwrap());
    let no_git = scope.path().join("no-git");
    fs::create_dir(&no_git).unwrap();
    success(cli(
        &restored,
        &[
            "--experimental",
            "import",
            "--history",
            "--input",
            wire.to_str().unwrap(),
            "--request-key",
            "restore",
        ],
        Some(&no_git),
    ));
    let mut repo = Repository::open(&restored).unwrap();
    let selected = repo.status().unwrap();
    assert_eq!((selected.root, selected.revision), (root, Some(head)));
    for claim in &claims {
        let origin = repo.git_origin(claim.revision).unwrap().unwrap();
        assert_eq!(origin.commit, claim.oid);
        assert_eq!(origin.raw_commit, claim.raw);
    }
    let output = scope.path().join("roundtrip.avc");
    success(cli(
        &restored,
        &["export", "--history", "--output", output.to_str().unwrap()],
        Some(&no_git),
    ));
    let hash_file = |path| {
        blake3::Hasher::new()
            .update_reader(fs::File::open(path).unwrap())
            .unwrap()
            .finalize()
    };
    assert_eq!(hash_file(&wire), hash_file(&output));
    fs::remove_file(wire).unwrap();
    fs::remove_file(output).unwrap();

    put(&mut repo, "edit-child", b"authored child\0\r\n");
    let child = author(&mut repo, "publish-child");
    let child_revision = repo.revision(child).unwrap();
    let child_id = child.to_string();
    let target = bare(scope.path(), "candidate.git");
    let export = text(success(cli(
        &restored,
        &[
            "--experimental",
            "git",
            "export",
            "--git-dir",
            target.to_str().unwrap(),
            "--revision",
            &child_id,
        ],
        None,
    )));
    let tip = prior_git.unwrap();
    let current_blob = git_id("blob", &[u8::try_from(count).unwrap(); 16]);
    let addition = git_id("blob", b"authored child\0\r\n");
    let mut tree = b"100644 f\0".to_vec();
    tree.extend_from_slice(&current_blob.to_bytes()[1..]);
    tree.extend_from_slice(b"100644 native\0");
    tree.extend_from_slice(&addition.to_bytes()[1..]);
    let tree = git_id("tree", &tree).to_string();
    let author = format!(
        "Native <native@example.test> {} +0000",
        child_revision.time_ns / 1_000_000_000
    );
    let expected_child = format!(
        "tree {}\nparent {}\nauthor {author}\ncommitter {author}\navc-revision {child}\navc-time-ns {}\n\npublish-child",
        &tree[5..],
        &tip[5..],
        child_revision.time_ns,
    );
    let candidate = git_id("commit", expected_child.as_bytes()).to_string();
    assert!(export.contains(&format!("commit={candidate}")), "{export}");
    assert!(git(&target, &["for-each-ref"], b"").is_empty());
    for claim in &claims {
        assert_eq!(
            git(
                &target,
                &["cat-file", "commit", &claim.oid.to_string()[5..]],
                b""
            ),
            claim.raw
        );
    }
    assert_eq!(
        git(&target, &["cat-file", "commit", &candidate[5..]], b""),
        expected_child.as_bytes()
    );

    // Seed only the real Git ancestor. The receiver must acquire all later
    // historical objects, not just the tip's source.
    let (base, raw_tree, raw) = seed.unwrap();
    hash(&git_dir, "blob", &vec![0; len]);
    hash(&git_dir, "tree", &raw_tree);
    assert_eq!(hash(&git_dir, "commit", &raw), base[5..]);
    git(
        &git_dir,
        &["update-ref", "refs/heads/main", &base[5..]],
        b"",
    );
    success(cli(
        &restored,
        &[
            "--experimental",
            "git",
            "upstream",
            "add",
            "upstream/main",
            "--remote",
            git_dir.canonicalize().unwrap().to_str().unwrap(),
            "--branch",
            "refs/heads/main",
            "--commit",
            &base,
            "--request-key",
            "bind-main",
        ],
        None,
    ));
    let args = [
        "--experimental",
        "git",
        "push",
        "--upstream",
        "upstream/main",
        "--revision",
        &child_id,
        "--expected-generation",
        "1",
        "--expected-commit",
        &base,
        "--request-key",
        "publish-main",
    ];
    let before = repo.status().unwrap();
    let push = success(cli(&restored, &args, None));
    assert!(
        str::from_utf8(&push)
            .unwrap()
            .contains("publication=acknowledged")
    );
    assert_eq!(push, success(cli(&restored, &args, Some(&no_git))));
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(
        text(git(&git_dir, &["rev-parse", "refs/heads/main"], b"")),
        candidate[5..]
    );
    assert_eq!(objects(&git_dir), objects(&target));
    git(&git_dir, &["fsck", "--strict", "--no-reflogs"], b"");
    assert_eq!(
        git(&git_dir, &["show", "refs/heads/main:native"], b""),
        b"authored child\0\r\n"
    );

    // An already known translation and a mostly populated Git target are
    // not proof that the native history still owns the old bytes.
    let new_blob = addition.to_string();
    fs::remove_file(
        target
            .join("objects")
            .join(&new_blob[5..7])
            .join(&new_blob[7..]),
    )
    .unwrap();
    let target_before = objects(&target);
    let old_blob = Id::hash(BLOB_KIND, &vec![1; len])
        .unwrap()
        .to_bytes()
        .unwrap();
    let connection = db(&restored);
    connection
        .execute_batch("DROP TRIGGER objects_no_update")
        .unwrap();
    assert_eq!(
        connection
            .execute(
                "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
                [old_blob.as_slice()],
            )
            .unwrap(),
        1
    );
    let refused = cli(
        &restored,
        &[
            "--experimental",
            "git",
            "export",
            "--git-dir",
            target.to_str().unwrap(),
            "--revision",
            &child_id,
        ],
        None,
    );
    assert!(!refused.status.success());
    assert!(text(refused.stderr).contains("hash mismatch"));
    assert_eq!(objects(&target), target_before);
    assert_eq!(repo.status().unwrap(), before);
}

#[cfg(feature = "experimental-large-blobs")]
#[test]
fn large_named_receive_refuses_origin_bearing_history() {
    let f = Fixture::new();
    let bundle = f.temp.path().join("origin-bearing.avc");
    f.repo
        .export_large_blob_history_file(&bundle, None)
        .unwrap();
    let target = tempfile::tempdir().unwrap();
    let mut incoming = Repository::init(target.path()).unwrap();
    let before = incoming.status().unwrap();
    let name = "review".parse().unwrap();
    let refused = incoming
        .receive_large_blob_history(
            fs::File::open(bundle).unwrap(),
            &name,
            f.head,
            0,
            "not-admitted",
        )
        .unwrap_err();
    assert!(refused.to_string().contains("does not admit Git origins"));
    assert_eq!(incoming.status().unwrap(), before);
    assert!(incoming.reference(&name).unwrap().is_none());
    assert!(incoming.receipt("not-admitted").unwrap().is_none());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn local_fork_preserves_git_origin_history_and_its_exact_portable_form() {
    let f = Fixture::new();
    let child = f.temp.path().join("fork");
    let before = f.repo.status().unwrap();
    Repository::fork_to(
        &f.native,
        avc::repository::ForkPoint::Revision(f.head),
        &child,
    )
    .unwrap();
    let forked = Repository::open(&child).unwrap();
    assert_eq!(
        forked.git_origins(f.head).unwrap(),
        f.repo.git_origins(f.head).unwrap()
    );
    let root = f.repo.revision(f.head).unwrap().root;
    assert_ne!(root, before.root, "fixture also has a saved edit");
    let mut wire = Vec::new();
    forked.export_history(&mut wire).unwrap();
    assert!(
        wire == literal(
            root,
            Some(f.head),
            &origin_records(&f.repo, root, Some(f.head)),
            Some(&[fixture_claim(&f)]),
        )
    );
    assert_eq!(f.repo.status().unwrap(), before);
}

#[test]
fn portable_git_origin_history_survives_both_original_stores_and_actual_offline_cli() {
    let mut f = Fixture::new();
    let selected = f.repo.status().unwrap();
    let log = f.repo.log(None, 20).unwrap();
    let origin = f.repo.git_origin(f.anchor).unwrap().unwrap();
    let mut wire = Vec::new();
    f.repo
        .export_history(&mut wire)
        .expect("known Git-origin history must export as portable AVCHIS03");
    assert_eq!(&wire[..8], b"AVCHIS03");
    assert_eq!(wire, fixture_wire(&f));
    let oracle_candidate = f.repo.export_git(&f.git, f.head).unwrap();
    let oracle_objects = objects(&f.git);
    let mut source = Vec::new();
    f.repo.export(selected.root, &mut source).unwrap();
    assert_eq!(&source[..8], b"AVCEXP01");
    let input = f.temp.path().join("portable.avc");
    fs::write(&input, &wire).unwrap();
    if std::env::var_os("AVC_REFERENCE_CHECK").is_some() {
        let output = Command::new("uv")
            .args(["run", "--offline"])
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("reference/bundle.py"))
            .arg("--history")
            .arg(&input)
            .arg("--json")
            .output()
            .unwrap();
        let stdout = success(output);
        let corpus: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(
            corpus["roots"],
            serde_json::json!([selected.root.to_string(), f.head.to_string()])
        );
        let raw_hex: String = f.raw.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            corpus["origins"],
            serde_json::json!([{
                "revision": f.anchor.to_string(), "commit": f.oid.to_string(), "raw_commit": raw_hex,
            }])
        );
    }
    let cli_wire = f.temp.path().join("cli-history.avc");
    success(cli(
        &f.native,
        &[
            "export",
            "--history",
            "--output",
            cli_wire.to_str().unwrap(),
        ],
        None,
    ));
    assert_eq!(fs::read(cli_wire).unwrap(), wire);
    let fresh = f.temp.path().join("fresh");
    fs::create_dir(&fresh).unwrap();
    fs::write(fresh.join("live"), b"untouched restored").unwrap();
    let empty_path = f.temp.path().join("empty-path");
    fs::create_dir(&empty_path).unwrap();
    drop(Repository::init(&fresh).unwrap());
    let head = f.head;
    let anchor = f.anchor;
    let oid = f.oid;
    let raw = f.raw;
    let tree = f.tree;
    let frontier = f.frontier;
    drop(f.repo);
    fs::remove_dir_all(&f.git).unwrap();
    fs::remove_dir_all(&f.native).unwrap();
    success(cli(
        &fresh,
        &[
            "--experimental",
            "import",
            "--history",
            "--input",
            input.to_str().unwrap(),
            "--request-key",
            "restore",
        ],
        Some(&empty_path),
    ));
    let mut restored = Repository::open(&fresh).unwrap();
    let now = restored.status().unwrap();
    assert_eq!(
        (now.root, now.revision, now.generation),
        (selected.root, selected.revision, 1)
    );
    assert_eq!(restored.log(None, 20).unwrap(), log);
    assert_eq!(restored.git_origin(anchor).unwrap(), Some(origin.clone()));
    assert_eq!(restored.git_origins(head).unwrap(), vec![origin]);
    let mut again = Vec::new();
    restored.export_history(&mut again).unwrap();
    assert_eq!(again, wire);
    let mut source_again = Vec::new();
    restored.export(now.root, &mut source_again).unwrap();
    assert_eq!(source_again, source);
    let target = bare(f.temp.path(), "empty-target.git");
    assert!(objects(&target).is_empty());
    assert!(
        !cli(
            &fresh,
            &[
                "--experimental",
                "git",
                "export",
                "--git-dir",
                target.to_str().unwrap()
            ],
            None
        )
        .status
        .success()
    );
    assert!(objects(&target).is_empty());
    let output = success(cli(
        &fresh,
        &[
            "--experimental",
            "git",
            "export",
            "--git-dir",
            target.to_str().unwrap(),
            "--revision",
            &head.to_string(),
        ],
        None,
    ));
    let candidate = restored.export_git(&target, head).unwrap();
    assert_eq!(candidate, oracle_candidate);
    assert_eq!(objects(&target), oracle_objects);
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains(&format!("commit={candidate}"))
    );
    let candidate_hex = candidate.to_string().replace("sha1:", "");
    let original_hex = oid.to_string().replace("sha1:", "");
    assert_eq!(
        text(git(
            &target,
            &["show", "-s", "--format=%P", &candidate_hex],
            b""
        )),
        original_hex
    );
    assert_eq!(
        git(&target, &["cat-file", "commit", &original_hex], b""),
        raw
    );
    assert_eq!(
        text(git(
            &target,
            &["rev-parse", &format!("{original_hex}^{{tree}}")],
            b""
        )),
        tree
    );
    assert_eq!(
        git(&target, &["show", &format!("{original_hex}:binary")], b""),
        [0, 255, 13, 10]
    );
    assert_eq!(
        git(&target, &["show", &format!("{original_hex}:dir/file")], b""),
        b"nested\0payload"
    );
    assert_eq!(
        git(&target, &["show", &format!("{candidate_hex}:native")], b""),
        b"authored\0child"
    );
    assert!(!objects(&target).contains(&frontier));
    assert_eq!(text(git(&target, &["for-each-ref"], b"")), "");
    assert_eq!(fs::read(fresh.join("live")).unwrap(), b"untouched restored");
    assert!(!fresh.join("native").exists());
    assert_eq!(restored.status().unwrap(), now);
    // Select the retained boundary itself, then exercise mutation guards there.
    let boundary_records = origin_records(&restored, now.root, Some(anchor));
    drop(restored);
    let boundary = f.temp.path().join("boundary");
    fs::create_dir(&boundary).unwrap();
    let mut boundary_repo = Repository::init(&boundary).unwrap();
    let boundary_wire = literal(
        now.root,
        Some(anchor),
        &boundary_records,
        Some(&[Claim {
            revision: anchor,
            oid,
            raw: raw.clone(),
        }]),
    );
    boundary_repo
        .import_history(boundary_wire.as_slice(), "boundary")
        .unwrap();
    assert!(
        boundary_repo
            .amend("Native <native@example.test>", "no", 1, "amend")
            .is_err()
    );
    assert!(boundary_repo.rebase(anchor, 1, "rebase").is_err());
}
