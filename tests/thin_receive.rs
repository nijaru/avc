use avc::{
    BLOB_KIND, Entry, Id, Object, Revision,
    engine::{Edit, Engine, VerifiedFilePath},
    repository::{Error, FileReplacement, RefName, RefOperation, RefValue, Repository},
};
use rusqlite::Connection;
use std::{fs, sync::Barrier};

struct Holder {
    dir: tempfile::TempDir,
    repo: Repository,
    name: RefName,
    lease: RefValue,
}

impl Holder {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(dir.path()).unwrap();
        let mut engine = Engine::new();
        let empty = engine.empty().unwrap();
        let mut edits = Vec::new();
        for i in 0_u8..96 {
            let blob = engine.blob(vec![i; 1024]).unwrap();
            edits.push(Edit {
                path: path(i),
                expected: Entry::Absent,
                value: Entry::File {
                    blob,
                    executable: false,
                },
            });
        }
        let root = engine.edit(empty, &edits).unwrap();
        repo.commit_source(&engine, root, 0, "seed").unwrap();
        let original = repo
            .commit("Author", "Base", 1, "base")
            .unwrap()
            .after
            .revision
            .unwrap();
        // These bytes exist only in the ancestor's source, not in the ref tip.
        let entry = engine.read(root, &path(95)).unwrap();
        let root = engine
            .edit(
                root,
                &[Edit {
                    path: path(95),
                    expected: entry,
                    value: Entry::Absent,
                }],
            )
            .unwrap();
        repo.commit_source(&engine, root, 2, "without-old-file")
            .unwrap();
        let tip = repo
            .commit("Author", "Tip", 3, "tip")
            .unwrap()
            .after
            .revision
            .unwrap();
        let name = "shared/task".parse().unwrap();
        let lease = repo.set_reference(&name, tip, 0, "begin").unwrap().after;
        let spare = "spare".parse().unwrap();
        repo.set_reference(&spare, original, 0, "other-ref")
            .unwrap();
        repo.commit_source(&engine, empty, 4, "dirty").unwrap();
        fs::write(dir.path().join("live"), b"live unselected bytes").unwrap();
        Self {
            dir,
            repo,
            name,
            lease,
        }
    }

    fn database(&self) -> Connection {
        Connection::open(self.dir.path().join(".avc/store.sqlite")).unwrap()
    }
}

struct Proposal {
    path: Vec<Vec<u8>>,
    expected: Entry,
    bytes: Vec<u8>,
    child: Revision,
}

impl Proposal {
    fn make(repo: &Repository, lease: RefValue, file: u8, change: u8) -> Self {
        let base = repo.revision(lease.revision).unwrap().root;
        let path = path(file);
        let packets = repo
            .load_root(lease.revision)
            .unwrap()
            .prove_file_path(base, &path)
            .unwrap();
        // The proposing client gets only a pin, the proof route and its own
        // replacement bytes. The public holder call receives no other object.
        let proven = VerifiedFilePath::verify(base, &path, &packets).unwrap();
        let bytes = vec![file, 0, 255];
        let expected = proven.entry().clone();
        let root = proven.replace(&expected, &bytes, true).unwrap().root();
        let child = Revision {
            root,
            parents: vec![lease.revision],
            change: [change; 16],
            author: "Peer <peer@example.test>".to_owned(),
            message: format!("Edit file {file}"),
            time_ns: 42,
            timezone_minutes: 0,
        };
        Self {
            path,
            expected,
            bytes,
            child,
        }
    }

    fn file(&self) -> FileReplacement<'_> {
        FileReplacement {
            path: &self.path,
            expected: &self.expected,
            bytes: &self.bytes,
            executable: true,
        }
    }

    fn id(&self) -> Id {
        Object::Revision(self.child.clone()).id().unwrap()
    }

    fn apply(
        &self,
        repo: &mut Repository,
        name: &RefName,
        lease: RefValue,
        key: &str,
    ) -> Result<avc::repository::RefReceipt, Error> {
        repo.receive_file_replacement(name, lease, self.child.clone(), self.file(), key)
    }
}

