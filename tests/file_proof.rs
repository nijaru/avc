use avc::{
    BLOB_KIND, Entry, Error, Id, MAP_BRANCH_KIND, Object,
    engine::{Edit, Engine, VerifiedFileEdit, VerifiedFilePath, verify_absent_path},
    repository::{Error as RepoError, Repository},
};
use std::sync::Barrier;

fn path(names: &[&[u8]]) -> Vec<Vec<u8>> {
    names.iter().map(|name| name.to_vec()).collect()
}

fn replace_full(
    engine: &mut Engine,
    base: Id,
    path: &[Vec<u8>],
    expected: &Entry,
    bytes: &[u8],
    executable: bool,
) -> Id {
    let blob = engine.blob(bytes.to_vec()).unwrap();
    engine
        .edit(
            base,
            &[Edit {
                path: path.to_vec(),
                expected: expected.clone(),
                value: Entry::File { blob, executable },
            }],
        )
        .unwrap()
}

#[test]
fn exact_file_proof_rewrites_branch_terminals_without_their_siblings() {
    let mut engine = Engine::new();
    let empty = engine.empty().unwrap();
    let blob = engine.blob(b"present".to_vec()).unwrap();
    let file = Entry::File {
        blob,
        executable: true,
    };
    let siblings = |prefix| {
        (0..33).map(move |i| Edit {
            path: vec![format!("{prefix}{i:02}").into_bytes()],
            expected: Entry::Absent,
            value: Entry::Symlink(blob),
        })
    };
    let mut entries = siblings("file").collect::<Vec<_>>();
    entries.push(Edit {
        path: path(&[b"file"]),
        expected: Entry::Absent,
        value: file.clone(),
    });
    let subdir = engine.edit(empty, &entries).unwrap();
    let mut entries = siblings("dir").collect::<Vec<_>>();
    entries.push(Edit {
        path: path(&[b"dir"]),
        expected: Entry::Absent,
        value: Entry::Directory(subdir),
    });
    let base = engine.edit(empty, &entries).unwrap();
    assert_eq!((base.kind, subdir.kind), (MAP_BRANCH_KIND, MAP_BRANCH_KIND));
    let target = path(&[b"dir", b"file"]);
    let nodes = engine.prove_file_path(base, &target).unwrap();
    assert_eq!(nodes.len(), 2, "both components end at branch terminals");

    let verified = VerifiedFilePath::verify(base, &target, &nodes).unwrap();
    assert_eq!(*verified.entry(), file);
    assert_eq!(
        verified.replace(&file, b"present", true).unwrap().root(),
        base
    );
    let replacement = verified.replace(&file, b"present", false).unwrap();
    assert_eq!(replacement.base(), base);
    assert_ne!(replacement.root(), base);
    assert_eq!(
        replacement.root(),
        replace_full(&mut engine, base, &target, &file, b"present", false)
    );

    assert!(matches!(
        verified.replace(&Entry::Absent, b"new", true),
        Err(Error::Stale)
    ));
    assert!(
        matches!(VerifiedFilePath::verify(base, &target, &nodes[..1]), Err(Error::NeedObjects(id)) if id == subdir)
    );
    let mut corrupt = nodes.clone();
    corrupt[1][0] ^= 1;
    assert!(
        matches!(VerifiedFilePath::verify(base, &target, &corrupt), Err(Error::Invalid(message)) if message.contains("hash mismatch"))
    );
    let mut oversized = nodes.clone();
    oversized[0].resize(16 * 1024, 0);
    assert!(matches!(
        VerifiedFilePath::verify(base, &target, &oversized),
        Err(Error::Limit("object payload bytes"))
    ));
    let mut reordered = nodes.clone();
    reordered.swap(0, 1);
    assert!(VerifiedFilePath::verify(base, &target, &reordered).is_err());
    let mut surplus = nodes.clone();
    surplus.push(nodes[1].clone());
    assert!(VerifiedFilePath::verify(base, &target, &surplus).is_err());
    assert!(VerifiedFilePath::verify(replacement.root(), &target, &nodes).is_err());
    assert!(VerifiedFilePath::verify(base, &path(&[b"dir", b"missing"]), &nodes).is_err());
    assert!(engine.prove_file_path(base, &path(&[b"dir00"])).is_err());
    assert!(engine.prove_file_path(base, &path(&[b"dir"])).is_err());
    assert!(engine.prove_file_path(base, &[]).is_err());
}

