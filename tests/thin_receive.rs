use avc::{
    BLOB_KIND, Entry, Id, Object, Revision,
    engine::{Edit, Engine, VerifiedFileEdit, VerifiedFilePath},
    repository::{
        Error, FileReplacement, MAX_CLOSURE_BYTES, MAX_OBJECT_BYTES, RefFileProof, RefName,
        RefOperation, RefValue, Repository, SavedFileProposal,
    },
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
        Self::with_old_payloads(0, 0)
    }

    fn with_old_payloads(versions: u8, len: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(dir.path()).unwrap();
        for version in 0..versions {
            let mut engine = Engine::new();
            let empty = engine.empty().unwrap();
            let blob = engine.blob(vec![version; len]).unwrap();
            let root = engine
                .edit(
                    empty,
                    &[Edit {
                        path: vec![b"old-asset".to_vec()],
                        expected: Entry::Absent,
                        value: Entry::File {
                            blob,
                            executable: false,
                        },
                    }],
                )
                .unwrap();
            let generation = repo.status().unwrap().generation;
            repo.commit_source(&engine, root, generation, &format!("save-old-{version}"))
                .unwrap();
            repo.commit(
                "Author",
                "Old asset",
                generation + 1,
                &format!("commit-old-{version}"),
            )
            .unwrap();
        }
        let generation = repo.status().unwrap().generation;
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
        repo.commit_source(&engine, root, generation, "seed")
            .unwrap();
        let original = repo
            .commit("Author", "Base", generation + 1, "base")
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
        repo.commit_source(&engine, root, generation + 2, "without-old-file")
            .unwrap();
        let tip = repo
            .commit("Author", "Tip", generation + 3, "tip")
            .unwrap()
            .after
            .revision
            .unwrap();
        let name = "shared/task".parse().unwrap();
        let lease = repo.set_reference(&name, tip, 0, "begin").unwrap().after;
        let spare = "spare".parse().unwrap();
        repo.set_reference(&spare, original, 0, "other-ref")
            .unwrap();
        repo.commit_source(&engine, empty, generation + 4, "dirty")
            .unwrap();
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
    fn make(pin: Id, path: Vec<Vec<u8>>, packet: RefFileProof, file: u8, change: u8) -> Self {
        // The proposer receives a pin and a bounded proof response, not an
        // Engine, database handle or access to any other file's bytes.
        let (proven, mut bytes) = packet.verify(pin, &path).unwrap();
        bytes.extend([file, 0, 255]);
        let expected = proven.entry().clone();
        let root = proven.replace(&expected, &bytes, true).unwrap().root();
        let child = Revision {
            root,
            parents: vec![pin],
            change: [change; 16],
            author: "Peer <peer@example.test>".to_owned(),
            message: format!("Edit file {file}"),
            time_ns: 42,
            timezone_minutes: 0,
            git_origin: None,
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

fn read_proposal(
    repo: &Repository,
    name: &RefName,
    lease: RefValue,
    file: u8,
    change: u8,
) -> Proposal {
    let path = path(file);
    let packet = repo.prove_ref_file(name, lease, &path).unwrap();
    Proposal::make(lease.revision, path, packet, file, change)
}

fn path(file: u8) -> Vec<Vec<u8>> {
    vec![format!("asset-{file:02}").into_bytes()]
}

#[test]
fn saved_proposal_survives_proposer_exit_and_a_lost_publication_reply() {
    const PROJECT: &str = "AVC_TEST_SAVED_PROPOSAL_PROJECT";
    const OUTPUT: &str = "AVC_TEST_SAVED_PROPOSAL_OUTPUT";
    if let Some(project) = std::env::var_os(PROJECT) {
        let output = std::path::PathBuf::from(std::env::var_os(OUTPUT).unwrap());
        let repo = Repository::open(std::path::Path::new(&project)).unwrap();
        let name = "shared/task".parse().unwrap();
        let base = repo.reference(&name).unwrap().unwrap();
        let p = read_proposal(&repo, &name, base, 5, 9);
        let id = repo
            .save_file_proposal(&output, &name, base, p.child.clone(), &[p.file()], "saved")
            .unwrap();
        assert_eq!(id, p.id());
        return;
    }
    let Holder {
        dir,
        repo,
        name,
        lease,
    } = Holder::new();
    let selected = repo.status().unwrap();
    let private = tempfile::tempdir().unwrap();
    let output = private.path().join("agent.proposal");
    drop(repo);
    assert!(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "saved_proposal_survives_proposer_exit_and_a_lost_publication_reply"
            ])
            .env(PROJECT, dir.path())
            .env(OUTPUT, &output)
            .status()
            .unwrap()
            .success()
    );
    let saved = SavedFileProposal::open(&output).unwrap();
    assert_eq!(saved.name(), &name);
    assert_eq!(saved.base(), lease);
    assert_eq!(saved.request_key(), "saved");
    let mut repo = Repository::open(dir.path()).unwrap();
    let p = read_proposal(&repo, &name, lease, 5, 9);
    assert_eq!(saved.child(), &p.child);
    assert_eq!(repo.reference(&name).unwrap(), Some(lease));
    assert!(repo.receipt("saved").unwrap().is_none());
    assert!(matches!(
        repo.revision(p.id()),
        Err(Error::MissingObject(_))
    ));
    let mut other = Holder::new();
    assert!(
        matches!(saved.publish(&mut other.repo), Err(Error::Invalid(e)) if e.contains("different repository"))
    );
    assert!(other.repo.receipt("saved").unwrap().is_none());
    let receipt = saved.publish(&mut repo).unwrap();
    assert_eq!(receipt.after.revision, p.id());
    drop(saved);
    let next = read_proposal(&repo, &name, receipt.after, 6, 10);
    let advanced = next
        .apply(&mut repo, &name, receipt.after, "advance")
        .unwrap()
        .after;
    drop(repo);
    let mut repo = Repository::open(dir.path()).unwrap();
    let replay = SavedFileProposal::open(&output)
        .unwrap()
        .publish(&mut repo)
        .unwrap();
    assert_eq!(replay, receipt);
    assert_eq!(repo.reference(&name).unwrap(), Some(advanced));
    assert_eq!(repo.status().unwrap(), selected);
    assert_eq!(
        fs::read(dir.path().join("live")).unwrap(),
        b"live unselected bytes"
    );
    repo.verify(advanced.revision).unwrap();
}

#[test]
fn unpublished_history_survives_loss_of_both_holder_and_request() {
    let offline = tempfile::tempdir().unwrap();
    let archive = offline.path().join("history");
    let (p, lease, name, other) = {
        let Holder {
            dir,
            mut repo,
            name,
            lease,
        } = Holder::new();
        let p = read_proposal(&repo, &name, lease, 5, 9);
        let request = offline.path().join("request");
        repo.save_file_proposal(
            &request,
            &name,
            lease,
            p.child.clone(),
            &[p.file()],
            "private",
        )
        .unwrap();
        let other = read_proposal(&repo, &name, lease, 6, 10);
        let current = other
            .apply(&mut repo, &name, lease, "advance")
            .unwrap()
            .after;
        let selected = repo.status().unwrap();
        let saved = SavedFileProposal::open(&request).unwrap();
        assert_eq!(saved.export_history_file(&repo, &archive).unwrap(), p.id());
        assert!(matches!(
            saved.export_history_file(&repo, &archive),
            Err(Error::AlreadyExists(_))
        ));
        assert!(matches!(
            repo.revision(p.id()),
            Err(Error::MissingObject(_))
        ));
        assert!(repo.receipt("private").unwrap().is_none());
        assert_eq!(repo.reference(&name).unwrap(), Some(current));
        assert_eq!(repo.status().unwrap(), selected);
        fs::remove_file(request).unwrap();
        drop(repo);
        dir.close().unwrap();
        (p, lease, name, other.id())
    };
    let fresh = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(fresh.path()).unwrap();
    let imported = repo
        .import_history(fs::File::open(&archive).unwrap(), "recover")
        .unwrap()
        .after;
    assert_eq!(imported.root, p.child.root);
    assert_eq!(imported.revision, Some(p.id()));
    assert_eq!(repo.revision(p.id()).unwrap(), p.child);
    assert_eq!(repo.log(None, 3).unwrap()[1].0, lease.revision);
    repo.verify(p.id()).unwrap();
    assert!(matches!(repo.revision(other), Err(Error::MissingObject(_))));
    assert!(repo.receipt("private").unwrap().is_none());
    assert!(repo.reference(&name).unwrap().is_none());
    assert!(!fresh.path().join("asset-05").exists());
    let mut roundtrip = Vec::new();
    repo.export_history(&mut roundtrip).unwrap();
    assert_eq!(roundtrip, fs::read(archive).unwrap());
}

#[test]
fn saving_stale_work_does_not_retarget_it_or_overwrite_another_request() {
    let Holder {
        mut repo,
        name,
        lease,
        dir: _dir,
    } = Holder::new();
    let private = tempfile::tempdir().unwrap();
    let path = private.path().join("retry");
    let p = read_proposal(&repo, &name, lease, 5, 1);
    let newer = repo
        .set_reference(&name, lease.revision, lease.generation, "moved")
        .unwrap()
        .after;
    let save = |child, key| repo.save_file_proposal(&path, &name, lease, child, &[p.file()], key);
    let mut wrong = p.child.clone();
    wrong.root = repo.revision(lease.revision).unwrap().root;
    assert!(save(wrong, "bad").is_err());
    assert!(!path.exists());
    save(p.child.clone(), "stale").unwrap();
    let original = fs::read(&path).unwrap();
    assert!(matches!(
        save(p.child.clone(), "different"),
        Err(Error::AlreadyExists(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), original);
    let saved = SavedFileProposal::open(&path).unwrap();
    assert!(matches!(
        saved.publish(&mut repo),
        Err(Error::StaleReference {
            expected: 1,
            actual: 2,
            ..
        })
    ));
    assert_eq!(repo.reference(&name).unwrap(), Some(newer));
    assert!(repo.receipt("stale").unwrap().is_none());
    assert_eq!(fs::read(&path).unwrap(), original);
    let mut damaged = original.clone();
    damaged[8] ^= 1;
    for bytes in [
        damaged,
        original[..original.len() - 1].to_vec(),
        [original.as_slice(), &[0]].concat(),
    ] {
        fs::write(&path, bytes).unwrap();
        assert!(SavedFileProposal::open(&path).is_err());
    }
}

#[test]
fn named_file_proofs_and_replacement_work_over_a_long_retained_history() {
    let versions = u8::try_from(MAX_CLOSURE_BYTES / MAX_OBJECT_BYTES + 1).unwrap();
    let len = if cfg!(debug_assertions) {
        2 * 1024
    } else {
        MAX_OBJECT_BYTES - 1024
    };
    let mut holder = Holder::with_old_payloads(versions, len);
    let Holder {
        dir,
        repo,
        name,
        lease,
    } = &mut holder;
    let before = repo.status().unwrap();
    let spare: RefName = "spare".parse().unwrap();
    let untouched = repo.reference(&spare).unwrap();
    let proposal = read_proposal(repo, name, *lease, 7, 9);
    repo.prove_ref_absence(name, *lease, &path(95))
        .unwrap()
        .verify(lease.revision, &path(95))
        .unwrap();
    let accepted = proposal.apply(repo, name, *lease, "long-receive").unwrap();
    assert_eq!(accepted.before, Some(*lease));
    assert_eq!(
        accepted.after,
        RefValue {
            generation: 2,
            revision: proposal.id()
        }
    );
    assert_eq!(repo.revision(proposal.id()).unwrap(), proposal.child);
    assert_eq!(repo.reference(name).unwrap(), Some(accepted.after));
    repo.verify(accepted.after.revision).unwrap();
    let source = repo.load_root(proposal.child.root).unwrap();
    assert_eq!(
        source.read(proposal.child.root, &proposal.path).unwrap(),
        Entry::File {
            blob: Id::hash(BLOB_KIND, &proposal.bytes).unwrap(),
            executable: true,
        }
    );
    assert_eq!(
        proposal.apply(repo, name, *lease, "long-receive").unwrap(),
        accepted
    );

    // An exact key does not bypass reconstruction from the original base.
    let db = Connection::open(dir.path().join(".avc/store.sqlite")).unwrap();
    let rows = || {
        db.query_row("SELECT count(*) FROM objects", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let count = rows();
    let old = Id::hash(BLOB_KIND, &vec![1; len]).unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
            [old.to_bytes().unwrap().as_slice()]
        )
        .unwrap(),
        1
    );
    let error = proposal
        .apply(repo, name, *lease, "long-receive")
        .unwrap_err();
    assert!(
        error.to_string().contains("object hash mismatch"),
        "{error}"
    );
    let error = repo
        .prove_ref_file(name, accepted.after, &path(7))
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("object hash mismatch"),
        "{error}"
    );
    assert_eq!(
        repo.receipt("long-receive").unwrap(),
        Some(avc::repository::Receipt::Ref(accepted.clone()))
    );
    assert_eq!(repo.reference(name).unwrap(), Some(accepted.after));
    assert_eq!(repo.reference(&spare).unwrap(), untouched);
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(rows(), count);
    assert_eq!(
        fs::read(dir.path().join("live")).unwrap(),
        b"live unselected bytes"
    );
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
        read_proposal(&repo, &name, lease, files[0], 1),
        read_proposal(&repo, &name, lease, files[1], 2),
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

    assert!(matches!(
        repo.prove_ref_file(&name, lease, &path(files[loser])),
        Err(Error::StaleReference {
            expected: 1,
            actual: 2,
            ..
        })
    ));
    let retry = read_proposal(&repo, &name, accepted.after, files[loser], 3);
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
fn racing_batches_require_every_old_binding_on_a_fresh_parent() {
    let Holder {
        dir,
        mut repo,
        name,
        lease,
    } = Holder::new();
    let prepare = |repo: &Repository, base: RefValue, files: [u8; 2]| {
        let paths = files.map(path);
        let packets = repo.prove_ref_files(&name, base, &paths).unwrap();
        let proofs: Vec<_> = packets
            .iter()
            .zip(&paths)
            .map(|(p, path)| {
                VerifiedFilePath::verify(p.revision.root, path, &p.map_payloads).unwrap()
            })
            .collect();
        let mut pair: Vec<_> = packets
            .into_iter()
            .zip(paths)
            .zip(files)
            .map(|((p, path), n)| Proposal::make(base.revision, path, p, n, files[0]))
            .collect();
        let edits: [_; 2] = std::array::from_fn(|i| VerifiedFileEdit {
            proof: &proofs[i],
            expected: &pair[i].expected,
            bytes: &pair[i].bytes,
            executable: true,
        });
        pair[0].child.root = VerifiedFilePath::replace_batch(&edits).unwrap().root();
        pair
    };
    let publish = |repo: &mut Repository, base, pair: &[Proposal], key: &str| {
        repo.receive_file_replacements(
            &name,
            base,
            pair[0].child.clone(),
            &[pair[0].file(), pair[1].file()],
            key,
        )
    };
    let files = [[5, 6], [68, 69]];
    let candidates = files.map(|pair| prepare(&repo, lease, pair));
    let barrier = Barrier::new(2);
    let keys = ["left", "right"];
    let private = tempfile::tempdir().unwrap();
    let save = |pair: &[Proposal], key: &str| {
        repo.save_file_proposal(
            &private.path().join(key),
            &name,
            lease,
            pair[0].child.clone(),
            &[pair[0].file(), pair[1].file()],
            key,
        )
        .unwrap();
    };
    for (pair, key) in candidates.iter().zip(keys) {
        save(pair, key);
    }
    // Exactly one binding will be stale, whichever candidate wins.
    save(&prepare(&repo, lease, [6, 69]), "mixed");
    let results = std::thread::scope(|scope| {
        let jobs: [_; 2] = std::array::from_fn(|i| {
            let mut writer = Repository::open(dir.path()).unwrap();
            let (pair, barrier) = (&candidates[i], &barrier);
            scope.spawn(move || {
                barrier.wait();
                publish(&mut writer, lease, pair, keys[i])
            })
        });
        jobs.map(|job| job.join().unwrap())
    });
    let loser = usize::from(results[0].is_ok());
    let next = results[1 - loser].as_ref().unwrap().after;
    assert!(matches!(
        results[loser],
        Err(Error::StaleReference { actual: 2, .. })
    ));
    assert!(repo.receipt(keys[loser]).unwrap().is_none());
    // A fresh lease alone cannot authorize overwriting even one changed file.
    let mut overlap = prepare(&repo, next, [files[loser][0], files[1 - loser][1]]);
    overlap[1].expected = candidates[1 - loser][1].expected.clone();
    assert!(matches!(
        publish(&mut repo, next, &overlap, "overlap"),
        Err(Error::Source(avc::Error::Stale))
    ));
    assert_eq!(repo.reference(&name).unwrap(), Some(next));
    assert!(repo.receipt("overlap").unwrap().is_none());
    let retry = prepare(&repo, next, files[loser]);
    for (old, new) in candidates[loser].iter().zip(&retry) {
        assert_eq!(old.expected, new.expected);
        assert_eq!(old.bytes, new.bytes);
    }
    drop(repo);
    let mut repo = Repository::open(dir.path()).unwrap();
    let load = |key: &str| SavedFileProposal::open(&private.path().join(key)).unwrap();
    let output = private.path().join("rebased");
    assert!(matches!(
        load("mixed").save_rebased(&repo, &output, next, "mixed-retry"),
        Err(Error::Source(avc::Error::Stale))
    ));
    assert!(
        matches!(load(keys[1-loser]).save_rebased(&repo, &output, next, "duplicate"),
        Err(Error::Invalid(e)) if e.contains("already has a receipt"))
    );
    let lost = load(keys[loser]);
    assert!(
        lost.save_rebased(&repo, &output, next, keys[loser])
            .is_err()
    );
    assert!(lost.save_rebased(&repo, &output, lease, "retry").is_err());
    assert!(!output.exists());
    assert_eq!(
        lost.save_rebased(&repo, &output, next, "retry").unwrap(),
        retry[0].id()
    );
    assert_eq!(load(keys[loser]).base(), lease);
    let rebased = load("rebased");
    assert_eq!(rebased.base(), next);
    assert_eq!(rebased.child(), &retry[0].child);
    assert_eq!(repo.reference(&name).unwrap(), Some(next));
    assert!(repo.receipt("retry").unwrap().is_none());
    let final_tip = rebased.publish(&mut repo).unwrap().after;
    assert_eq!(final_tip.generation, 3);
    repo.verify(final_tip.revision).unwrap();
    let paths: Vec<_> = candidates
        .iter()
        .flatten()
        .map(|p| p.path.clone())
        .collect();
    let packets = repo.prove_ref_files(&name, final_tip, &paths).unwrap();
    for (packet, proposal) in packets.into_iter().zip(candidates.iter().flatten()) {
        assert_eq!(
            packet.verify(final_tip.revision, &proposal.path).unwrap().1,
            proposal.bytes
        );
    }
}

#[test]
fn batch_proofs_are_ordered_standalone_and_publication_is_atomic() {
    let Holder {
        dir,
        mut repo,
        name,
        lease,
    } = Holder::new();
    let selected = repo.status().unwrap();
    let paths = [path(68), path(5), path(6)];
    let fetch = |paths: &[Vec<Vec<u8>>]| repo.prove_ref_files(&name, lease, paths);
    assert!(fetch(&[]).is_err());
    assert!(fetch(&[path(0), path(0)]).is_err());
    assert!(fetch(&[path(1), vec![b"asset-01".to_vec(), b"x".to_vec()]]).is_err());
    assert!(fetch(&[path(0), path(95)]).is_err());
    assert!(matches!(fetch(&vec![path(1); 257]), Err(Error::Limit(_))));
    let packets = fetch(&paths).unwrap();
    let engine = repo.load_root(lease.revision).unwrap();
    let proofs: Vec<_> = packets
        .into_iter()
        .zip(&paths)
        .map(|(packet, p)| {
            assert_eq!(
                packet.map_payloads,
                engine.prove_file_path(packet.revision.root, p).unwrap()
            );
            let (proof, bytes) = packet.verify(lease.revision, p).unwrap();
            let Entry::File { blob, .. } = proof.entry() else {
                panic!()
            };
            assert_eq!(engine.object(*blob).unwrap(), &Object::Blob(bytes));
            proof
        })
        .collect();
    let changes: [_; 3] = std::array::from_fn(|i| VerifiedFileEdit {
        proof: &proofs[i],
        expected: proofs[i].entry(),
        bytes: if i == 0 { b"shared" } else { b"both" },
        executable: i == 2,
    });
    let mut child = read_proposal(&repo, &name, lease, 5, 9).child;
    child.root = VerifiedFilePath::replace_batch(&changes).unwrap().root();
    let mut files: [_; 3] = std::array::from_fn(|i| FileReplacement {
        path: &paths[i],
        expected: changes[i].expected,
        bytes: changes[i].bytes,
        executable: changes[i].executable,
    });
    let key = "three";
    let private = tempfile::tempdir().unwrap();
    let saved_path = private.path().join("batch");
    repo.save_file_proposal(&saved_path, &name, lease, child.clone(), &files, key)
        .unwrap();
    let saved = SavedFileProposal::open(&saved_path).unwrap();
    let before = private.path().join("unpublished");
    saved.export_history_file(&repo, &before).unwrap();
    assert_eq!(saved.replacements().len(), files.len());
    for (got, expected) in saved.replacements().zip(&files) {
        assert_eq!(got.path, expected.path);
        assert_eq!(got.expected, expected.expected);
        assert_eq!(got.executable, expected.executable);
        assert_eq!(got.bytes, expected.bytes);
    }
    let publish = |repo: &mut Repository, files: &[FileReplacement<'_>]| {
        repo.receive_file_replacements(&name, lease, child.clone(), files, key)
    };
    files[2].expected = changes[0].expected;
    assert!(matches!(
        publish(&mut repo, &files),
        Err(Error::Source(avc::Error::Stale))
    ));
    files[2].expected = changes[2].expected;
    assert!(publish(&mut repo, &files[..2]).is_err());
    assert_eq!(repo.reference(&name).unwrap(), Some(lease));
    assert!(repo.receipt(key).unwrap().is_none());
    assert!(repo.load_root(child.root).is_err());
    files.reverse();
    let receipt = publish(&mut repo, &files).unwrap();
    assert_eq!(receipt.after.generation, lease.generation + 1);
    drop(repo);
    let mut repo = Repository::open(dir.path()).unwrap();
    files.reverse();
    assert_eq!(publish(&mut repo, &files).unwrap(), receipt);
    assert_eq!(saved.publish(&mut repo).unwrap(), receipt);
    let after = private.path().join("published");
    saved.export_history_file(&repo, &after).unwrap();
    assert_eq!(fs::read(before).unwrap(), fs::read(after).unwrap());
    assert_eq!(repo.revision(receipt.after.revision).unwrap(), child);
    repo.verify(receipt.after.revision).unwrap();
    assert_eq!(repo.status().unwrap(), selected);
    assert_eq!(
        fs::read(dir.path().join("live")).unwrap(),
        b"live unselected bytes"
    );
    let packets = repo.prove_ref_files(&name, receipt.after, &paths).unwrap();
    for (packet, file) in packets.into_iter().zip(&files) {
        let (proof, bytes) = packet.verify(receipt.after.revision, file.path).unwrap();
        assert_eq!(bytes, file.bytes);
        assert!(matches!(proof.entry(),Entry::File{executable,..} if *executable==file.executable));
    }
    assert!(matches!(
        repo.prove_ref_files(&name, lease, &paths),
        Err(Error::StaleReference { .. })
    ));
}

#[test]
fn ref_file_proof_verifies_exact_revision_path_and_payload() {
    let holder = Holder::new();
    let Holder {
        repo, name, lease, ..
    } = &holder;
    let target = path(7);
    let fetch = || repo.prove_ref_file(name, *lease, &target).unwrap();
    let (verified, bytes) = fetch().verify(lease.revision, &target).unwrap();
    assert_eq!(bytes, vec![7; 1024]);
    assert_eq!(
        verified.entry(),
        &Entry::File {
            blob: Id::hash(BLOB_KIND, &bytes).unwrap(),
            executable: false,
        }
    );
    let spare = "spare".parse().unwrap();
    let other_pin = repo.reference(&spare).unwrap().unwrap().revision;
    assert!(matches!(
        repo.prove_ref_file(&spare, *lease, &target),
        Err(e) if e.to_string().contains("revision does not match the lease")
    ));
    assert!(matches!(
        fetch().verify(other_pin, &target),
        Err(e) if e.to_string().contains("pinned revision")
    ));
    let mut bytes_changed = fetch();
    bytes_changed.bytes[0] ^= 1;
    assert!(matches!(
        bytes_changed.verify(lease.revision, &target),
        Err(e) if e.to_string().contains("blob hash mismatch")
    ));
    let mut map_changed = fetch();
    map_changed.map_payloads[0][0] ^= 1;
    assert!(map_changed.verify(lease.revision, &target).is_err());
    assert!(fetch().verify(lease.revision, &path(8)).is_err());
    assert!(repo.prove_ref_file(name, *lease, &path(95)).is_err());
}

#[test]
fn ref_absence_is_about_the_pinned_revision_not_the_live_name() {
    let mut holder = Holder::new();
    let Holder {
        repo, name, lease, ..
    } = &mut holder;
    // asset-95 exists in the ancestor but not in the pinned tip.
    let target = path(95);
    let proof = repo.prove_ref_absence(name, *lease, &target).unwrap();
    let spare = "spare".parse().unwrap();
    let ancestor = repo.reference(&spare).unwrap().unwrap();
    assert!(repo.prove_ref_absence(&spare, ancestor, &target).is_err());
    assert!(repo.prove_ref_absence(name, *lease, &path(1)).is_err());
    let wrong_pin = repo.prove_ref_absence(name, *lease, &target).unwrap();
    assert!(
        matches!(wrong_pin.verify(ancestor.revision, &target), Err(e) if e.to_string().contains("pinned revision"))
    );

    let before = repo.status().unwrap();
    let next = repo
        .set_reference(name, ancestor.revision, lease.generation, "move")
        .unwrap()
        .after;
    assert!(matches!(
        repo.prove_ref_absence(name, *lease, &target),
        Err(Error::StaleReference {
            expected: 1,
            actual: 2,
            ..
        })
    ));
    assert!(repo.prove_ref_absence(name, next, &target).is_err());
    assert_eq!(
        repo.prove_ref_file(name, next, &target).unwrap().bytes,
        vec![95; 1024]
    );
    proof.verify(lease.revision, &target).unwrap();
    assert_eq!(repo.status().unwrap(), before);
}

#[test]
fn thin_receive_refuses_wrong_preconditions_and_rolls_back_a_denied_receipt() {
    let mut holder = Holder::new();
    let selected = holder.repo.status().unwrap();
    let lease = holder.lease;
    let proposal = read_proposal(&holder.repo, &holder.name, lease, 7, 1);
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
fn thin_receive_retry_reconstructs_without_repairing_stored_child() {
    let mut holder = Holder::new();
    let proposal = read_proposal(&holder.repo, &holder.name, holder.lease, 7, 1);
    let write =
        |repo: &mut Repository| proposal.apply(repo, &holder.name, holder.lease, "file-change");
    let accepted = write(&mut holder.repo).unwrap();
    let db = holder.database();
    let blob = Id::hash(BLOB_KIND, &proposal.bytes).unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
            [blob.to_bytes().unwrap().as_slice()]
        )
        .unwrap(),
        1
    );
    holder.repo.verify(holder.lease.revision).unwrap();
    assert_eq!(write(&mut holder.repo).unwrap(), accepted);
    assert!(
        holder
            .repo
            .verify(proposal.id())
            .unwrap_err()
            .to_string()
            .contains("object hash mismatch")
    );
    assert_eq!(
        holder.repo.reference(&holder.name).unwrap(),
        Some(accepted.after)
    );
}

#[test]
fn thin_receive_does_not_skip_a_damaged_ancestor_outside_the_current_source() {
    let mut holder = Holder::new();
    let proposal = read_proposal(&holder.repo, &holder.name, holder.lease, 7, 1);
    let mut recreates_missing = read_proposal(&holder.repo, &holder.name, holder.lease, 7, 2);
    let packet = holder
        .repo
        .prove_ref_file(&holder.name, holder.lease, &recreates_missing.path)
        .unwrap();
    let (proven, _) = packet
        .verify(holder.lease.revision, &recreates_missing.path)
        .unwrap();
    recreates_missing.bytes = vec![95; 1024];
    recreates_missing.child.root = proven
        .replace(&recreates_missing.expected, &recreates_missing.bytes, true)
        .unwrap()
        .root();
    let private = tempfile::tempdir().unwrap();
    let request = private.path().join("recreate");
    holder
        .repo
        .save_file_proposal(
            &request,
            &holder.name,
            holder.lease,
            recreates_missing.child.clone(),
            &[recreates_missing.file()],
            "recreate",
        )
        .unwrap();
    let saved = SavedFileProposal::open(&request).unwrap();
    let archive = private.path().join("archive");
    let base = holder.repo.revision(holder.lease.revision).unwrap().root;
    let db = holder.database();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    let old_blob = Id::hash(BLOB_KIND, &vec![95; 1024]).unwrap();
    let raw_id = old_blob.to_bytes().unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
            [raw_id.as_slice()]
        )
        .unwrap(),
        1
    );
    holder.repo.load_root(base).unwrap(); // Current source is healthy in isolation.
    assert!(
        saved
            .export_history_file(&holder.repo, &archive)
            .unwrap_err()
            .to_string()
            .contains("object hash mismatch")
    );
    assert!(!archive.exists());
    assert!(matches!(
        holder.repo.prove_ref_files(&holder.name,holder.lease,&[path(5),path(68)]),
        Err(e) if e.to_string().contains("object hash mismatch")
    ));
    assert!(matches!(
        holder.repo.prove_ref_file(&holder.name, holder.lease, &path(7)),
        Err(e) if e.to_string().contains("object hash mismatch")
    ));
    assert!(matches!(
        holder.repo.prove_ref_absence(&holder.name, holder.lease, &path(95)),
        Err(e) if e.to_string().contains("object hash mismatch")
    ));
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

    db.execute_batch("DROP TRIGGER objects_no_delete").unwrap();
    assert_eq!(
        db.execute("DELETE FROM objects WHERE id = ?1", [raw_id.as_slice()])
            .unwrap(),
        1
    );
    assert!(matches!(
        holder.repo.prove_ref_absence(&holder.name, holder.lease, &path(95)),
        Err(Error::MissingObject(id)) if id == old_blob
    ));
    assert!(matches!(
        recreates_missing.apply(&mut holder.repo, &holder.name, holder.lease, "recreate"),
        Err(Error::MissingObject(id)) if id == old_blob
    ));
    assert!(matches!(saved.export_history_file(&holder.repo, &archive),
        Err(Error::MissingObject(id)) if id == old_blob));
    assert!(!archive.exists());
    assert!(holder.repo.receipt("recreate").unwrap().is_none());
    assert_eq!(
        holder.repo.reference(&holder.name).unwrap(),
        Some(holder.lease)
    );
}