fn path(file: u8) -> Vec<Vec<u8>> {
    vec![format!("asset-{file:02}").into_bytes()]
}

#[test]
fn thin_agents_race_a_named_tip_and_only_the_ref_moves() {
    let Holder {
        dir,
        mut repo,
        name,
        lease,
    } = Holder::new();
    let selected = repo.status().unwrap();
    let spare = "spare".parse().unwrap();
    let other = repo.reference(&spare).unwrap();
    let files = [5, 68];
    let candidates = [
        Proposal::make(&repo, lease, files[0], 1),
        Proposal::make(&repo, lease, files[1], 2),
    ];
    let barrier = Barrier::new(2);
    let keys = ["left", "right"];
    let results = std::thread::scope(|scope| {
        let threads: [_; 2] = std::array::from_fn(|i| {
            let mut writer = Repository::open(dir.path()).unwrap();
            let (candidate, barrier, name) = (&candidates[i], &barrier, &name);
            scope.spawn(move || {
                barrier.wait();
                candidate.apply(&mut writer, name, lease, keys[i])
            })
        });
        threads.map(|thread| thread.join().unwrap())
    });
    let winner = usize::from(results[0].is_err());
    let loser = 1 - winner;
    let accepted = results[winner].as_ref().unwrap();
    let accepted_id = candidates[winner].id();
    assert_eq!(accepted.before, Some(lease));
    assert_eq!(
        accepted.after,
        RefValue {
            generation: 2,
            revision: accepted_id
        }
    );
    assert_eq!(
        accepted.operation,
        RefOperation::ReceiveHistory {
            revision: accepted_id
        }
    );
    assert_eq!(
        repo.revision(accepted_id).unwrap(),
        candidates[winner].child
    );
    assert_eq!(repo.reference(&name).unwrap(), Some(accepted.after));
    assert!(matches!(
        results[loser],
        Err(Error::StaleReference {
            expected: 1,
            actual: 2,
            ..
        })
    ));
    assert!(repo.receipt(keys[loser]).unwrap().is_none());
    assert!(repo.load_root(candidates[loser].id()).is_err());
    assert!(repo.load_root(candidates[loser].child.root).is_err());

    let retry = Proposal::make(&repo, accepted.after, files[loser], 3);
    assert_eq!(retry.expected, candidates[loser].expected);
    let received = retry
        .apply(&mut repo, &name, accepted.after, keys[loser])
        .unwrap();
    assert_eq!(received.after.generation, 3);
    // Recover the original receipt after the name has moved again. The
    // sparse bytes still have to reconstruct the exact original candidate.
    assert_eq!(
        candidates[winner]
            .apply(&mut repo, &name, lease, keys[winner])
            .unwrap(),
        *accepted
    );
    let mut wrong = candidates[winner].file();
    wrong.bytes = b"not the accepted bytes";
    assert!(
        repo.receive_file_replacement(
            &name,
            lease,
            candidates[winner].child.clone(),
            wrong,
            keys[winner]
        )
        .is_err()
    );
    let (rebuilt, lease_tip) = (
        repo.load_root(received.after.revision).unwrap(),
        repo.reference(&name).unwrap(),
    );
    for candidate in &candidates {
        let Entry::File {
            blob,
            executable: true,
        } = rebuilt.read(retry.child.root, &candidate.path).unwrap()
        else {
            panic!("missing independently edited file")
        };
        assert_eq!(
            rebuilt.object(blob).unwrap(),
            &Object::Blob(candidate.bytes.clone())
        );
    }
    assert_eq!(lease_tip, Some(received.after));
    assert_eq!(repo.status().unwrap(), selected);
    assert_eq!(repo.reference(&spare).unwrap(), other);
    assert_eq!(
        fs::read(dir.path().join("live")).unwrap(),
        b"live unselected bytes"
    );
}