#[test]
fn batch_rebuilds_shared_routes_but_not_identical_subtrees_at_other_paths() {
    let mut engine = Engine::new();
    let blob = engine.blob(vec![0]).unwrap();
    let file = Entry::File {
        blob,
        executable: false,
    };
    let mut entries: Vec<_> = (0..64)
        .map(|i| (format!("p{i:02}").into_bytes(), file.clone()))
        .collect();
    entries.push((b"p".to_vec(), file.clone()));
    let empty = engine.empty().unwrap();
    let insert = |(name, value)| Edit {
        path: vec![name],
        expected: Entry::Absent,
        value,
    };
    let shared = engine
        .edit(empty, &entries.into_iter().map(insert).collect::<Vec<_>>())
        .unwrap();
    let base = engine
        .edit(
            empty,
            &[b"a", b"b", b"c"].map(|n| insert((n.to_vec(), Entry::Directory(shared)))),
        )
        .unwrap();
    let targets = [
        path(&[b"a", b"p"]),
        path(&[b"a", b"p00"]),
        path(&[b"a", b"p01"]),
        path(&[b"b", b"p00"]),
    ];
    let proof = |root, p: &[Vec<u8>]| {
        VerifiedFilePath::verify(root, p, &engine.prove_file_path(root, p).unwrap()).unwrap()
    };
    let routes = targets.each_ref().map(|p| proof(base, p));
    let foreign = proof(shared, &path(&[b"p"]));
    let bytes = [[1], [2], [3], [4]];
    let mut batch: [_; 4] = std::array::from_fn(|i| VerifiedFileEdit {
        proof: &routes[i],
        expected: &file,
        bytes: &bytes[i],
        executable: i % 2 == 0,
    });
    let full: Vec<_> = targets
        .into_iter()
        .zip(&batch)
        .map(|(path, edit)| Edit {
            path,
            expected: file.clone(),
            value: Entry::File {
                blob: engine.blob(edit.bytes.to_vec()).unwrap(),
                executable: edit.executable,
            },
        })
        .collect();
    let expected = engine.edit(base, &full).unwrap();
    assert_eq!(
        VerifiedFilePath::replace_batch(&batch).unwrap().root(),
        expected
    );
    batch.reverse();
    assert_eq!(
        VerifiedFilePath::replace_batch(&batch).unwrap().root(),
        expected
    );
    assert!(VerifiedFilePath::replace_batch(&[]).is_err());
    batch[1].proof = batch[0].proof;
    assert!(VerifiedFilePath::replace_batch(&batch).is_err());
    batch[1].proof = &foreign;
    assert!(matches!(
        VerifiedFilePath::replace_batch(&batch),
        Err(Error::Stale)
    ));
    batch[1].proof = &routes[2];
    batch[1].expected = &Entry::Absent;
    assert!(matches!(
        VerifiedFilePath::replace_batch(&batch),
        Err(Error::Stale)
    ));
}

