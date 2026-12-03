use super::*;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn linear_import_matches_eager_sources_and_authenticates_shared_blob_copies() {
    #[derive(Default)]
    struct Scratch {
        objects: BTreeMap<Id, Vec<u8>>,
        commits: Vec<(GitOid, Id)>,
        damaged_copy: bool,
        reads: usize,
    }
    impl LinearSink for Scratch {
        fn stage_commit(&mut self, commit: GitCommit, root: Id) -> Result<()> {
            self.commits.push((commit.oid, root));
            Ok(())
        }
        fn stage_object(&mut self, id: Id, object: &Object) -> Result<()> {
            let bytes = object.encode()?;
            if let Some(old) = self.objects.insert(id, bytes.clone()) {
                assert_eq!(old, bytes);
            }
            Ok(())
        }
        fn blob(&mut self, id: Id) -> Result<Vec<u8>> {
            self.reads += 1;
            let mut bytes = self.objects[&id].clone();
            if self.damaged_copy {
                bytes[0] ^= 1;
            }
            Ok(bytes)
        }
    }

    let repo = StagedGit::init().unwrap();
    let store = &repo.store;
    let empty = store.hash(Kind::Tree, b"", true).unwrap();
    let data = store.hash(Kind::Blob, b"\0\xff\x80\n", true).unwrap();
    let link = store.hash(Kind::Blob, b"asset", true).unwrap();
    let snapshot = |mode| {
        let entries = [
            (b"alias".as_slice(), Mode::File, data),
            (b"asset", mode, data),
            (b"empty", Mode::Directory, empty),
            (b"link", Mode::Symlink, link),
        ]
        .map(|(name, mode, oid)| GitTreeEntry {
            name: name.to_vec(),
            mode,
            oid,
        });
        store
            .hash(Kind::Tree, &encode_tree(&entries).unwrap(), true)
            .unwrap()
    };
    let commit = |tree: GitOid, previous: Option<GitOid>| {
        let parent = previous.map_or_else(String::new, |oid| format!("parent {}\n", oid.hex()));
        let identity = "Author <author@example.test> 1700000000 +0000";
        let raw = format!(
            "tree {}\n{parent}author {identity}\ncommitter {identity}\n\nSnapshot\n",
            tree.hex()
        )
        .into_bytes();
        let oid = store.hash(Kind::Commit, &raw, true).unwrap();
        GitCommit::decode(oid, raw).unwrap()
    };
    let base = commit(empty, None);
    let one_tree = snapshot(Mode::File);
    let two_tree = snapshot(Mode::Executable);
    let one = commit(one_tree, Some(base.oid));
    let same = commit(one_tree, Some(one.oid));
    let two = commit(two_tree, Some(same.oid));
    let tip = commit(empty, Some(two.oid));

    let mut expected = BTreeMap::new();
    let [one_root, two_root] = [one_tree, two_tree].map(|tree| {
        let (root, source) = store.read_source(tree).unwrap();
        expected.extend(source.objects().map(|(id, o)| (id, o.encode().unwrap())));
        root
    });
    let tip_root = store.read_source(empty).unwrap().0;
    assert_ne!(one_root, two_root);
    let mut scratch = Scratch::default();
    store
        .import_linear(base.oid, &tip, tip_root, &mut scratch)
        .unwrap();
    assert_eq!(scratch.objects, expected);
    assert_eq!(scratch.reads, 2); // Each Git blob once in the second distinct tree.
    assert_eq!(
        scratch.commits,
        [
            (one.oid, one_root),
            (same.oid, one_root),
            (two.oid, two_root),
            (tip.oid, tip_root),
        ]
    );

    let mut scratch = Scratch {
        damaged_copy: true,
        ..Scratch::default()
    };
    let err = store
        .import_linear(base.oid, &tip, tip_root, &mut scratch)
        .unwrap_err();
    assert!(err.to_string().contains("object hash mismatch"), "{err}");
    assert_eq!(scratch.commits, [(one.oid, one_root), (same.oid, one_root)]);
}

