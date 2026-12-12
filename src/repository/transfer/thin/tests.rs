use super::*;

struct Fixture {
    _dir: tempfile::TempDir,
    repo: Repository,
    other: Repository,
    name: RefName,
    lease: RefValue,
    old: Id,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(dir.path()).unwrap();
        let mut engine = Engine::new();
        let mut old = None;
        for (i, bytes) in [b"old", b"tip"].into_iter().enumerate() {
            let blob = engine.blob(bytes.to_vec()).unwrap();
            old.get_or_insert(blob);
            let root = engine
                .directory(vec![(
                    b"f".to_vec(),
                    Entry::File {
                        blob,
                        executable: false,
                    },
                )])
                .unwrap();
            repo.commit_source(&engine, root, 2 * i as u64, &format!("save{i}"))
                .unwrap();
            repo.commit("Test", "base", 2 * i as u64 + 1, &format!("commit{i}"))
                .unwrap();
        }
        let tip = repo.status().unwrap().revision.unwrap();
        let name = "tip".parse().unwrap();
        let lease = repo.set_reference(&name, tip, 0, "name").unwrap().after;
        let other = Repository::open(dir.path()).unwrap();
        Self {
            _dir: dir,
            repo,
            other,
            name,
            lease,
            old: old.unwrap(),
        }
    }
}

#[test]
fn read_snapshot_survives_ref_move_but_does_not_reserve_a_write() {
    let Fixture {
        _dir,
        repo,
        mut other,
        name,
        lease,
        ..
    } = Fixture::new();
    let path = [b"f".to_vec()];
    let proof = repo
        .with_proof_snapshot(&name, lease, |row, revision| {
            let parent = revision.parents[0];
            other.set_reference(&name, parent, lease.generation, "move")?;
            let mut total = 0;
            let (entry, map_payloads) = proof_route(row, revision.root, &path, &mut total)?;
            let Entry::File { blob, .. } = entry else {
                panic!()
            };
            let bytes = query_payload(row, blob, |raw| Ok(raw.to_vec()))?.unwrap();
            Ok(RefFileProof {
                revision,
                map_payloads,
                bytes,
            })
        })
        .unwrap();
    assert_eq!(proof.verify(lease.revision, &path).unwrap().1, b"tip");
    assert!(matches!(
        repo.prove_ref_file(&name, lease, &path),
        Err(Error::StaleReference { .. })
    ));
    assert!(other.receipt("move").unwrap().is_some());
}

#[derive(Clone, Copy, Debug)]
enum Interleave {
    Move,
    Unrelated,
    Identical,
    Damage,
    Persistent,
}

#[test]
fn promotion_restarts_with_new_evidence_but_never_a_new_lease() {
    use Interleave::*;
    for event in [Move, Unrelated, Identical, Damage, Persistent] {
        let Fixture {
            _dir,
            mut repo,
            mut other,
            name,
            lease,
            old,
        } = Fixture::new();
        let path = [b"f".to_vec()];
        let (proof, _) = repo
            .prove_ref_file(&name, lease, &path)
            .unwrap()
            .verify(lease.revision, &path)
            .unwrap();
        let files = [FileReplacement {
            path: &path,
            expected: proof.entry(),
            bytes: b"new",
            executable: true,
        }];
        let mut child = repo.revision(lease.revision).unwrap();
        child.parents = vec![lease.revision];
        child.root = proof.replace(proof.entry(), b"new", true).unwrap().root();
        let request = FileRequest::new(&name, lease, child, &files, "publish").unwrap();
        if matches!(event, Damage) {
            other
                .connection
                .execute_batch("DROP TRIGGER objects_no_update")
                .unwrap();
        }
        let mut count = 0;
        let result = repo.publish_files(&request, || {
            count += 1;
            if count > 1 && !matches!(event, Persistent) {
                return;
            }
            match event {
                Move => {
                    other
                        .set_reference(&name, lease.revision, 1, "moved")
                        .unwrap();
                }
                Unrelated | Persistent => {
                    other
                        .set_reference(
                            &"other".parse().unwrap(),
                            lease.revision,
                            count - 1,
                            &format!("other{count}"),
                        )
                        .unwrap();
                }
                Identical => {
                    other.publish_files(&request, || {}).unwrap();
                }
                Damage => {
                    assert_eq!(
                        other
                            .connection
                            .execute(
                                "UPDATE objects SET payload=zeroblob(length) WHERE id=?1",
                                [old.to_bytes().unwrap().as_slice()]
                            )
                            .unwrap(),
                        1
                    );
                }
            }
        });
        let after = repo.reference(&name).unwrap().unwrap();
        let receipt = repo.receipt("publish").unwrap();
        match event {
            Unrelated | Identical => {
                let got = result.unwrap();
                assert_eq!(after, got.after);
                assert_eq!(after.generation, 2);
                assert_eq!(after.revision, request.revision);
                assert_eq!(receipt, Some(Receipt::Ref(got)));
                repo.verify(after.revision).unwrap();
                continue;
            }
            Move => assert!(matches!(
                result,
                Err(Error::StaleReference { actual: 2, .. })
            )),
            Damage => assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("object hash mismatch")
            ),
            Persistent => {
                assert_eq!(count, 2);
                assert!(matches!(result, Err(Error::PublicationBusy)));
            }
        }
        assert_eq!(after.revision, lease.revision);
        assert!(receipt.is_none());
        assert!(matches!(
            repo.revision(request.revision),
            Err(Error::MissingObject(_))
        ));
        if matches!(event, Persistent) {
            assert_eq!(
                repo.publish_files(&request, || {}).unwrap().after.revision,
                request.revision
            );
        }
    }
}