#[test]
fn absence_proofs_cover_radix_misses_and_require_every_node_on_the_route() {
    let mut engine = Engine::new();
    let empty = engine.empty().unwrap();
    let file = Entry::File {
        blob: engine.blob(b"present".to_vec()).unwrap(),
        executable: false,
    };
    // A branch with prefix "file", no terminal, children 4/5/6, and sparse
    // child 6. Exercise each way a radix lookup can prove non-membership.
    let edits: Vec<_> = (0x40..=0x60)
        .map(|suffix| Edit {
            path: path(&[&[b'f', b'i', b'l', b'e', suffix]]),
            expected: Entry::Absent,
            value: file.clone(),
        })
        .collect();
    let subdir = engine.edit(empty, &edits).unwrap();
    assert_eq!(subdir.kind, MAP_BRANCH_KIND);
    let base = engine
        .edit(
            empty,
            &[Edit {
                path: path(&[b"dir"]),
                expected: Entry::Absent,
                value: Entry::Directory(subdir),
            }],
        )
        .unwrap();
    for (target, count) in [
        (path(&[b"missing", b"below"]), 1),
        (path(&[b"dir", b"other"]), 2),
        (path(&[b"dir", b"file"]), 2),
        (path(&[b"dir", b"filez"]), 2),
        (path(&[b"dir", b"filea"]), 3),
    ] {
        assert_eq!(engine.read(base, &target).unwrap(), Entry::Absent);
        let nodes = engine.prove_absent_path(base, &target).unwrap();
        assert_eq!(nodes.len(), count);
        verify_absent_path(base, &target, &nodes).unwrap();
        assert!(matches!(
            verify_absent_path(base, &target, &nodes[..count - 1]),
            Err(Error::NeedObjects(_))
        ));
        assert!(VerifiedFilePath::verify(base, &target, &nodes).is_err());
        let mut surplus = nodes.clone();
        surplus.push(nodes[0].clone());
        assert!(
            matches!(verify_absent_path(base, &target, &surplus), Err(Error::Invalid(e)) if e.contains("surplus"))
        );
        let mut corrupt = nodes;
        corrupt[count - 1][0] ^= 1;
        assert!(
            matches!(verify_absent_path(base, &target, &corrupt), Err(Error::Invalid(e)) if e.contains("hash mismatch"))
        );
    }
    for target in [
        path(&[b"dir"]),
        path(&[b"dir", b"file@"]),
        path(&[b"dir", b"file@", b"blocked"]),
    ] {
        assert!(engine.prove_absent_path(base, &target).is_err());
    }
    let existing = path(&[b"dir", b"file@"]);
    let nodes = engine.prove_file_path(base, &existing).unwrap();
    assert!(verify_absent_path(base, &existing, &nodes).is_err());
    assert!(
        matches!(verify_absent_path(base, &path(&[b"dir", b"file@", b"blocked"]), &nodes), Err(Error::Invalid(e)) if e.contains("non-directory ancestor"))
    );
    assert!(engine.prove_absent_path(base, &[]).is_err());
}

#[test]
fn thin_edit_matches_complete_holder_and_is_published_only_under_its_cas() {
    let project = tempfile::tempdir().unwrap();
    let live = project.path().join("live");
    std::fs::write(&live, b"not the selected source").unwrap();
    let mut repo = Repository::init(project.path()).unwrap();
    let mut seed = Engine::new();
    let empty = seed.empty().unwrap();
    let payload = |i: u32| i.to_le_bytes().repeat(256);
    let mut entries = Vec::new();
    for i in 0..4096 {
        entries.push(Edit {
            path: vec![format!("asset-{i:04}").into_bytes()],
            expected: Entry::Absent,
            value: Entry::File {
                blob: seed.blob(payload(i)).unwrap(),
                executable: false,
            },
        });
    }
    let base = seed.edit(empty, &entries).unwrap();
    drop(entries);
    let pin = repo.commit_source(&seed, base, 0, "seed").unwrap().after;
    drop(seed);
    let (selected, holder) = repo.load().unwrap();
    assert_eq!(selected, pin);
    let paths = [path(&[b"asset-0065"]), path(&[b"asset-2049"])];
    let bytes: [&[u8]; 2] = [b"left\xff", b"right\0"];
    let proposals: [_; 2] = std::array::from_fn(|i| {
        let packets = holder.prove_file_path(pin.root, &paths[i]).unwrap();
        assert!(packets.iter().map(Vec::len).sum::<usize>() < 8 * 1024);
        let thin = VerifiedFilePath::verify(pin.root, &paths[i], &packets).unwrap();
        let expected = thin.entry().clone();
        // Byte material from the holder's scoped read is verified separately.
        let Entry::File {
            blob,
            executable: false,
        } = expected
        else {
            panic!("fixture binding")
        };
        let Object::Blob(old) = holder.object(blob).unwrap() else {
            panic!("fixture payload")
        };
        assert_eq!(*old, payload([65, 2049][i]));
        assert_eq!(Id::hash(BLOB_KIND, old).unwrap(), blob);
        let condition = thin.replace(&expected, bytes[i], true).unwrap();
        assert_eq!(condition.base(), pin.root);
        (expected, condition.root())
    });
    assert_eq!(repo.status().unwrap(), pin);
    for (_, root) in &proposals {
        assert!(repo.load_root(*root).is_err());
    }
    drop(holder);

    // Complete holder replays the witnessed intent and checks its root against
    // the thin proposal. Only the normal fully verifying source CAS publishes.
    let barrier = Barrier::new(2);
    let keys = ["left", "right"];
    let results = std::thread::scope(|scope| {
        let handles: [_; 2] = std::array::from_fn(|i| {
            let mut writer = Repository::open(project.path()).unwrap();
            let mut engine = writer.load_root(pin.root).unwrap();
            let barrier = &barrier;
            let path = &paths[i];
            let (expected, proposed) = &proposals[i];
            scope.spawn(move || {
                let root = replace_full(&mut engine, pin.root, path, expected, bytes[i], true);
                assert_eq!(root, *proposed);
                barrier.wait();
                writer.commit_source(&engine, root, pin.generation, keys[i])
            })
        });
        handles.map(|handle| handle.join().unwrap())
    });
    let winner = usize::from(results[0].is_err());
    let loser = 1 - winner;
    let accepted = results[winner].as_ref().unwrap();
    assert!(matches!(
        results[loser],
        Err(RepoError::Stale {
            expected: 1,
            actual: 2
        })
    ));
    assert_eq!(repo.status().unwrap(), accepted.after);
    assert!(repo.receipt(keys[loser]).unwrap().is_none());
    assert!(repo.load_root(proposals[loser].1).is_err());

    // Refresh against the winner's exact root. The disjoint witness still
    // matches; the old proof cannot be used at the new pin.
    let (current, mut holder) = repo.load().unwrap();
    let changed = holder
        .prove_file_path(current.root, &paths[winner])
        .unwrap();
    let refreshed = VerifiedFilePath::verify(current.root, &paths[winner], &changed).unwrap();
    assert!(matches!(
        refreshed.replace(&proposals[winner].0, b"overwrite", false),
        Err(Error::Stale)
    ));
    let new_nodes = holder.prove_file_path(current.root, &paths[loser]).unwrap();
    assert!(VerifiedFilePath::verify(pin.root, &paths[loser], &new_nodes).is_err());
    let retry = VerifiedFilePath::verify(current.root, &paths[loser], &new_nodes).unwrap();
    let expected = &proposals[loser].0;
    let candidate = retry.replace(expected, bytes[loser], true).unwrap();
    let completed = replace_full(
        &mut holder,
        current.root,
        &paths[loser],
        expected,
        bytes[loser],
        true,
    );
    assert_eq!(completed, candidate.root());
    repo.commit_source(&holder, completed, current.generation, keys[loser])
        .unwrap();
    let (after, stored) = repo.load().unwrap();
    for i in 0..2 {
        let Entry::File {
            blob,
            executable: true,
        } = stored.read(after.root, &paths[i]).unwrap()
        else {
            panic!("file not published")
        };
        assert_eq!(
            *stored.object(blob).unwrap(),
            Object::Blob(bytes[i].to_vec())
        );
    }
    assert_eq!(std::fs::read(live).unwrap(), b"not the selected source");
}