#[test]
fn exact_budget_boundaries_do_not_mutate_on_refusal() {
    let mut budget = Budget {
        bytes: MAX_CLOSURE_BYTES - MAX_OBJECT_BYTES,
        objects: MAX_OBJECTS - 1,
    };
    budget.add(MAX_OBJECT_BYTES).unwrap();
    assert_eq!(budget.bytes, MAX_CLOSURE_BYTES);
    assert_eq!(budget.objects, MAX_OBJECTS);
    assert!(budget.add(0).is_err());
    assert!(Budget::default().add(MAX_OBJECT_BYTES + 1).is_err());
    let mut budget = Budget {
        bytes: MAX_CLOSURE_BYTES,
        objects: 0,
    };
    assert!(budget.add(1).is_err());
    assert_eq!(budget.objects, 0);
}

#[test]
fn expanded_depth_path_and_entry_limits() {
    let mut bounds = Bounds::default();
    bounds
        .entry(
            b"x",
            Bounds {
                entries: MAX_ENTRIES - 1,
                depth: 255,
                path: 4094,
            },
        )
        .unwrap();
    assert_eq!(bounds.entries, MAX_ENTRIES);
    assert_eq!(bounds.depth, 256);
    assert_eq!(bounds.path, 4096);
    assert!(Bounds::default().entry(b"x", bounds).is_err());
    assert!(
        Bounds::default()
            .entry(
                b"long",
                Bounds {
                    path: 4096,
                    depth: 1,
                    ..Bounds::default()
                }
            )
            .is_err()
    );
}

#[test]
fn bulk_directory_checks_logical_names_values_and_bounds() {
    let mut engine = Engine::new();
    let blob = engine.blob(b"file".to_vec()).unwrap();
    let file = Entry::File {
        blob,
        executable: false,
    };
    let count = engine.object_count();
    for entries in [
        vec![(b"..".to_vec(), file.clone())],
        vec![
            (b"same".to_vec(), file.clone()),
            (b"same".to_vec(), file.clone()),
        ],
        vec![(b"absent".to_vec(), Entry::Absent)],
        vec![(b"wrong-type".to_vec(), Entry::Directory(blob))],
    ] {
        assert!(engine.directory(entries).is_err());
        assert_eq!(engine.object_count(), count);
    }
    let empty = engine.directory(vec![]).unwrap();
    assert_eq!(empty, engine.empty().unwrap());
    let child = engine.directory(vec![(b"file".to_vec(), file)]).unwrap();
    let parent = engine
        .directory(vec![(b"dir".to_vec(), Entry::Directory(child))])
        .unwrap();
    assert_eq!(
        engine
            .read(parent, &[b"dir".to_vec(), b"file".to_vec()])
            .unwrap(),
        Entry::File {
            blob,
            executable: false
        }
    );
    engine.verify(parent, limits()).unwrap();
    let mut depth_root = child;
    for _ in 0..255 {
        depth_root = engine
            .directory(vec![(b"d".to_vec(), Entry::Directory(depth_root))])
            .unwrap();
    }
    let count = engine.object_count();
    assert!(
        engine
            .directory(vec![(b"d".to_vec(), Entry::Directory(depth_root))])
            .is_err()
    );
    assert_eq!(engine.object_count(), count);
}

#[test]
fn commit_required_headers_utf8_and_committer_raw_metadata() {
    let oid: GitOid = "0123456789012345678901234567890123456789".parse().unwrap();
    let base = b"tree 0123456789012345678901234567890123456789\nauthor A <a> 0 +0000\ncommitter Non-UTF8 \xff <c> 1 -0000\n\nexact\n";
    let commit = parse_commit(oid, base.to_vec()).unwrap();
    assert_eq!(commit.raw, base);
    assert_eq!(commit.author, "A <a>");
    assert_eq!(commit.time_ns, 1_000_000_000);
    assert_eq!(commit.message.as_bytes(), b"exact\n");
    let mut with_nul = base.to_vec();
    with_nul.push(0);
    assert!(parse_commit(oid, with_nul).is_err());
    for header in [
        b"tree 0123456789012345678901234567890123456789".as_slice(),
        b"author A <a> 0 +0000",
        b"committer C <c> 0 +0000",
    ] {
        let mut raw = header.to_vec();
        raw.push(b'\n');
        raw.extend_from_slice(base);
        assert!(parse_commit(oid, raw).is_err());
    }
    for raw in [
        b"tree 0123456789012345678901234567890123456789\n\nm".as_slice(),
        b"author A <a> 0 +0000\ncommitter C <c> 0 +0000\n\nm",
    ] {
        assert!(parse_commit(oid, raw.to_vec()).is_err());
    }
}