#[test]
fn thin_receive_refuses_wrong_preconditions_and_rolls_back_a_denied_receipt() {
    let mut holder = Holder::new();
    let selected = holder.repo.status().unwrap();
    let lease = holder.lease;
    let proposal = Proposal::make(&holder.repo, lease, 7, 1);
    let name = holder.name.clone();
    let repo = &mut holder.repo;
    let mut wrong = proposal.child.clone();
    wrong.parents.clear();
    assert!(
        repo.receive_file_replacement(&name, lease, wrong, proposal.file(), "edit")
            .unwrap_err()
            .to_string()
            .contains("one parent")
    );
    let error = proposal
        .apply(repo, &"spare".parse().unwrap(), lease, "edit")
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("revision does not match the lease"),
        "{error}"
    );
    let mut wrong = proposal.file();
    let mut wrong_entry = proposal.expected.clone();
    let Entry::File { executable, .. } = &mut wrong_entry else {
        panic!("fixture")
    };
    *executable = true;
    wrong.expected = &wrong_entry;
    assert!(
        repo.receive_file_replacement(&name, lease, proposal.child.clone(), wrong, "edit")
            .unwrap_err()
            .to_string()
            .contains("stale witness")
    );
    let mut no_op = proposal.child.clone();
    no_op.root = repo.revision(lease.revision).unwrap().root;
    let old: Vec<_> = vec![7; 1024];
    let no_edit = FileReplacement {
        bytes: &old,
        executable: false,
        ..proposal.file()
    };
    assert!(
        repo.receive_file_replacement(&name, lease, no_op, no_edit, "edit")
            .unwrap_err()
            .to_string()
            .contains("changed authored root")
    );

    let db = holder.database();
    let rows = || {
        db.query_row("SELECT count(*) FROM objects", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let count = rows();
    db.execute_batch("CREATE TRIGGER refuse_thin BEFORE INSERT ON operations WHEN NEW.kind = 'receive-history' BEGIN SELECT RAISE(ABORT, 'deny receive receipt'); END;").unwrap();
    let repo = &mut holder.repo;
    let error = proposal.apply(repo, &name, lease, "edit").unwrap_err();
    assert!(
        error.to_string().contains("deny receive receipt"),
        "{error}"
    );
    assert_eq!(rows(), count);
    assert!(repo.revision(proposal.id()).is_err());
    assert_eq!(repo.reference(&name).unwrap(), Some(lease));
    assert_eq!(repo.status().unwrap(), selected);
    assert!(repo.receipt("edit").unwrap().is_none());
    db.execute_batch("DROP TRIGGER refuse_thin").unwrap();
    assert_eq!(
        proposal
            .apply(repo, &name, lease, "edit")
            .unwrap()
            .after
            .revision,
        proposal.id()
    );
}

#[test]
fn thin_receive_does_not_skip_a_damaged_ancestor_outside_the_current_source() {
    let mut holder = Holder::new();
    let proposal = Proposal::make(&holder.repo, holder.lease, 7, 1);
    let base = holder.repo.revision(holder.lease.revision).unwrap().root;
    let db = holder.database();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    let old_blob = Id::hash(BLOB_KIND, &vec![95; 1024])
        .unwrap()
        .to_bytes()
        .unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
            [old_blob.as_slice()]
        )
        .unwrap(),
        1
    );
    holder.repo.load_root(base).unwrap(); // Current source is healthy in isolation.
    let error = proposal
        .apply(&mut holder.repo, &holder.name, holder.lease, "edit")
        .unwrap_err();
    assert!(
        error.to_string().contains("object hash mismatch"),
        "{error}"
    );
    assert_eq!(
        holder.repo.reference(&holder.name).unwrap(),
        Some(holder.lease)
    );
    assert!(holder.repo.receipt("edit").unwrap().is_none());
    assert!(holder.repo.revision(proposal.id()).is_err());
}