#[test]
fn a_valid_file_proof_does_not_authorize_admission_over_damaged_off_path_bytes() {
    let project = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(project.path()).unwrap();
    let mut holder = Engine::new();
    let empty = holder.empty().unwrap();
    let target = path(&[b"target"]);
    let sibling = path(&[b"sibling"]);
    let base = replace_full(
        &mut holder,
        empty,
        &target,
        &Entry::Absent,
        b"old file",
        false,
    );
    let base = replace_full(
        &mut holder,
        base,
        &sibling,
        &Entry::Absent,
        b"other file",
        false,
    );
    let pin = repo.commit_source(&holder, base, 0, "seed").unwrap().after;
    let nodes = holder.prove_file_path(pin.root, &target).unwrap();
    let verified = VerifiedFilePath::verify(base, &target, &nodes).unwrap();
    let proposed = verified
        .replace(verified.entry(), b"candidate", false)
        .unwrap();
    let candidate = replace_full(
        &mut holder,
        base,
        &target,
        verified.entry(),
        b"candidate",
        false,
    );
    assert_eq!(candidate, proposed.root());

    let db = rusqlite::Connection::open(project.path().join(".avc/store.sqlite")).unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    let id = Id::hash(BLOB_KIND, b"other file")
        .unwrap()
        .to_bytes()
        .unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
            [id.as_slice()]
        )
        .unwrap(),
        1
    );
    let error = repo
        .commit_source(&holder, candidate, pin.generation, "receive-file")
        .unwrap_err();
    assert!(
        error.to_string().contains("object hash mismatch"),
        "{error}"
    );
    assert_eq!(repo.status().unwrap(), pin);
    assert!(repo.receipt("receive-file").unwrap().is_none());
    let installed: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM objects WHERE id = ?1)",
            [candidate.to_bytes().unwrap().as_slice()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!installed);
}
