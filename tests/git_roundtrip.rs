//! Stock Git is the independent oracle for object framing, trees and ancestry.
use avc::{
    Entry, Id, Object,
    engine::{Edit, Engine, MergeBudget},
    git::{GitOid, GitUpstream},
    repository::{
        Error, FileReplacement, GitPushObservation, GitPushResult, Operation, Receipt, RefName,
        RefOperation, Repository,
    },
};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[path = "support/git_https.rs"]
mod https;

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
fn counts(dir: &Path) -> (i64, i64, i64) {
    let db = rusqlite::Connection::open(dir.join(".avc/store.sqlite")).unwrap();
    db.query_row("SELECT (SELECT count(*) FROM objects), (SELECT count(*) FROM git_origins), (SELECT count(*) FROM operations)", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap()
}
fn commit_bytes(tree: &str, parent: Option<&str>, message: &[u8]) -> Vec<u8> {
    let mut bytes = format!("tree {tree}\n{}author Original <author@example.test> 1700000000 -0230\ncommitter Collector <collector@example.test> 1700000001 +0545\nencoding UTF-8\n\n", parent.map(|id| format!("parent {id}\n")).unwrap_or_default()).into_bytes();
    bytes.extend_from_slice(message);
    bytes
}
struct Fixture {
    _temp: tempfile::TempDir,
    git: PathBuf,
    commit: GitOid,
    raw: Vec<u8>,
    entries: Vec<(Vec<u8>, bool, bool, Vec<u8>)>,
    listing: Vec<u8>,
    tree: String,
}
impl Fixture {
    fn new() -> Self {
        Self::with_raw_name(true)
    }

    fn with_raw_name(include_raw_name: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("foreign.git");
        git(temp.path(), &["init", "--bare", dir.to_str().unwrap()], b"");
        let mut entries = vec![
            (b"README".to_vec(),false,false,b"line one\r\nline two\n".to_vec()),
            (b"bin".to_vec(),false,false,vec![0,255,1,13,10]),
            (b"run".to_vec(),true,false,b"#!/bin/sh\nexit 0\n".to_vec()),
            (b"link".to_vec(),false,true,b"README".to_vec()),
            (b"lfs".to_vec(),false,false,b"version https://git-lfs.github.com/spec/v1\noid sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nsize 123456789\n".to_vec()),
            (vec![255],false,false,b"raw name".to_vec()),
            (b"a.c".to_vec(),false,false,b"directory-prefix sort".to_vec()),
        ];
        if !include_raw_name {
            entries.retain(|(name, ..)| std::str::from_utf8(name).is_ok());
        }
        let mut listing = Vec::new();
        for (name, exec, link, bytes) in &entries {
            let oid = hash(&dir, "blob", bytes);
            listing.extend_from_slice(
                format!(
                    "{} blob {oid}\t",
                    if *link {
                        "120000"
                    } else if *exec {
                        "100755"
                    } else {
                        "100644"
                    }
                )
                .as_bytes(),
            );
            listing.extend_from_slice(name);
            listing.push(0);
        }
        let nested = hash(&dir, "blob", b"nested");
        let subtree = text(git(
            &dir,
            &["mktree", "-z"],
            format!("100644 blob {nested}\tnested\0").as_bytes(),
        ));
        listing.extend_from_slice(format!("040000 tree {subtree}\ta\0").as_bytes());
        let tree = text(git(&dir, &["mktree", "-z"], &listing));
        let base_tree = text(git(&dir, &["mktree"], b""));
        let parent = hash(
            &dir,
            "commit",
            &commit_bytes(&base_tree, None, b"older Git history\n"),
        );
        let raw = commit_bytes(
            &tree,
            Some(&parent),
            "import \u{03bb}\n\nExact terminal bytes".as_bytes(),
        );
        let commit: GitOid = hash(&dir, "commit", &raw).parse().unwrap();
        git(
            &dir,
            &[
                "update-ref",
                "refs/heads/main",
                &commit.to_string().replace("sha1:", ""),
            ],
            b"",
        );
        Self {
            _temp: temp,
            git: dir,
            commit,
            raw,
            entries,
            listing,
            tree,
        }
    }
    fn advance(&self) -> GitOid {
        let blob = hash(&self.git, "blob", b"upstream only\n");
        let mut listing = self.listing.clone();
        listing.extend_from_slice(format!("100644 blob {blob}\tupstream\0").as_bytes());
        let tree = text(git(&self.git, &["mktree", "-z"], &listing));
        let prior = self.commit.to_string().replace("sha1:", "");
        let oid = hash(
            &self.git,
            "commit",
            &commit_bytes(&tree, Some(&prior), b"Advance upstream\n"),
        );
        git(
            &self.git,
            &["update-ref", "refs/heads/main", &oid, &prior],
            b"",
        );
        oid.parse().unwrap()
    }

    fn native(&self) -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("live"), b"untouched").unwrap();
        let mut repo = Repository::init(dir.path()).unwrap();
        repo.import_git(&self.git, self.commit, "origin").unwrap();
        (dir, repo)
    }
}
fn put(repo: &mut Repository, key: &str, name: &[u8], bytes: &[u8]) {
    let (selected, mut engine) = repo.load().unwrap();
    let path = vec![name.to_vec()];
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
fn author(repo: &mut Repository, who: &str, key: &str) -> Id {
    repo.commit(who, key, repo.status().unwrap().generation, key)
        .unwrap()
        .after
        .revision
        .unwrap()
}
#[test]
fn exchange_pinned_lightweight_tags_without_moving_either_branch() {
    let f = Fixture::new();
    let (native, mut repo) = f.native();
    let original = repo.status().unwrap();
    let source_oid = f.commit.to_string().replace("sha1:", "");
    let target = f._temp.path().join("publish.git");
    git(
        f._temp.path(),
        &[
            "clone",
            "--bare",
            f.git.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
        b"",
    );
    git(
        &f.git,
        &["update-ref", "refs/tags/release/v1", &source_oid],
        b"",
    );
    let annotation = format!(
        "object {source_oid}\ntype commit\ntag annotated\ntagger Author <author@example.test> 1700000000 +0000\n\nannotation\n"
    );
    let tag_object = hash(&f.git, "tag", annotation.as_bytes());
    git(
        &f.git,
        &["update-ref", "refs/tags/annotated", &tag_object],
        b"",
    );
    git(
        &f.git,
        &["symbolic-ref", "refs/tags/alias", "refs/heads/main"],
        b"",
    );
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(native.path())
            .args(args)
            .output()
            .unwrap()
    };
    let import = |name: &str, dir: &Path, oid: &str, key: &str| {
        cli(&[
            "--experimental",
            "git",
            "import-tag",
            name,
            "--git-dir",
            dir.to_str().unwrap(),
            "--commit",
            oid,
            "--request-key",
            key,
        ])
    };
    for (name, oid) in [
        ("annotated", source_oid.as_str()),
        ("annotated", tag_object.as_str()),
        ("alias", source_oid.as_str()),
    ] {
        let result = import(name, &f.git, oid, "bad-tag");
        assert!(!result.status.success(), "{result:?}");
        assert!(repo.receipt("bad-tag").unwrap().is_none());
    }
    let result = import("release/v1", &f.git, &source_oid, "import-release");
    assert!(result.status.success(), "{result:?}");
    let revision = repo
        .reference(&"tags/release/v1".parse().unwrap())
        .unwrap()
        .unwrap()
        .revision;
    assert_eq!(revision, original.revision.unwrap());
    assert_eq!(
        repo.git_origin(revision).unwrap().unwrap().raw_commit,
        f.raw
    );
    f.advance();
    assert_eq!(
        import(
            "release/v1",
            &f._temp.path().join("missing.git"),
            &source_oid,
            "import-release"
        )
        .stdout,
        result.stdout
    );
    assert_eq!(repo.status().unwrap(), original);
    assert_eq!(fs::read(native.path().join("live")).unwrap(), b"untouched");

    let export = |name: &str| {
        cli(&[
            "--experimental",
            "git",
            "export-tag",
            name,
            "--git-dir",
            target.to_str().unwrap(),
        ])
    };
    let result = export("release/v1");
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        text(git(&target, &["rev-parse", "refs/tags/release/v1"], b"")),
        source_oid
    );
    let exists = export("release/v1");
    assert!(
        !exists.status.success()
            && String::from_utf8_lossy(&exists.stderr).contains("already exists"),
        "{exists:?}"
    );
    git(
        &target,
        &["symbolic-ref", "refs/tags/v2", "refs/heads/missing"],
        b"",
    );
    put(&mut repo, "native-edit", b"README", b"native release");
    let native_tip = author(&mut repo, "Author <native@example.test>", "native-release");
    let v2: RefName = "tags/v2".parse().unwrap();
    repo.create_tag(&v2, native_tip, "v2").unwrap();
    assert!(!export("v2").status.success());
    assert_eq!(
        git(&target, &["symbolic-ref", "refs/tags/v2"], b""),
        b"refs/heads/missing\n"
    );
    git(&target, &["symbolic-ref", "--delete", "refs/tags/v2"], b"");
    let result = export("v2");
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        text(git(&target, &["rev-parse", "refs/tags/v2^"], b"")),
        source_oid
    );
    assert_eq!(
        git(&target, &["show", "refs/tags/v2:README"], b""),
        b"native release"
    );
    assert_eq!(
        text(git(&target, &["rev-parse", "refs/heads/main"], b"")),
        source_oid
    );
    git(&target, &["fsck", "--strict"], b"");
    assert_eq!(repo.status().unwrap().revision, Some(native_tip));
}

#[test]
fn native_born_history_exports_into_empty_git_and_restores_without_private_origins() {
    let native = tempfile::tempdir().unwrap();
    let targets = tempfile::tempdir().unwrap();
    let target = targets.path().join("first.git");
    git(
        targets.path(),
        &["init", "--bare", target.to_str().unwrap()],
        b"",
    );
    let mut repo = Repository::init(native.path()).unwrap();
    let root = author(&mut repo, "Native <native@example.test>", "empty root");
    put(&mut repo, "source", b"binary", &[0, 255, 13, 10]);
    let head = author(&mut repo, "Native <native@example.test>", "child");
    let selected = repo.status().unwrap();
    let before = counts(native.path());
    let candidate = repo.export_git(&target, head).unwrap();
    let oid = candidate.to_string().replace("sha1:", "");
    let parent = text(git(&target, &["rev-parse", &format!("{oid}^")], b""));
    assert_eq!(
        text(git(&target, &["show", "-s", "--format=%P", &parent], b"")),
        ""
    );
    assert_eq!(text(git(&target, &["rev-list", "--count", &oid], b"")), "2");
    assert_eq!(
        git(&target, &["show", &format!("{oid}:binary")], b""),
        [0, 255, 13, 10]
    );
    assert_eq!(
        text(git(
            &target,
            &["rev-parse", &format!("{parent}^{{tree}}")],
            b""
        )),
        text(git(&target, &["mktree"], b""))
    );
    git(
        &target,
        &["fsck", "--strict", "--no-reflogs", "--no-dangling", &oid],
        b"",
    );
    assert_eq!(text(git(&target, &["for-each-ref"], b"")), "");
    assert_eq!(
        repo.export_git(&target, root)
            .unwrap()
            .to_string()
            .replace("sha1:", ""),
        parent
    );
    assert_eq!(repo.export_git(&target, head).unwrap(), candidate);
    assert!(repo.git_origins(head).unwrap().is_empty());
    assert_eq!(repo.status().unwrap(), selected);
    assert_eq!(counts(native.path()), before);

    // Derived Git mappings neither become origins nor prevent portable native history.
    let mut portable = Vec::new();
    repo.export_history(&mut portable).unwrap();
    let restored = tempfile::tempdir().unwrap();
    let mut restored_repo = Repository::init(restored.path()).unwrap();
    restored_repo
        .import_history(portable.as_slice(), "restore")
        .unwrap();
    let second = targets.path().join("second.git");
    git(
        targets.path(),
        &["init", "--bare", second.to_str().unwrap()],
        b"",
    );
    assert_eq!(restored_repo.export_git(&second, head).unwrap(), candidate);
    assert_eq!(objects(&second), objects(&target));

    // Audit headers are not proof of native ancestry when the candidate is reimported.
    let reimported = tempfile::tempdir().unwrap();
    let mut reimported_repo = Repository::init(reimported.path()).unwrap();
    let imported = reimported_repo
        .import_git(&target, candidate, "foreign")
        .unwrap();
    assert_eq!(imported.after.root, selected.root);
    assert_ne!(imported.after.revision, Some(head));
    let anchor = imported.after.revision.unwrap();
    assert!(reimported_repo.revision(anchor).unwrap().parents.is_empty());
    assert_eq!(
        reimported_repo.git_origin(anchor).unwrap().unwrap().parents,
        vec![parent.parse().unwrap()]
    );
}

#[test]
fn native_born_invalid_ancestor_refuses_before_any_git_write() {
    let native = tempfile::tempdir().unwrap();
    let targets = tempfile::tempdir().unwrap();
    let target = targets.path().join("target.git");
    git(
        targets.path(),
        &["init", "--bare", target.to_str().unwrap()],
        b"",
    );
    let mut repo = Repository::init(native.path()).unwrap();
    author(&mut repo, "not a Git identity", "root");
    put(&mut repo, "source", b"new-payload", b"never written to Git");
    let head = author(&mut repo, "Native <native@example.test>", "valid child");
    let selected = repo.status().unwrap();
    let before = objects(&target);
    let error = repo.export_git(&target, head).unwrap_err().to_string();
    assert!(error.contains("identity"), "{error}");
    assert_eq!(objects(&target), before);
    assert_eq!(repo.status().unwrap(), selected);
    let db = rusqlite::Connection::open(native.path().join(".avc/store.sqlite")).unwrap();
    assert_eq!(
        db.query_row::<i64, _, _>("SELECT count(*) FROM git_exports", [], |r| r.get(0))
            .unwrap(),
        0
    );
}

#[test]
fn native_history_with_multiple_roots_exports_exact_ordered_merge_parents() {
    use std::collections::BTreeMap;
    let mut engine = Engine::new();
    let empty = engine.empty().unwrap();
    let mut records: BTreeMap<_, _> = engine
        .objects()
        .map(|(id, object)| (id, object.encode().unwrap()))
        .collect();
    let mut revision = |parents, change| {
        let object = Object::Revision(avc::Revision {
            root: empty,
            parents,
            change: [change; 16],
            author: "Native <native@example.test>".into(),
            message: "root or merge".into(),
            time_ns: 1700000000123456789,
            timezone_minutes: -150,
            git_origin: None,
        });
        let id = object.id().unwrap();
        records.insert(id, object.encode().unwrap());
        id
    };
    let left = revision(vec![], 1);
    let right = revision(vec![], 2);
    let head = revision(vec![right, left], 3);
    let mut portable = b"AVCHIS01".to_vec();
    portable.extend(empty.to_bytes().unwrap());
    portable.push(1);
    portable.extend(head.to_bytes().unwrap());
    portable.extend((records.len() as u64).to_le_bytes());
    for (id, bytes) in records {
        portable.extend(id.to_bytes().unwrap());
        portable.extend((bytes.len() as u64).to_le_bytes());
        portable.extend(bytes);
    }
    portable.extend(b"AVCHEND1");
    portable.extend(blake3::hash(&portable).as_bytes());
    let native = tempfile::tempdir().unwrap();
    let targets = tempfile::tempdir().unwrap();
    let target = targets.path().join("target.git");
    git(
        targets.path(),
        &["init", "--bare", target.to_str().unwrap()],
        b"",
    );
    let mut repo = Repository::init(native.path()).unwrap();
    repo.import_history(portable.as_slice(), "native graph")
        .unwrap();
    let candidate = repo
        .export_git(&target, head)
        .unwrap()
        .to_string()
        .replace("sha1:", "");
    let left_oid = repo
        .export_git(&target, left)
        .unwrap()
        .to_string()
        .replace("sha1:", "");
    let right_oid = repo
        .export_git(&target, right)
        .unwrap()
        .to_string()
        .replace("sha1:", "");
    assert_eq!(
        text(git(
            &target,
            &["show", "-s", "--format=%P", &candidate],
            b""
        )),
        format!("{right_oid} {left_oid}")
    );
    assert_eq!(
        text(git(&target, &["rev-list", "--count", &candidate], b"")),
        "3"
    );
    git(
        &target,
        &[
            "fsck",
            "--strict",
            "--no-reflogs",
            "--no-dangling",
            &candidate,
        ],
        b"",
    );
}

#[test]
fn deterministic_anchor_and_native_children_roundtrip_with_exact_foreign_parent() {
    let f = Fixture::new();
    let refs = git(
        &f.git,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
        b"",
    );
    let (dir, mut repo) = f.native();
    let selected = repo.status().unwrap();
    let anchor = selected.revision.unwrap();
    let origin = repo.git_origin(anchor).unwrap().unwrap();
    assert_eq!(origin.raw_commit, f.raw);
    assert_eq!(origin.commit, f.commit);
    assert_eq!(origin.parents.len(), 1);
    let revision = repo.revision(anchor).unwrap();
    assert!(revision.parents.is_empty());
    assert_eq!(revision.author, "Original <author@example.test>");
    assert_eq!(revision.time_ns, 1_700_000_001_000_000_000);
    assert_eq!(revision.timezone_minutes, 345);
    assert_eq!(revision.message, "import \u{03bb}\n\nExact terminal bytes");
    let mut input = b"AVC-GIT-ANCHOR\0v1\0".to_vec();
    input.extend_from_slice(&[1, 20]);
    input.extend_from_slice(&f.commit.to_bytes()[1..]);
    assert_eq!(revision.change, &blake3::hash(&input).as_bytes()[..16]);
    let (_, engine) = repo.load().unwrap();
    let mut independent = Engine::new();
    let empty = independent.empty().unwrap();
    let mut edits = Vec::new();
    for (name, exec, link, bytes) in &f.entries {
        let entry = engine
            .read(selected.root, std::slice::from_ref(name))
            .unwrap();
        let blob = match entry {
            Entry::File { blob, executable } => {
                assert_eq!(executable, *exec);
                assert!(!link);
                blob
            }
            Entry::Symlink(blob) => {
                assert!(*link);
                blob
            }
            _ => panic!("wrong kind"),
        };
        assert_eq!(engine.object(blob).unwrap(), &Object::Blob(bytes.clone()));
        let blob = independent.blob(bytes.clone()).unwrap();
        edits.push(Edit {
            path: vec![name.clone()],
            expected: Entry::Absent,
            value: if *link {
                Entry::Symlink(blob)
            } else {
                Entry::File {
                    blob,
                    executable: *exec,
                }
            },
        });
    }
    let nested_blob = independent.blob(b"nested".to_vec()).unwrap();
    let subtree = independent
        .edit(
            empty,
            &[Edit {
                path: vec![b"nested".to_vec()],
                expected: Entry::Absent,
                value: Entry::File {
                    blob: nested_blob,
                    executable: false,
                },
            }],
        )
        .unwrap();
    edits.push(Edit {
        path: vec![b"a".to_vec()],
        expected: Entry::Absent,
        value: Entry::Directory(subtree),
    });
    assert_eq!(independent.edit(empty, &edits).unwrap(), selected.root);
    let (other, other_repo) = f.native();
    assert_eq!(other_repo.status().unwrap(), selected);
    drop(other_repo);
    drop(other);
    assert!(
        repo.amend("Native <native@example.test>", "bad", 1, "anchor-amend")
            .is_err()
    );
    assert!(repo.rebase(anchor, 1, "anchor-rebase").is_err());
    assert_eq!(repo.status().unwrap(), selected);
    put(&mut repo, "edit", b"native", b"native\t\r\n");
    let child = author(&mut repo, "Native <native@example.test>", "child");
    let before = repo.status().unwrap();
    let candidate = repo.export_git(&f.git, child).unwrap();
    let hex = candidate.to_string().replace("sha1:", "");
    let original = f.commit.to_string().replace("sha1:", "");
    assert_eq!(
        text(git(
            &f.git,
            &["rev-list", "--parents", "-n", "1", &hex],
            b""
        )),
        format!("{hex} {original}")
    );
    assert_eq!(
        git(&f.git, &["show", &format!("{hex}:native")], b""),
        b"native\t\r\n"
    );
    let new_blob = hash(&f.git, "blob", b"native\t\r\n");
    let mut expected_tree = f.listing.clone();
    expected_tree.extend_from_slice(format!("100644 blob {new_blob}\tnative\0").as_bytes());
    assert_eq!(
        text(git(&f.git, &["rev-parse", &format!("{hex}^{{tree}}")], b"")),
        text(git(&f.git, &["mktree", "-z"], &expected_tree))
    );
    let raw = git(&f.git, &["cat-file", "commit", &hex], b"");
    let authored = repo.revision(child).unwrap();
    let reimported_dir = tempfile::tempdir().unwrap();
    let mut reimported = Repository::init(reimported_dir.path()).unwrap();
    let imported = reimported
        .import_git(&f.git, candidate, "foreign-audit-headers")
        .unwrap();
    let new_anchor = imported.after.revision.unwrap();
    assert_ne!(new_anchor, child);
    assert_eq!(imported.after.root, authored.root);
    let converted = reimported.revision(new_anchor).unwrap();
    assert!(converted.parents.is_empty());
    assert_ne!(converted.change, authored.change);
    assert_eq!(
        converted.time_ns,
        authored.time_ns.div_euclid(1_000_000_000) * 1_000_000_000
    );
    assert!(matches!(
        reimported.revision(child),
        Err(Error::MissingObject(_))
    ));
    assert!(
        raw.windows(format!("avc-revision {child}\n").len())
            .any(|s| s == format!("avc-revision {child}\n").as_bytes())
    );
    assert!(String::from_utf8_lossy(&raw).contains(&format!("avc-time-ns {}\n", authored.time_ns)));
    git(&f.git, &["fsck", "--no-dangling", &hex], b"");
    assert_eq!(repo.export_git(&f.git, child).unwrap(), candidate);
    assert_eq!(repo.status().unwrap(), before);
    drop(repo);
    let mut repo = Repository::open(dir.path()).unwrap();
    assert_eq!(repo.export_git(&f.git, child).unwrap(), candidate);
    let second = author(&mut repo, "Native <native@example.test>", "second");
    let second_git = repo
        .export_git(&f.git, second)
        .unwrap()
        .to_string()
        .replace("sha1:", "");
    assert_eq!(
        text(git(&f.git, &["rev-parse", &format!("{second_git}^")], b"")),
        hex
    );
    assert_eq!(
        git(
            &f.git,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
            b""
        ),
        refs
    );
    assert_eq!(fs::read(dir.path().join("live")).unwrap(), b"untouched");
    let output = dir.path().join("history.avc");
    repo.export_history_file(&output).unwrap();
    assert!(fs::read(&output).unwrap().starts_with(b"AVCHIS03"));
    let mut source = Vec::new();
    repo.export(repo.status().unwrap().root, &mut source)
        .unwrap();
    assert!(source.starts_with(b"AVCEXP01"));
    let db = rusqlite::Connection::open(dir.path().join(".avc/store.sqlite")).unwrap();
    assert_eq!(
        db.query_row::<i64, _, _>("SELECT count(*) FROM git_exports", [], |r| r.get(0))
            .unwrap(),
        2
    );
    fs::rename(&f.git, f.git.with_extension("gone")).unwrap();
    let prior = repo.import_git(&f.git, f.commit, "origin").unwrap();
    assert_eq!(prior.operation, Operation::ImportGit { commit: f.commit });
    assert_eq!(prior.after, selected);
    assert!(matches!(
        repo.import_git(
            &f.git,
            "0000000000000000000000000000000000000001".parse().unwrap(),
            "origin"
        ),
        Err(Error::RequestKeyReuse(_))
    ));
}

#[test]
fn import_refusals_do_not_admit_objects_or_select_an_anchor() {
    for case in [
        "gitlink",
        "nonutf8",
        "missing-blob",
        "corrupt-blob",
        "wrong-kind",
        "sha256",
    ] {
        let f = Fixture::new();
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(dir.path()).unwrap();
        let before = repo.status().unwrap();
        let initial = counts(dir.path());
        let mut commit = f.commit;
        let mut foreign = f.git.clone();
        match case {
            "gitlink" => {
                let body = format!(
                    "160000 commit {}\tsubmodule\n",
                    f.commit.to_string().replace("sha1:", "")
                );
                let tree = text(git(&f.git, &["mktree"], body.as_bytes()));
                commit = hash(&f.git, "commit", &commit_bytes(&tree, None, b"unsupported"))
                    .parse()
                    .unwrap();
            }
            "nonutf8" => {
                commit = hash(&f.git, "commit", &commit_bytes(&f.tree, None, &[255]))
                    .parse()
                    .unwrap()
            }
            "missing-blob" | "corrupt-blob" => {
                let oid = hash(&f.git, "blob", &f.entries[0].3);
                let path = f.git.join("objects").join(&oid[..2]).join(&oid[2..]);
                if case == "missing-blob" {
                    fs::remove_file(path).unwrap();
                } else {
                    let wrong = hash(&f.git, "blob", b"different valid compressed object");
                    // Git installs loose objects read-only. Replace this owned
                    // fixture inode rather than depending on write permissions.
                    fs::remove_file(&path).unwrap();
                    fs::copy(
                        f.git.join("objects").join(&wrong[..2]).join(&wrong[2..]),
                        path,
                    )
                    .unwrap();
                }
            }
            "wrong-kind" => commit = hash(&f.git, "blob", b"not a commit").parse().unwrap(),
            "sha256" => {
                foreign = dir.path().join("sha256.git");
                git(
                    dir.path(),
                    &[
                        "init",
                        "--bare",
                        "--object-format=sha256",
                        foreign.to_str().unwrap(),
                    ],
                    b"",
                );
            }
            _ => unreachable!(),
        }
        assert!(repo.import_git(&foreign, commit, "bad").is_err(), "{case}");
        assert_eq!(repo.status().unwrap(), before, "{case}");
        assert_eq!(counts(dir.path()), initial, "{case}");
        assert!(repo.receipt("bad").unwrap().is_none());
    }
}

#[test]
fn nonrepresentable_exports_preflight_everything_before_any_git_writes() {
    for case in ["empty-dir", "conflict", "identity"] {
        let f = Fixture::new();
        let (dir, mut repo) = f.native();
        put(&mut repo, "new", b"new-unwritten-blob", case.as_bytes());
        if case != "identity" {
            let (selected, mut engine) = repo.load().unwrap();
            let root = if case == "empty-dir" {
                let empty = engine.empty().unwrap();
                engine
                    .edit(
                        selected.root,
                        &[Edit {
                            path: vec![b"empty".to_vec()],
                            expected: Entry::Absent,
                            value: Entry::Directory(empty),
                        }],
                    )
                    .unwrap()
            } else {
                let path = vec![b"README".to_vec()];
                let expected = engine.read(selected.root, &path).unwrap();
                let mut roots = Vec::new();
                for bytes in [vec![0, 1], vec![0, 2]] {
                    let blob = engine.blob(bytes).unwrap();
                    roots.push(
                        engine
                            .edit(
                                selected.root,
                                &[Edit {
                                    path: path.clone(),
                                    expected: expected.clone(),
                                    value: Entry::File {
                                        blob,
                                        executable: false,
                                    },
                                }],
                            )
                            .unwrap(),
                    );
                }
                engine
                    .merge(selected.root, roots[0], roots[1], MergeBudget::default())
                    .unwrap()
                    .root
            };
            repo.commit_source(&engine, root, selected.generation, "unsupported-source")
                .unwrap();
        }
        let head = author(
            &mut repo,
            if case == "identity" {
                "No email"
            } else {
                "Native <native@example.test>"
            },
            "unsupported",
        );
        let present = objects(&f.git);
        let before = repo.status().unwrap();
        let count = counts(dir.path());
        assert!(repo.export_git(&f.git, head).is_err(), "{case}");
        assert_eq!(objects(&f.git), present, "{case}");
        assert_eq!(repo.status().unwrap(), before);
        assert_eq!(counts(dir.path()), count);
    }
}

#[test]
fn origin_and_receipt_publication_rollback_together_and_corruption_never_rebinds() {
    let f = Fixture::new();
    let dir = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(dir.path()).unwrap();
    let db = rusqlite::Connection::open(dir.path().join(".avc/store.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER deny_git_receipt BEFORE INSERT ON operations WHEN NEW.kind = 'import-git' BEGIN SELECT RAISE(ABORT,'denied'); END;").unwrap();
    let before = repo.status().unwrap();
    let initial = counts(dir.path());
    assert!(repo.import_git(&f.git, f.commit, "origin").is_err());
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(counts(dir.path()), initial);
    db.execute_batch("DROP TRIGGER deny_git_receipt;").unwrap();
    let imported = repo.import_git(&f.git, f.commit, "origin").unwrap();
    let anchor = imported.after.revision.unwrap();
    let old = repo.undo("origin", 1, "undo").unwrap();
    assert_eq!(old.after.root, before.root);
    assert_eq!(old.after.revision, None);
    assert!(repo.git_origin(anchor).unwrap().is_some());
    assert_eq!(
        repo.import_git(&f.git, f.commit, "origin").unwrap(),
        imported
    );
    assert!(matches!(
        repo.import_git(&f.git, f.commit, "new-key"),
        Err(Error::NotEmpty)
    ));
    repo.undo("undo", 2, "redo").unwrap();
    put(&mut repo, "edit", b"new", b"new data");
    let head = author(&mut repo, "Native <native@example.test>", "child");
    db.execute_batch("DROP TRIGGER git_origins_no_update; UPDATE git_origins SET raw_commit = CAST(raw_commit || X'78' AS BLOB);").unwrap();
    let present = objects(&f.git);
    assert!(repo.git_origin(anchor).is_err());
    assert!(repo.export_git(&f.git, head).is_err());
    assert_eq!(objects(&f.git), present);
    // ACK recovery is not an assertion that retained storage is still healthy.
    assert_eq!(
        repo.import_git(&f.git, f.commit, "origin").unwrap(),
        imported
    );
}

#[test]
fn missing_origins_and_changed_derived_mappings_refuse_without_git_effects() {
    for missing in [true, false] {
        let f = Fixture::new();
        let (dir, mut repo) = f.native();
        let avc::repository::Receipt::Selection(imported) =
            repo.receipt("origin").unwrap().unwrap()
        else {
            panic!("expected selection receipt");
        };
        let first = author(&mut repo, "Native <native@example.test>", "first");
        repo.export_git(&f.git, first).unwrap();
        put(
            &mut repo,
            "later-source",
            b"never-written-to-git",
            b"new Git payload",
        );
        let head = author(&mut repo, "Native <native@example.test>", "later");
        let db = rusqlite::Connection::open(dir.path().join(".avc/store.sqlite")).unwrap();
        if missing {
            db.execute_batch("PRAGMA foreign_keys=OFF; DROP TRIGGER git_origins_no_delete; DELETE FROM git_origins;")
                .unwrap();
            assert!(repo.git_origins(head).is_err());
            let output = dir.path().join("cannot-drop-boundary.avc");
            assert!(repo.export_history_file(&output).is_err());
            assert!(!output.exists());
            assert_eq!(
                repo.import_git(&f.git, f.commit, "origin").unwrap(),
                imported
            );
        } else {
            db.execute_batch("DROP TRIGGER git_exports_no_update;")
                .unwrap();
            let mut wrong = vec![9; 21];
            wrong[0] = 1;
            db.execute("UPDATE git_exports SET commit_oid = ?1", [&wrong])
                .unwrap();
        }
        let present = objects(&f.git);
        let selected = repo.status().unwrap();
        assert!(repo.export_git(&f.git, head).is_err());
        assert_eq!(objects(&f.git), present);
        assert_eq!(repo.status().unwrap(), selected);
        repo.load_root(head).unwrap(); // canonical native data is unaffected
    }
}

#[test]
fn concurrent_import_reconciles_identical_requests_and_keeps_one_origin() {
    for same_key in [true, false] {
        let f = Fixture::new();
        let dir = tempfile::tempdir().unwrap();
        drop(Repository::init(dir.path()).unwrap());
        let handles = [
            Repository::open(dir.path()).unwrap(),
            Repository::open(dir.path()).unwrap(),
        ];
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let tasks: Vec<_> = handles
            .into_iter()
            .enumerate()
            .map(|(n, mut repo)| {
                let barrier = barrier.clone();
                let git = f.git.clone();
                let commit = f.commit;
                std::thread::spawn(move || {
                    barrier.wait();
                    repo.import_git(&git, commit, if same_key || n == 0 { "one" } else { "two" })
                })
            })
            .collect();
        let results: Vec<_> = tasks.into_iter().map(|task| task.join().unwrap()).collect();
        if same_key {
            assert_eq!(results[0].as_ref().unwrap(), results[1].as_ref().unwrap());
        } else {
            assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
            assert!(results.iter().any(|r| matches!(r, Err(Error::NotEmpty))));
        }
        let repo = Repository::open(dir.path()).unwrap();
        let anchor = repo.status().unwrap().revision.unwrap();
        assert_eq!(
            counts(dir.path()),
            (
                repo.load_root(anchor).unwrap().object_count() as i64 + 1,
                1,
                1
            )
        );
    }
}

#[test]
fn missing_foreign_ancestors_are_frontiers_not_fake_native_parents() {
    let f = Fixture::new();
    let parent = String::from_utf8(f.raw.clone())
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("parent "))
        .unwrap()
        .to_owned();
    fs::remove_file(f.git.join("objects").join(&parent[..2]).join(&parent[2..])).unwrap();
    let (_dir, mut repo) = f.native();
    let anchor = repo.status().unwrap().revision.unwrap();
    assert!(repo.revision(anchor).unwrap().parents.is_empty());
    assert_eq!(
        repo.git_origins(anchor).unwrap()[0].parents,
        vec![parent.parse().unwrap()]
    );
    let child = author(&mut repo, "Native <native@example.test>", "empty child");
    let candidate = repo
        .export_git(&f.git, child)
        .unwrap()
        .to_string()
        .replace("sha1:", "");
    let raw = git(&f.git, &["cat-file", "commit", &candidate], b"");
    assert!(String::from_utf8(raw).unwrap().contains(&format!(
        "parent {}\n",
        f.commit.to_string().replace("sha1:", "")
    )));
}

#[test]
fn connected_export_checks_opaque_dependencies_before_writing_candidate_objects() {
    let f = Fixture::with_raw_name(false);
    let native = tempfile::tempdir().unwrap();
    let old_content = b"content reachable only from the opaque parent";
    let blob = hash(&f.git, "blob", old_content);
    let tree = git(
        &f.git,
        &["mktree"],
        format!("100644 blob {blob}\told\n").as_bytes(),
    );
    let raw_parent = commit_bytes(&text(tree), None, b"Old parent\n");
    let parent = hash(&f.git, "commit", &raw_parent);
    let original = hash(
        &f.git,
        "commit",
        &commit_bytes(&f.tree, Some(&parent), b"Imported tip\n"),
    );
    let mut repo = Repository::init(native.path()).unwrap();
    repo.import_git(&f.git, original.parse().unwrap(), "anchor")
        .unwrap();
    let child = author(&mut repo, "Native <native@example.test>", "Native child");
    let selection = repo.status().unwrap();
    let target = f._temp.path().join("exit.git");
    git(
        f._temp.path(),
        &["init", "--bare", target.to_str().unwrap()],
        b"",
    );
    let export = || {
        cli(
            native.path(),
            &[
                "--experimental",
                "git",
                "export",
                "--require-connected",
                "--git-dir",
                target.to_str().unwrap(),
            ],
        )
    };
    let db = rusqlite::Connection::open(native.path().join(".avc/store.sqlite")).unwrap();
    let mappings = || {
        db.query_row("SELECT count(*) FROM git_exports", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    let before = mappings();
    let refuses_without_writes = |reason: &str| {
        let retained = objects(&target);
        let out = export();
        assert!(!out.status.success() && out.stdout.is_empty());
        assert!(text(out.stderr).contains(reason));
        assert_eq!(objects(&target), retained);
        assert_eq!(mappings(), before);
        assert_eq!(repo.status().unwrap(), selection);
    };
    refuses_without_writes("requires all prior Git history");
    let old_tree = text(git(&f.git, &["show", "-s", "--format=%T", &parent], b""));
    let raw_tree = git(&f.git, &["cat-file", "tree", &old_tree], b"");
    assert_eq!(hash(&target, "tree", &raw_tree), old_tree);
    assert_eq!(hash(&target, "commit", &raw_parent), parent);
    refuses_without_writes("requires all prior Git history");
    assert_eq!(hash(&target, "blob", old_content), blob);
    fs::write(target.join("shallow"), format!("{parent}\n")).unwrap();
    refuses_without_writes("non-shallow bare repository");
    fs::remove_file(target.join("shallow")).unwrap();
    let alternates = target.join("objects/info/alternates");
    fs::write(&alternates, format!("{}/objects\n", f.git.display())).unwrap();
    refuses_without_writes("without alternates");
    fs::remove_file(alternates).unwrap();

    let output = success(export());
    assert_eq!(success(export()), output);
    assert_eq!(repo.status().unwrap(), selection);
    let oid = output
        .split_whitespace()
        .next()
        .unwrap()
        .strip_prefix("commit=sha1:")
        .unwrap();
    assert!(output.contains(&format!("revision={child}")));
    git(&target, &["fsck", "--full", "--strict", oid], b"");
    assert!(git(&target, &["for-each-ref"], b"").is_empty());
    assert_eq!(
        text(git(&target, &["rev-list", "--first-parent", oid], b"")),
        format!("{oid}\n{original}\n{parent}")
    );
}

#[test]
fn actual_cli_native_born_export_guards_unborn_dirty_and_explicit_revision_selection() {
    let native = tempfile::tempdir().unwrap();
    let targets = tempfile::tempdir().unwrap();
    let target = targets.path().join("target.git");
    git(
        targets.path(),
        &["init", "--bare", target.to_str().unwrap()],
        b"",
    );
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .arg("--repository")
            .arg(native.path())
            .args(args)
            .output()
            .unwrap()
    };
    let success = |output: std::process::Output| {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    success(run(&["--experimental", "init"]));
    let dir = target.to_str().unwrap();
    assert!(
        !run(&["--experimental", "git", "export", "--git-dir", dir])
            .status
            .success()
    );
    assert!(objects(&target).is_empty());
    success(run(&[
        "--experimental",
        "commit",
        "--author",
        "Native <native@example.test>",
        "--message",
        "native root",
        "--expected-generation",
        "0",
        "--request-key",
        "root",
    ]));
    assert!(!run(&["git", "export", "--git-dir", dir]).status.success());
    let exported = success(run(&["--experimental", "git", "export", "--git-dir", dir]));
    assert!(exported.contains("policy=avc.git.export/v1 publication=objects-only"));
    let oid = exported
        .split_whitespace()
        .find_map(|word| word.strip_prefix("commit=sha1:"))
        .unwrap();
    assert_eq!(
        text(git(&target, &["show", "-s", "--format=%P", oid], b"")),
        ""
    );
    let supplier = native.path().join("bytes");
    fs::write(&supplier, b"uncommitted selected bytes").unwrap();
    success(run(&[
        "--experimental",
        "source",
        "put",
        "dirty",
        "--file",
        supplier.to_str().unwrap(),
        "--expected-generation",
        "1",
        "--request-key",
        "source",
    ]));
    let repo = Repository::open(native.path()).unwrap();
    let selected = repo.status().unwrap();
    let revision = selected.revision.unwrap().to_string();
    let before = objects(&target);
    assert!(
        !run(&["--experimental", "git", "export", "--git-dir", dir])
            .status
            .success()
    );
    assert_eq!(objects(&target), before);
    assert_eq!(
        success(run(&[
            "--experimental",
            "git",
            "export",
            "--git-dir",
            dir,
            "--revision",
            &revision
        ])),
        exported
    );
    assert_eq!(objects(&target), before);
    assert_eq!(repo.status().unwrap(), selected);
    assert_eq!(text(git(&target, &["for-each-ref"], b"")), "");
}

fn cli_command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_avc"));
    command.arg("--repository").arg(dir).args(args);
    command
}
fn cli(dir: &Path, args: &[&str]) -> std::process::Output {
    cli_command(dir, args).output().unwrap()
}
fn success(output: std::process::Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[cfg(feature = "experimental-large-blobs")]
#[test]
fn large_git_blob_keeps_exact_origin_and_exports_against_existing_bytes() {
    use avc::repository::MAX_BLOB_BYTES;
    use std::io::{Read, Seek};

    let fixture = tempfile::tempdir().unwrap();
    let upstream = fixture.path().join("upstream.git");
    let editor = fixture.path().join("editor");
    git(
        fixture.path(),
        &[
            "init",
            "--bare",
            "--object-format=sha1",
            upstream.to_str().unwrap(),
        ],
        b"",
    );
    let payload = vec![0xa5; MAX_BLOB_BYTES];
    let blob = hash(&upstream, "blob", &payload);
    let tree = text(git(
        &upstream,
        &["mktree"],
        format!("100755 blob {blob}\tasset\n").as_bytes(),
    ));
    let base = hash(&upstream, "commit", &commit_bytes(&tree, None, b"base\n"));
    git(&upstream, &["update-ref", "refs/heads/main", &base], b"");
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(fixture.path())
            .args([
                "--experimental",
                "git",
                "clone",
                upstream.to_str().unwrap(),
                editor.to_str().unwrap(),
                "--branch",
                "main",
            ])
            .output()
            .unwrap(),
    );
    assert!(fs::read(editor.join("asset")).unwrap() == payload);
    let mut repo = Repository::open(&editor).unwrap();
    let anchor = repo.status().unwrap().revision.unwrap();
    let original: GitOid = format!("sha1:{base}").parse().unwrap();
    assert_eq!(repo.git_origin(anchor).unwrap().unwrap().commit, original);
    assert_eq!(
        repo.export_git_connected(&upstream, anchor).unwrap(),
        original
    );

    // Exercise the native history projection and stock Git write path with
    // the large blob shared by both the anchored and the authored snapshot.
    fs::write(editor.join("note"), b"local\n").unwrap();
    success(
        cli_command(
            &editor,
            &["--experimental", "commit", "note", "-m", "local"],
        )
        .env("AVC_AUTHOR", "Fixture <fixture@example.test>")
        .output()
        .unwrap(),
    );
    success(cli(&editor, &["--experimental", "git", "push"]));
    assert_eq!(text(git(&upstream, &["rev-parse", "main^"], b"")), base);
    assert_eq!(
        text(git(&upstream, &["rev-parse", "main:asset"], b"")),
        blob
    );
    let backup = fixture.path().join("git-origin.avc");
    let pinned = repo.export_large_blob_history_file(&backup, None).unwrap();
    let mut imported = fs::File::open(&backup).unwrap();
    let mut header = [0; 9];
    imported.read_exact(&mut header).unwrap();
    assert_eq!(&header, b"AVCHIS04\x01");
    imported.rewind().unwrap();
    let restored_path = fixture.path().join("restored");
    fs::create_dir(&restored_path).unwrap();
    let mut restored = Repository::init(&restored_path).unwrap();
    restored
        .import_large_blob_history(imported, "restore")
        .unwrap();
    assert_eq!(
        restored.git_origin(anchor).unwrap(),
        repo.git_origin(anchor).unwrap()
    );
    let projected = restored
        .export_git_connected(&upstream, pinned.revision.unwrap())
        .unwrap();
    assert_eq!(
        projected.to_string(),
        format!("sha1:{}", text(git(&upstream, &["rev-parse", "main"], b"")))
    );
    git(&upstream, &["fsck", "--full", "--strict"], b"");
}

#[cfg(feature = "experimental-large-blobs")]
#[test]
fn git_clone_pull_and_replay_keep_large_sources_and_exact_origins() {
    use avc::repository::MAX_BLOB_BYTES;

    let fixture = tempfile::tempdir().unwrap();
    let upstream = fixture.path().join("upstream.git");
    let editor = fixture.path().join("editor");
    git(
        fixture.path(),
        &[
            "init",
            "--bare",
            "--object-format=sha1",
            "--initial-branch=main",
            upstream.to_str().unwrap(),
        ],
        b"",
    );
    let mut payload = vec![0; MAX_BLOB_BYTES];
    let mut entries: Vec<_> = (1..=9)
        .map(|n| {
            payload[MAX_BLOB_BYTES - 1] = n;
            format!(
                "100644 blob {}\tasset-{n}\n",
                hash(&upstream, "blob", &payload)
            )
        })
        .collect();
    let tree = |entries: &[String]| text(git(&upstream, &["mktree"], entries.concat().as_bytes()));
    let authored = |tree: &str, parent: Option<&str>, message: &[u8]| {
        hash(&upstream, "commit", &commit_bytes(tree, parent, message))
    };
    let base = authored(&tree(&entries), None, b"288 MiB stock source\n");
    git(&upstream, &["update-ref", "refs/heads/main", &base], b"");
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(fixture.path())
            .args([
                "--experimental",
                "git",
                "clone",
                upstream.to_str().unwrap(),
                editor.to_str().unwrap(),
                "--branch",
                "main",
            ])
            .output()
            .unwrap(),
    );
    assert!(fs::read(editor.join("asset-9")).unwrap() == payload);
    let unchanged = fs::metadata(editor.join("asset-9")).unwrap().ino();
    fs::write(editor.join("private"), b"private editor bytes").unwrap();
    fs::write(editor.join("note"), b"local note\n").unwrap();
    success(
        cli_command(
            &editor,
            &["--experimental", "commit", "note", "-m", "local"],
        )
        .env("AVC_AUTHOR", "Fixture <fixture@example.test>")
        .output()
        .unwrap(),
    );
    success(cli(&editor, &["--experimental", "git", "push"]));
    let first = text(git(&upstream, &["rev-parse", "main"], b""));
    assert_eq!(text(git(&upstream, &["rev-parse", "main^"], b"")), base);
    let note = text(git(&upstream, &["rev-parse", "main:note"], b""));
    let repo = Repository::open(&editor).unwrap();
    let native_parent = repo.status().unwrap().revision.unwrap();

    payload[0] = 0xfa;
    let changed = hash(&upstream, "blob", &payload);
    entries[0] = format!("100755 blob {changed}\tasset-1\n");
    entries.push(format!("100644 blob {note}\tnote\n"));
    let intermediate = authored(&tree(&entries), Some(&first), b"Peer bytes and mode\n");
    let peer = hash(&upstream, "blob", b"peer\n");
    entries.push(format!("100644 blob {peer}\tpeer\n"));
    let tip = authored(&tree(&entries), Some(&intermediate), b"Peer note\n");
    git(
        &upstream,
        &["update-ref", "refs/heads/main", &tip, &first],
        b"",
    );
    success(cli(&editor, &["--experimental", "git", "pull"]));
    let selected = repo.status().unwrap().revision.unwrap();
    let [linked] = repo.revision(selected).unwrap().parents.try_into().unwrap();
    assert_eq!(repo.revision(linked).unwrap().parents, vec![native_parent]);
    for (revision, oid) in [(linked, &intermediate), (selected, &tip)] {
        assert_eq!(
            repo.git_origin(revision)
                .unwrap()
                .unwrap()
                .commit
                .to_string(),
            format!("sha1:{oid}")
        );
    }
    assert!(fs::read(editor.join("asset-1")).unwrap() == payload);
    assert_ne!(
        fs::metadata(editor.join("asset-1")).unwrap().mode() & 0o111,
        0
    );
    assert_eq!(
        fs::metadata(editor.join("asset-9")).unwrap().ino(),
        unchanged
    );
    assert_eq!(fs::read(editor.join("peer")).unwrap(), b"peer\n");

    fs::write(editor.join("unpublished"), b"local change\n").unwrap();
    success(
        cli_command(
            &editor,
            &[
                "--experimental",
                "commit",
                "unpublished",
                "-m",
                "unpublished",
            ],
        )
        .env("AVC_AUTHOR", "Fixture <fixture@example.test>")
        .output()
        .unwrap(),
    );
    let old = repo.status().unwrap().revision.unwrap();
    let change = repo.revision(old).unwrap().change;
    let incoming = hash(&upstream, "blob", b"more peer work\n");
    entries.push(format!("100644 blob {incoming}\tincoming\n"));
    let newer = authored(&tree(&entries), Some(&tip), b"Newer peer note\n");
    git(
        &upstream,
        &["update-ref", "refs/heads/main", &newer, &tip],
        b"",
    );
    success(cli(&editor, &["--experimental", "git", "pull", "--rebase"]));
    let new = repo.status().unwrap().revision.unwrap();
    assert_ne!(old, new);
    let replayed = repo.revision(new).unwrap();
    assert_eq!(replayed.change, change);
    let [onto] = replayed.parents.try_into().unwrap();
    assert_eq!(repo.revision(onto).unwrap().parents, vec![selected]);
    assert_eq!(
        repo.git_origin(onto).unwrap().unwrap().commit.to_string(),
        format!("sha1:{newer}")
    );
    assert_eq!(
        fs::read(editor.join("incoming")).unwrap(),
        b"more peer work\n"
    );
    assert_eq!(
        fs::read(editor.join("unpublished")).unwrap(),
        b"local change\n"
    );
    assert_eq!(
        fs::metadata(editor.join("asset-9")).unwrap().ino(),
        unchanged
    );
    assert_eq!(
        fs::read(editor.join("private")).unwrap(),
        b"private editor bytes"
    );
    success(cli(&editor, &["--experimental", "git", "push"]));
    assert_eq!(text(git(&upstream, &["rev-parse", "main^"], b"")), newer);
    success(cli(&editor, &["verify", "--storage"]));
    git(&upstream, &["fsck", "--full", "--strict"], b"");
}

#[test]
fn actual_cli_roundtrip_guards_mutations_and_reports_foreign_scope() {
    let f = Fixture::new();
    let dir = tempfile::tempdir().unwrap();
    success(cli(dir.path(), &["--experimental", "init"]));
    let foreign = f.git.to_str().unwrap();
    let commit = f.commit.to_string();
    let args = [
        "git",
        "import",
        "--git-dir",
        foreign,
        "--commit",
        &commit,
        "--request-key",
        "cli-origin",
    ];
    assert!(!cli(dir.path(), &args).status.success());
    let receipt = success(cli(dir.path(), &[&["--experimental"][..], &args].concat()));
    assert!(receipt.contains(&format!("foreign={commit}")));
    let origins = success(cli(dir.path(), &["git", "origins"]));
    assert!(origins.contains("foreign-parents=1 ancestry=foreign"));
    assert!(
        success(cli(dir.path(), &["status", "--verbose"])).contains("Git ancestry: not inspected")
    );
    let log = success(
        cli_command(dir.path(), &["log", "--all-parents"])
            .env("PATH", "")
            .output()
            .unwrap(),
    );
    assert_eq!(log.matches("Revision: ").count(), 1);
    assert!(log.contains("Boundary: Git import (native history stops here)"));
    assert!(!log.contains("Parent: "));
    let scoped_log = success(
        cli_command(dir.path(), &["log", "--path", "not-in-snapshot"])
            .env("PATH", "")
            .output()
            .unwrap(),
    );
    assert_eq!(scoped_log, log);
    let anchor = log
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Revision: ")
        .unwrap();
    let boundary = cli_command(dir.path(), &["diff", "--commit"])
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(!boundary.status.success() && boundary.stdout.is_empty());
    assert!(text(boundary.stderr).contains(&format!("{anchor} is a Git import boundary")));
    let blamed = success(
        cli_command(dir.path(), &["blame", "README"])
            .env("PATH", "")
            .output()
            .unwrap(),
    );
    assert_eq!(
        blamed,
        format!(
            "1\t{anchor}:1\t[Git boundary]\t\"line one\\r\\n\"\n2\t{anchor}:2\t[Git boundary]\t\"line two\\n\"\n"
        )
    );
    let bytes = dir.path().join("supplier");
    fs::write(&bytes, b"native CLI\r\n").unwrap();
    success(cli(
        dir.path(),
        &[
            "--experimental",
            "source",
            "put",
            "cli",
            "--file",
            bytes.to_str().unwrap(),
            "--expected-generation",
            "1",
            "--request-key",
            "cli-edit",
        ],
    ));
    assert!(
        !cli(
            dir.path(),
            &["--experimental", "git", "export", "--git-dir", foreign]
        )
        .status
        .success()
    );
    success(cli(
        dir.path(),
        &[
            "--experimental",
            "commit",
            "--author",
            "CLI <cli@example.test>",
            "-m",
            "cli child",
            "--expected-generation",
            "2",
            "--request-key",
            "cli-child",
        ],
    ));
    let native_patch = success(
        cli_command(dir.path(), &["diff", "--commit"])
            .env("PATH", "")
            .output()
            .unwrap(),
    );
    assert!(native_patch.starts_with(&format!("First parent {anchor} -> commit ")));
    assert!(native_patch.contains("+native CLI\\r\\n\n"));
    assert!(
        !cli(dir.path(), &["git", "export", "--git-dir", foreign])
            .status
            .success()
    );
    let out = success(cli(
        dir.path(),
        &["--experimental", "git", "export", "--git-dir", foreign],
    ));
    assert!(out.contains("policy=avc.git.export/v1 publication=objects-only"));
    let oid = out
        .split_whitespace()
        .find_map(|s| s.strip_prefix("commit=sha1:"))
        .unwrap();
    assert_eq!(
        git(&f.git, &["show", &format!("{oid}:cli")], b""),
        b"native CLI\r\n"
    );
    assert_eq!(
        text(git(&f.git, &["rev-parse", &format!("{oid}^")], b"")),
        commit.replace("sha1:", "")
    );

    let upstream = f.advance();
    let observed = upstream.to_string();
    let upstream_hex = observed.strip_prefix("sha1:").unwrap();
    let fetch = [
        "git",
        "fetch",
        "--git-dir",
        foreign,
        "--commit",
        &observed,
        "--into",
        "upstream/main",
        "--expected-generation",
        "0",
        "--request-key",
        "fetch-tip",
    ];
    let before = success(cli(dir.path(), &["status"]));
    let objects_before = objects(&f.git);
    assert!(!cli(dir.path(), &fetch).status.success());
    let fetch = [&["--experimental"][..], &fetch].concat();
    let fetched = success(cli(dir.path(), &fetch));
    assert!(fetched.contains(&format!("foreign={upstream} ancestry=foreign")));
    let anchor = fetched
        .split_whitespace()
        .find_map(|s| s.strip_prefix("revision="))
        .unwrap();
    let named = success(cli(dir.path(), &["ref", "list"]));
    assert_eq!(
        named.trim(),
        format!("ref=upstream/main revision={anchor} generation=1")
    );
    assert_eq!(success(cli(dir.path(), &["status"])), before);
    assert_eq!(objects(&f.git), objects_before);
    assert_eq!(success(cli(dir.path(), &["receipt", "fetch-tip"])), fetched);
    assert!(
        success(cli(dir.path(), &["git", "origins", "--revision", anchor]))
            .contains(&format!("foreign={upstream}"))
    );

    // The branch moved in stock Git, but the exact native rebase still uses its
    // original parent as the comparison base, not a fabricated native ancestry.
    success(cli(
        dir.path(),
        &[
            "--experimental",
            "rebase",
            "--onto",
            anchor,
            "--expected-generation",
            "3",
            "--request-key",
            "rebase-onto-upstream",
        ],
    ));
    let candidate = success(cli(
        dir.path(),
        &["--experimental", "git", "export", "--git-dir", foreign],
    ));
    let new_oid = candidate
        .split_whitespace()
        .find_map(|s| s.strip_prefix("commit=sha1:"))
        .unwrap();
    assert_eq!(
        text(git(&f.git, &["show", "-s", "--format=%P", new_oid], b"")),
        upstream_hex
    );
    assert_eq!(
        git(&f.git, &["show", &format!("{new_oid}:upstream")], b""),
        b"upstream only\n"
    );
    assert_eq!(
        git(&f.git, &["show", &format!("{new_oid}:cli")], b""),
        b"native CLI\r\n"
    );
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b"")),
        upstream_hex
    );
    assert_eq!(fs::read(bytes).unwrap(), b"native CLI\r\n");

    fs::rename(&f.git, f.git.with_extension("gone")).unwrap();
    assert_eq!(success(cli(dir.path(), &fetch)), fetched);
    assert_eq!(
        success(cli(dir.path(), &[&["--experimental"][..], &args].concat())),
        receipt
    );
}

#[test]
fn transport_fetches_only_the_requested_branch_and_requires_the_observed_tip() {
    let f = Fixture::new();
    let (native, repo) = f.native();
    let upstream = f.advance();
    let status = repo.status().unwrap();
    let original = f.commit.to_string();
    let tip = upstream.to_string();
    let before = counts(native.path());
    let git_before = objects(&f.git);
    let refs_before = git(&f.git, &["for-each-ref"], b"");
    let scratch = tempfile::tempdir().unwrap();
    let args = [
        "--experimental",
        "git",
        "fetch",
        "--remote",
        f.git.to_str().unwrap(),
        "--branch",
        "refs/heads/main",
        "--commit",
        &tip,
        "--into",
        "upstream/main",
        "--expected-generation",
        "0",
        "--request-key",
        "transport",
    ];
    let run = |args: &[&str]| {
        cli_command(native.path(), args)
            .env("TMPDIR", scratch.path())
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "init.defaultObjectFormat")
            .env("GIT_CONFIG_VALUE_0", "sha256")
            .output()
            .unwrap()
    };
    let mut stale = args;
    stale[8] = &original;
    let rejected = run(&stale);
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .contains(&format!("expected {original}, fetched {tip}"))
    );
    let mut wrong_branch = args;
    wrong_branch[6] = "refs/heads/missing";
    assert!(!run(&wrong_branch).status.success());
    wrong_branch[6] = "refs/heads/main:refs/heads/other";
    assert!(
        String::from_utf8_lossy(&run(&wrong_branch).stderr).contains("invalid Git branch name")
    );
    assert!(!run(&[&args[..5], &args[7..]].concat()).status.success());
    assert!(
        !run(&[&args[..], &["--git-dir", f.git.to_str().unwrap()]].concat())
            .status
            .success()
    );
    let other = tempfile::tempdir().unwrap();
    let work = other.path().join("work");
    let sha256 = other.path().join("sha256.git");
    git(
        other.path(),
        &["init", "--object-format=sha1", work.to_str().unwrap()],
        b"",
    );
    git(
        other.path(),
        &[
            "init",
            "--bare",
            "--object-format=sha256",
            sha256.to_str().unwrap(),
        ],
        b"",
    );
    for (endpoint, diagnostic) in [
        (work.join(".git"), "requires a bare repository"),
        (sha256, "only SHA-1 Git repositories are supported"),
    ] {
        let mut wrong_endpoint = args;
        wrong_endpoint[4] = endpoint.to_str().unwrap();
        let refusal = run(&wrong_endpoint);
        assert!(!refusal.status.success());
        assert!(text(refusal.stderr).contains(diagnostic));
    }
    assert_eq!(counts(native.path()), before);
    assert_eq!(repo.receipt("transport").unwrap(), None);
    assert!(fs::read_dir(scratch.path()).unwrap().next().is_none());

    let receipt = success(run(&args));
    let name = "upstream/main".parse().unwrap();
    let anchor = repo.reference(&name).unwrap().unwrap().revision;
    assert_eq!(
        repo.git_origin(anchor).unwrap().unwrap().parents,
        vec![f.commit]
    );
    assert_eq!(repo.status().unwrap(), status);
    assert_eq!(objects(&f.git), git_before);
    assert_eq!(git(&f.git, &["for-each-ref"], b""), refs_before);
    assert!(fs::read_dir(scratch.path()).unwrap().next().is_none());

    fs::rename(&f.git, f.git.with_extension("offline")).unwrap();
    assert_eq!(success(run(&args)), receipt);
    let mut stale_name = args;
    stale_name[14] = "other-request";
    let rejected = run(&stale_name);
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("stale reference upstream/main"));
    assert!(fs::read_dir(scratch.path()).unwrap().next().is_none());
}

#[test]
fn local_snapshot_staging_still_requires_strict_git_object_checks() {
    let f = Fixture::new();
    let (native, repo) = f.native();
    // A correctly hashed but invalid tree. The diagnostic below proves
    // stock strict fetch refused it before AVC tried to import its paths.
    let blob: GitOid = hash(&f.git, "blob", b"file").parse().unwrap();
    let mut raw_tree = Vec::new();
    for _ in 0..2 {
        raw_tree.extend_from_slice(b"100644 duplicate\0");
        raw_tree.extend_from_slice(&blob.to_bytes()[1..]);
    }
    let tree = text(git(
        &f.git,
        &["hash-object", "--literally", "-w", "-t", "tree", "--stdin"],
        &raw_tree,
    ));
    let raw = commit_bytes(&tree, None, b"invalid tree\n");
    let tip = hash(&f.git, "commit", &raw);
    git(&f.git, &["update-ref", "refs/heads/main", &tip], b"");
    let before = repo.status().unwrap();
    let inventory = counts(native.path());
    let remote_objects = objects(&f.git);
    let remote_refs = git(&f.git, &["for-each-ref"], b"");
    let scratch = tempfile::tempdir().unwrap();
    let out = cli_command(
        native.path(),
        &[
            "--experimental",
            "git",
            "fetch",
            "--remote",
            f.git.to_str().unwrap(),
            "--branch",
            "refs/heads/main",
            "--commit",
            &format!("sha1:{tip}"),
            "--into",
            "upstream/fsck",
            "--expected-generation",
            "0",
            "--request-key",
            "fsck",
        ],
    )
    .env("TMPDIR", scratch.path())
    .output()
    .unwrap();
    assert!(
        !out.status.success()
            && String::from_utf8_lossy(&out.stderr).contains("Git transport failed"),
        "{out:?}"
    );
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(counts(native.path()), inventory);
    assert!(repo.receipt("fsck").unwrap().is_none());
    assert_eq!(objects(&f.git), remote_objects);
    assert_eq!(git(&f.git, &["for-each-ref"], b""), remote_refs);
    assert!(fs::read_dir(scratch.path()).unwrap().next().is_none());
}

#[test]
fn actual_cli_tracks_one_branch_and_refreshes_only_the_pinned_snapshot() {
    let f = Fixture::new();
    let (native, mut repo) = f.native();
    put(&mut repo, "dirty", b"native", b"not yet committed");
    let original = repo.status().unwrap();
    let first = f.commit.to_string();
    git(
        &f.git,
        &[
            "update-ref",
            "refs/heads/decoy",
            first.strip_prefix("sha1:").unwrap(),
        ],
        b"",
    );
    git(&f.git, &["symbolic-ref", "HEAD", "refs/heads/decoy"], b"");
    let remote = f.git.to_str().unwrap();
    let add = [
        "git",
        "upstream",
        "add",
        "work/main",
        "--remote",
        remote,
        "--branch",
        "refs/heads/main",
        "--commit",
        &first,
        "--request-key",
        "bind",
    ];
    let run = |args: &[&str]| cli(native.path(), args);
    assert!(!run(&add).status.success());
    let add = [&["--experimental"][..], &add].concat();
    let first_ack = success(run(&add));
    let name: RefName = "work/main".parse().unwrap();
    let binding = GitUpstream::new(remote, "refs/heads/main").unwrap();
    let initial = repo.git_upstream(&name).unwrap().unwrap();
    assert_eq!(initial.commit, f.commit);
    assert_eq!(initial.tip.generation, 1);
    assert_eq!(initial.tip.revision, original.revision.unwrap());
    assert_eq!(initial.upstream, binding);
    assert_eq!(repo.references(None, 20).unwrap()[0].value, initial.tip);
    assert_eq!(repo.status().unwrap(), original);

    // A bound Git name may neither be edited nor withdrawn as a native ref.
    assert!(matches!(
        repo.retire_reference(&name, initial.tip, "retire-bound"),
        Err(Error::GitUpstreamRequiresFetch(_))
    ));
    assert!(repo.receipt("retire-bound").unwrap().is_none());
    assert!(matches!(
        repo.set_reference(&name, initial.tip.revision, 1, "set"),
        Err(Error::GitUpstreamRequiresFetch(_))
    ));
    let missing = f.git.with_extension("missing");
    assert!(matches!(
        repo.fetch_git(&missing, f.commit, &name, 1, "ad-hoc"),
        Err(Error::GitUpstreamRequiresFetch(_))
    ));
    let sender = tempfile::tempdir().unwrap();
    let mut sender = Repository::init(sender.path()).unwrap();
    let tip = sender
        .commit("Native", "Return", 0, "commit")
        .unwrap()
        .after
        .revision
        .unwrap();
    let mut bundle = Vec::new();
    sender.export_history(&mut bundle).unwrap();
    assert!(matches!(
        repo.receive_history(bundle.as_slice(), &name, tip, 1, "native-receive"),
        Err(Error::GitUpstreamRequiresFetch(_))
    ));
    assert_eq!(repo.receipt("native-receive").unwrap(), None);
    let base_root = repo.revision(initial.tip.revision).unwrap().root;
    let path = vec![b"README".to_vec()];
    let engine = repo.load_root(base_root).unwrap();
    let nodes = engine.prove_file_path(base_root, &path).unwrap();
    let proof = avc::engine::VerifiedFilePath::verify(base_root, &path, &nodes).unwrap();
    let bytes = b"candidate not observed upstream";
    let root = proof.replace(proof.entry(), bytes, false).unwrap().root();
    let child = avc::Revision {
        root,
        parents: vec![initial.tip.revision],
        change: [0x45; 16],
        author: "Local".to_owned(),
        message: "not a fetch".to_owned(),
        time_ns: 0,
        timezone_minutes: 0,
        git_origin: None,
    };
    let file = FileReplacement {
        path: &path,
        expected: proof.entry(),
        bytes,
        executable: false,
    };
    assert!(matches!(
        repo.receive_file_replacement(&name, initial.tip, child, file, "thin-receive"),
        Err(Error::GitUpstreamRequiresFetch(_))
    ));
    assert_eq!(repo.receipt("thin-receive").unwrap(), None);
    assert_eq!(repo.git_upstream(&name).unwrap(), Some(initial.clone()));
    let other: RefName = "ordinary".parse().unwrap();
    repo.set_reference(&other, initial.tip.revision, 0, "ordinary")
        .unwrap();
    assert!(matches!(
        repo.refresh_git(&other, 1, f.commit, "not-bound"),
        Err(Error::NotGitUpstream(_))
    ));

    let upstream = f.advance();
    let tip = upstream.to_string();
    let fetch = |pin| {
        [
            "--experimental",
            "git",
            "fetch",
            "--upstream",
            "work/main",
            "--commit",
            pin,
            "--expected-generation",
            "1",
            "--request-key",
            "refresh",
        ]
    };
    let refs = git(&f.git, &["for-each-ref"], b"");
    let rejected = run(&fetch(&first));
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("stale Git branch tip"));
    assert_eq!(repo.git_upstream(&name).unwrap(), Some(initial));
    assert_eq!(repo.receipt("refresh").unwrap(), None);
    let refreshed = success(run(&fetch(&tip)));
    let current = repo.git_upstream(&name).unwrap().unwrap();
    assert_eq!(current.commit, upstream);
    assert_eq!(current.tip.generation, 2);
    assert_eq!(current.upstream, binding);
    assert_eq!(
        repo.git_origin(current.tip.revision)
            .unwrap()
            .unwrap()
            .parents,
        vec![f.commit]
    );
    assert_eq!(repo.status().unwrap(), original);
    assert_eq!(git(&f.git, &["for-each-ref"], b""), refs);

    fs::rename(&f.git, f.git.with_extension("offline")).unwrap();
    let shown = success(run(&["git", "upstream", "show", "work/main"]));
    assert!(shown.contains(&format!(
        "git-tip={tip} revision={} generation=2 state=last-observed",
        current.tip.revision
    )));
    assert_eq!(success(run(&add)), first_ack);
    assert_eq!(success(run(&fetch(&tip))), refreshed);
    assert_eq!(success(run(&["receipt", "refresh"])), refreshed);
    let changed = GitUpstream::new(remote, "refs/heads/elsewhere").unwrap();
    assert!(matches!(
        repo.track_git(&name, &changed, f.commit, "bind"),
        Err(Error::RequestKeyReuse(_))
    ));
    assert!(matches!(
        repo.track_git(&name, &changed, f.commit, "new-bind"),
        Err(Error::StaleReference {
            expected: 0,
            actual: 2,
            ..
        })
    ));
}

#[test]
fn upstream_journal_enforces_scope_and_rolls_back_origin_and_binding() {
    let f = Fixture::new();
    let native = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(native.path()).unwrap();
    let name: RefName = "tracked".parse().unwrap();
    let upstream = GitUpstream::new(f.git.to_str().unwrap(), "refs/heads/main").unwrap();
    let db = rusqlite::Connection::open(native.path().join(".avc/store.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER deny_track BEFORE INSERT ON operations WHEN NEW.kind = 'track-git' BEGIN SELECT RAISE(ABORT, 'deny track receipt'); END;").unwrap();
    let before = counts(native.path());
    let err = repo
        .track_git(&name, &upstream, f.commit, "track")
        .unwrap_err();
    assert!(err.to_string().contains("deny track receipt"));
    assert_eq!(counts(native.path()), before);
    assert!(repo.git_upstream(&name).unwrap().is_none());
    assert!(repo.receipt("track").unwrap().is_none());
    db.execute_batch("DROP TRIGGER deny_track; PRAGMA foreign_keys=ON")
        .unwrap();
    let receipt = repo.track_git(&name, &upstream, f.commit, "track").unwrap();
    assert_eq!(
        receipt.operation,
        RefOperation::TrackGit {
            commit: f.commit,
            upstream: upstream.clone()
        }
    );
    let revision_bytes = receipt.after.revision.to_bytes().unwrap();
    let commit_bytes = f.commit.to_bytes();
    for (kind, target, prev, next, oid, endpoint, branch) in [
        ("ref-set", "tracked", Some(1), 2, None, None, None),
        (
            "fetch-git",
            "tracked",
            Some(1),
            2,
            Some(commit_bytes.as_slice()),
            None,
            None,
        ),
        (
            "refresh-git",
            "new",
            None,
            1,
            Some(commit_bytes.as_slice()),
            None,
            None,
        ),
        (
            "track-git",
            "tracked",
            Some(1),
            2,
            Some(commit_bytes.as_slice()),
            Some(upstream.remote()),
            Some(upstream.branch()),
        ),
        (
            "track-git",
            "new",
            None,
            1,
            Some(commit_bytes.as_slice()),
            Some(upstream.remote()),
            None,
        ),
    ] {
        let attempted = db.execute("INSERT INTO operations (request_key, kind, ref_name, before_ref_generation, after_ref_generation, after_ref_revision, git_commit, git_remote, git_branch)
            VALUES ('bad', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)", rusqlite::params![kind, target, prev, next, revision_bytes.as_slice(), oid, endpoint, branch]);
        assert!(attempted.is_err(), "accepted invalid {kind} transition");
    }
    let plain = "plain".parse().unwrap();
    repo.set_reference(&plain, receipt.after.revision, 0, "plain")
        .unwrap();
    assert!(db.execute("INSERT INTO operations (request_key, kind, ref_name, before_ref_generation, after_ref_generation, after_ref_revision, git_commit)
        VALUES ('bad', 'refresh-git', 'plain', 1, 2, ?1, ?2)", rusqlite::params![revision_bytes.as_slice(), commit_bytes.as_slice()]).is_err());
    assert_eq!(repo.reference(&name).unwrap(), Some(receipt.after));
    assert_eq!(repo.status().unwrap().generation, 0);

    let latest = f.advance();
    let before = counts(native.path());
    db.execute_batch("CREATE TRIGGER deny_refresh BEFORE INSERT ON operations WHEN NEW.kind = 'refresh-git' BEGIN SELECT RAISE(ABORT, 'deny refresh receipt'); END;").unwrap();
    let err = repo.refresh_git(&name, 1, latest, "refresh").unwrap_err();
    assert!(err.to_string().contains("deny refresh receipt"));
    assert_eq!(counts(native.path()), before);
    assert_eq!(repo.reference(&name).unwrap(), Some(receipt.after));
    db.execute_batch("DROP TRIGGER deny_refresh").unwrap();
    let refreshed = repo.refresh_git(&name, 1, latest, "refresh").unwrap();
    assert_eq!(
        refreshed.operation,
        RefOperation::RefreshGit { commit: latest }
    );
    db.execute_batch("PRAGMA foreign_keys=OFF; DROP TRIGGER git_origins_no_delete")
        .unwrap();
    assert_eq!(
        db.execute(
            "DELETE FROM git_origins WHERE commit_oid = ?1",
            [latest.to_bytes().as_slice()]
        )
        .unwrap(),
        1
    );
    assert!(
        repo.git_origin(refreshed.after.revision)
            .unwrap_err()
            .to_string()
            .contains("missing retained Git origin")
    );
    assert_eq!(
        repo.receipt("refresh").unwrap(),
        Some(Receipt::Ref(refreshed))
    );
}

fn track_main(f: &Fixture, repo: &mut Repository) -> RefName {
    let name = "main-upstream".parse().unwrap();
    let endpoint = GitUpstream::new(f.git.to_str().unwrap(), "refs/heads/main").unwrap();
    repo.track_git(&name, &endpoint, f.commit, "bind-for-push")
        .unwrap();
    name
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_branch_defaults_follow_named_branches_and_never_inherit_another_worktrees_route() {
    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let main = root.join("main-editor");
    let topic = root.join("topic-editor");
    let restored = root.join("renamed-editor");
    let oid = f.commit.to_string();
    let old = oid.strip_prefix("sha1:").unwrap();
    git(&f.git, &["update-ref", "refs/heads/review", old], b"");
    Repository::clone_git(
        &GitUpstream::new(f.git.to_str().unwrap(), "refs/heads/main").unwrap(),
        Some(f.commit),
        &Default::default(),
        &main,
    )
    .unwrap();
    let active = |at: &Path| success(cli(at, &["git", "upstream", "current"]));
    let exp = |at: &Path, args: &[&str]| cli(at, &[&["--experimental"][..], args].concat());
    assert!(active(&main).contains("upstream=origin/main"));
    let mut repo = Repository::open(&main).unwrap();
    let tip = repo.status().unwrap().revision.unwrap();
    let review: RefName = "origin/review".parse().unwrap();
    let target = GitUpstream::new(f.git.to_str().unwrap(), "refs/heads/review").unwrap();
    repo.track_git(&review, &target, f.commit, "bind-review-route")
        .unwrap();
    success(exp(&main, &["branch", "create", "topic", &tip.to_string()]));
    success(exp(
        &main,
        &[
            "worktree",
            "add",
            topic.to_str().unwrap(),
            "--branch",
            "topic",
        ],
    ));
    for cmd in ["fetch", "pull", "push"] {
        let absent = exp(&topic, &["git", cmd]);
        assert!(!absent.status.success());
        assert!(text(absent.stderr).contains("no Git upstream configured"));
    }
    assert!(
        !exp(&topic, &["git", "upstream", "use", "unbound"])
            .status
            .success()
    );
    assert!(
        !cli(&topic, &["git", "upstream", "use", "origin/review"])
            .status
            .success()
    );
    success(exp(&topic, &["git", "upstream", "use", "origin/review"]));
    assert!(active(&topic).contains("upstream=origin/review"));
    assert!(active(&main).contains("upstream=origin/main"));
    fs::write(topic.join("README"), b"review only\n").unwrap();
    success(exp(
        &topic,
        &[
            "commit",
            "--author",
            "Example <example@example.test>",
            "-m",
            "Review edit",
        ],
    ));
    let sent = success(exp(&topic, &["git", "push"]));
    assert!(sent.contains("upstream=origin/review") && sent.contains("publication=acknowledged"));
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b"")),
        old
    );
    assert_eq!(
        git(&f.git, &["show", "refs/heads/review:README"], b""),
        b"review only\n"
    );
    success(exp(&topic, &["git", "fetch"]));
    let review_tip = repo.git_upstream(&review).unwrap().unwrap();
    assert_eq!(review_tip.tip.generation, 2);
    assert_eq!(
        review_tip.commit,
        text(git(&f.git, &["rev-parse", "refs/heads/review"], b""))
            .parse()
            .unwrap()
    );
    assert_eq!(
        repo.default_git_upstream()
            .unwrap()
            .unwrap()
            .tracked
            .tip
            .generation,
        1
    );
    success(exp(&topic, &["branch", "detach"]));
    success(exp(&main, &["branch", "rename", "topic", "after-review"]));
    success(exp(
        &main,
        &[
            "worktree",
            "add",
            restored.to_str().unwrap(),
            "--branch",
            "after-review",
        ],
    ));
    assert!(active(&restored).contains("local-branch=\"after-review\""));
    assert!(active(&restored).contains("upstream=origin/review"));
    success(exp(&restored, &["git", "upstream", "clear"]));
    assert!(active(&restored).contains("no Git upstream configured"));
    assert_eq!(repo.git_upstream(&review).unwrap().unwrap(), review_tip);
    assert!(active(&main).contains("upstream=origin/main"));

    let advanced = f.advance();
    let https = Default::default();
    let fetched =
        Repository::fetch_git_for_pull_from(&main, None, "pin-main-default", &https).unwrap();
    assert_eq!(fetched.receipt().name.as_str(), "origin/main");
    let expected = fetched.receipt().after.revision;
    repo.configure_git_upstream(Some(&review)).unwrap();
    // The next command will use the new default. The observed pull still
    // belongs to the original upstream, not the now-selected review branch.
    let moved = Repository::advance_git_pull(
        &main,
        fetched,
        "local-00000000000000000000000000000032",
        &https,
    )
    .unwrap()
    .unwrap();
    assert_eq!(moved.after.revision, Some(expected));
    assert_eq!(repo.git_origin(expected).unwrap().unwrap().commit, advanced);
    assert_eq!(fs::read(main.join("upstream")).unwrap(), b"upstream only\n");
    assert_eq!(repo.default_git_upstream().unwrap().unwrap().name, review);
    git(&f.git, &["fsck", "--full", "--strict"], b"");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn clone_opens_a_native_branch_and_binds_the_same_snapshot_for_push() {
    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let native = root.join("native");
    let remote = f.git.canonicalize().unwrap();
    let args = [
        "--experimental",
        "git",
        "clone",
        remote.to_str().unwrap(),
        native.to_str().unwrap(),
        "--branch",
        "main",
    ];
    let before = objects(&f.git);
    let clone = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap()
    };
    let stale = clone(
        &[
            &args[..],
            &["--commit", "0000000000000000000000000000000000000001"],
        ]
        .concat(),
    );
    assert!(!stale.status.success());
    assert!(
        String::from_utf8_lossy(&stale.stderr).contains("stale Git branch tip"),
        "{stale:?}"
    );
    assert!(!native.exists());
    fs::create_dir(&native).unwrap();
    fs::write(native.join("keep"), b"leave me").unwrap();
    assert!(!clone(&args).status.success());
    assert_eq!(fs::read(native.join("keep")).unwrap(), b"leave me");
    assert!(!native.join(".avc").exists());
    fs::remove_dir_all(&native).unwrap();
    let out = success(clone(&args));
    assert!(out.contains(&f.commit.to_string()));
    assert_eq!(objects(&f.git), before);
    assert!(success(cli(&native, &["status"])).contains("Branch: main"));
    assert!(!native.join(".git").exists());
    assert_eq!(
        fs::read(native.join("README")).unwrap(),
        b"line one\r\nline two\n"
    );
    assert_eq!(
        fs::read_link(native.join("link")).unwrap(),
        Path::new("README")
    );
    let store = Repository::open(&native).unwrap();
    let name = "origin/main".parse().unwrap();
    let tracked = store.git_upstream(&name).unwrap().unwrap();
    let route = store.default_git_upstream().unwrap().unwrap();
    assert_eq!(route.name, name);
    assert_eq!(route.tracked, tracked);
    assert_eq!(route.branch.as_str(), "main");
    let anchor = store.status().unwrap().revision.unwrap();
    assert_eq!(tracked.tip.revision, anchor);
    assert_eq!(tracked.commit, f.commit);
    assert_eq!(store.git_origin(anchor).unwrap().unwrap().raw_commit, f.raw);
    fs::write(native.join("README"), b"native edit\r\n").unwrap();
    success(cli(
        &native,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada <ada@example.test>",
            "-m",
            "Edit README",
        ],
    ));
    let selected = store.status().unwrap();
    fs::write(native.join("README"), b"later live edit").unwrap();
    let push = cli(&native, &["--experimental", "git", "push"]);
    let hint = String::from_utf8(push.stderr.clone()).unwrap();
    let output = success(push);
    let key = hint.split_whitespace().last().unwrap();
    assert!(hint.contains("git push --resume"));
    let Some(Receipt::GitPush(pushed)) = store.receipt(key).unwrap() else {
        panic!("missing push intent for {key}");
    };
    assert!(pushed.acknowledged);
    assert_eq!(Some(pushed.revision), selected.revision);
    assert_eq!(pushed.expected, f.commit);
    assert_eq!(pushed.generation, 1);
    assert_eq!(
        success(cli(
            &native,
            &["--experimental", "git", "push", "--resume", key]
        )),
        output
    );
    assert!(
        !cli(
            &native,
            &[
                "--experimental",
                "git",
                "push",
                "--resume",
                key,
                "--upstream",
                "origin/main"
            ]
        )
        .status
        .success()
    );
    let git_child = pushed.candidate.to_string();
    let git_child = git_child.strip_prefix("sha1:").unwrap();
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b"")),
        git_child
    );
    assert_eq!(
        text(git(&f.git, &["show", "-s", "--format=%P", git_child], b"")),
        f.commit.to_string().strip_prefix("sha1:").unwrap()
    );
    assert_eq!(
        git(&f.git, &["show", &format!("{git_child}:README")], b""),
        b"native edit\r\n"
    );
    success(cli(
        &native,
        &[
            "--experimental",
            "git",
            "fetch",
            "--upstream",
            "origin/main",
        ],
    ));
    let tracked = store.git_upstream(&name).unwrap().unwrap();
    assert_eq!(tracked.tip.generation, 2);
    assert_eq!(tracked.commit, pushed.candidate);
    assert_eq!(store.status().unwrap(), selected);
    assert_eq!(fs::read(native.join("README")).unwrap(), b"later live edit");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_pull_applies_only_its_exact_observation_to_the_pinned_editor() {
    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let native = root.join("pull-editor");
    let upstream = "origin/main".parse().unwrap();
    let https = avc::git::GitHttpsOptions::default();
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&root)
            .args([
                "--experimental",
                "git",
                "clone",
                f.git.canonicalize().unwrap().to_str().unwrap(),
                native.to_str().unwrap(),
                "--branch",
                "main",
            ])
            .output()
            .unwrap(),
    );
    let pull = || {
        cli(
            &native,
            &["--experimental", "git", "pull", "--upstream", "origin/main"],
        )
    };
    let mut repo = Repository::open(&native).unwrap();
    let before = repo.status().unwrap();
    let inode = fs::metadata(&native).unwrap().ino();
    fs::write(native.join("editor-note"), b"unrelated live file").unwrap();
    let unchanged = cli(&native, &["--experimental", "git", "pull"]);
    assert!(unchanged.status.success(), "{unchanged:?}");
    assert!(text(unchanged.stdout).contains("already at the fetched Git tip"));
    assert_eq!(repo.status().unwrap(), before);

    let tip = f.advance();
    let observed =
        Repository::fetch_git_for_pull_from(&native, None, "pull-observation", &https).unwrap();
    assert_eq!(observed.receipt().name, upstream);
    let anchor = observed.receipt().after.revision;
    let repeated = repo
        .observe_git_upstream(&upstream, "same-oid-new-generation", &https)
        .unwrap();
    assert_eq!(repeated.after.revision, anchor);
    assert_ne!(
        repeated.after.generation,
        observed.receipt().after.generation
    );
    let stale = Repository::replay_or_prepare_git_pull(
        &native,
        observed,
        "local-00000000000000000000000000000011",
        &https,
        None,
    )
    .unwrap_err();
    assert!(
        stale.to_string().contains("upstream changed after fetch"),
        "{stale}"
    );
    assert_eq!(repo.status().unwrap(), before);
    assert!(!native.join("upstream").exists());

    let observed =
        Repository::fetch_git_for_pull(&native, &upstream, "different-branch-observation", &https)
            .unwrap();
    let other = "other".parse().unwrap();
    repo.change_branch(
        avc::repository::BranchAction::New,
        &other,
        before.generation,
        "attach-different-branch",
    )
    .unwrap();
    let pinned = repo.branch_context().unwrap();
    assert_eq!(pinned.0.revision, before.revision);
    let key = "local-00000000000000000000000000000012";
    let stale =
        Repository::replay_or_prepare_git_pull(&native, observed, key, &https, None).unwrap_err();
    assert!(
        stale.to_string().contains("changed during fetch"),
        "{stale}"
    );
    assert_eq!(repo.branch_context().unwrap(), pinned);
    assert!(repo.receipt(key).unwrap().is_none());
    let no_default = cli(&native, &["--experimental", "git", "pull"]);
    assert!(!no_default.status.success());
    assert!(text(no_default.stderr).contains("no Git upstream configured for this branch"));

    fs::write(native.join("upstream"), b"do not replace my draft").unwrap();
    let blocked = pull();
    assert!(!blocked.status.success(), "{blocked:?}");
    assert!(text(blocked.stderr).contains("Fetch is recorded"));
    assert_eq!(repo.branch_context().unwrap(), pinned);
    assert_eq!(
        fs::read(native.join("upstream")).unwrap(),
        b"do not replace my draft"
    );
    let kept = repo.git_upstream(&upstream).unwrap().unwrap();
    assert_eq!((kept.tip.revision, kept.commit), (anchor, tip));

    fs::rename(native.join("upstream"), native.join("draft-saved")).unwrap();
    let applied = pull();
    assert!(applied.status.success(), "{applied:?}");
    assert!(text(applied.stdout).contains("operation=git-advance-here"));
    let (selected, branch) = repo.branch_context().unwrap();
    assert_eq!(branch, Some(other));
    assert_eq!(selected.revision, Some(anchor));
    assert_eq!(fs::metadata(&native).unwrap().ino(), inode);
    assert_eq!(
        fs::read(native.join("editor-note")).unwrap(),
        b"unrelated live file"
    );
    assert_eq!(
        fs::read(native.join("draft-saved")).unwrap(),
        b"do not replace my draft"
    );
    assert_eq!(
        fs::read(native.join("upstream")).unwrap(),
        git(&f.git, &["show", "refs/heads/main:upstream"], b"")
    );

    // A native commit also represents the exact Git tip after publication;
    // fetching it again must not replace its ID with the import anchor.
    fs::write(native.join("authored"), b"native authored bytes\n").unwrap();
    success(cli(
        &native,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada <ada@example.test>",
            "-m",
            "Native edit",
            "authored",
        ],
    ));
    let authored = repo.status().unwrap();
    success(cli(
        &native,
        &["--experimental", "git", "push", "--upstream", "origin/main"],
    ));
    let same = pull();
    assert!(same.status.success(), "{same:?}");
    assert!(text(same.stdout).contains("already at the fetched Git tip"));
    assert_eq!(repo.status().unwrap(), authored);
    assert_ne!(
        repo.git_upstream(&upstream).unwrap().unwrap().tip.revision,
        authored.revision.unwrap()
    );

    // A projection-only pull must check retained mappings even at an equal
    // Git tip. This mapping is not a substitute for deriving the identity.
    let revision = authored.revision.unwrap();
    repo.export_git(&f.git, revision).unwrap();
    let git_before = objects(&f.git);
    let db = rusqlite::Connection::open(native.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("DROP TRIGGER git_exports_no_update")
        .unwrap();
    let mut wrong = [9_u8; 21];
    wrong[0] = 1;
    assert_eq!(
        db.execute(
            "UPDATE git_exports SET commit_oid = ?1 WHERE revision = ?2",
            rusqlite::params![wrong.as_slice(), revision.to_bytes().unwrap().as_slice()],
        )
        .unwrap(),
        1
    );
    let refused = cli(
        &native,
        &[
            "--experimental",
            "git",
            "pull",
            "--rebase",
            "--prepare",
            "--upstream",
            "origin/main",
        ],
    );
    assert!(!refused.status.success(), "{refused:?}");
    let error = text(refused.stderr);
    assert!(
        error.contains("retained Git export mapping disagrees"),
        "{error}"
    );
    assert_eq!(repo.status().unwrap(), authored);
    assert_eq!(objects(&f.git), git_before);
    assert_eq!(
        fs::read(native.join("authored")).unwrap(),
        b"native authored bytes\n"
    );
    assert!(Repository::pending_switch(&native).unwrap().is_none());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_contains_distinguishes_equal_trees_from_a_review_merged_through_its_second_parent() {
    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let work = root.join("review");
    let git_dir = f.git.canonicalize().unwrap();
    let upstream: RefName = "origin/main".parse().unwrap();
    let https = avc::git::GitHttpsOptions::default();
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&root)
            .args(["--experimental", "git", "clone"])
            .arg(&git_dir)
            .arg(&work)
            .args(["--branch", "main"])
            .output()
            .unwrap(),
    );
    success(cli(&work, &["--experimental", "branch", "new", "review"]));
    fs::write(work.join("proposed"), b"review bytes\n").unwrap();
    success(cli(
        &work,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada <ada@example.test>",
            "-m",
            "Review",
            "proposed",
        ],
    ));
    let mut repo = Repository::open(&work).unwrap();
    let revision = repo.status().unwrap().revision.unwrap();
    success(cli(
        &work,
        &[
            "--experimental",
            "git",
            "push",
            "--upstream",
            "origin/main",
            "--create",
            "refs/heads/review",
        ],
    ));
    let review = text(git(&git_dir, &["rev-parse", "refs/heads/review"], b""));
    let tree = text(git(
        &git_dir,
        &["rev-parse", "refs/heads/review^{tree}"],
        b"",
    ));
    let base = text(git(&git_dir, &["rev-parse", "refs/heads/main"], b""));
    let squash = hash(
        &git_dir,
        "commit",
        &commit_bytes(&tree, Some(&base), b"Independent same tree\n"),
    );
    git(
        &git_dir,
        &["update-ref", "refs/heads/main", &squash, &base],
        b"",
    );
    let check = || {
        cli(
            &work,
            &[
                "git",
                "contains",
                &revision.to_string(),
                "--upstream",
                "origin/main",
            ],
        )
    };
    let outdated = check();
    assert!(!outdated.status.success());
    assert!(outdated.stdout.is_empty());
    assert!(text(outdated.stderr).contains("stale Git branch tip"));
    let pin = repo
        .observe_git_upstream(&upstream, "squashed", &https)
        .unwrap()
        .after;
    fs::write(work.join("proposed"), b"live unpublished bytes\n").unwrap();
    let from = repo.branch_context().unwrap();
    let negative = success(check());
    assert!(
        negative.contains(&format!("projected=sha1:{review}")),
        "{negative}"
    );
    assert!(negative.ends_with("contained=false\n"), "{negative}");
    assert_eq!(repo.git_upstream(&upstream).unwrap().unwrap().tip, pin);

    let merged = text(git(
        &git_dir,
        &[
            "-c",
            "user.name=Peer",
            "-c",
            "user.email=peer@example.test",
            "commit-tree",
            &tree,
            "-p",
            &squash,
            "-p",
            &review,
            "-m",
            "Retain exact review history",
        ],
        b"",
    ));
    git(
        &git_dir,
        &["update-ref", "refs/heads/main", &merged, &squash],
        b"",
    );
    let pin = repo
        .observe_git_upstream(&upstream, "merged", &https)
        .unwrap()
        .after;
    let records = counts(&work);
    let present = objects(&git_dir);
    let positive = success(check());
    assert_eq!(
        positive,
        format!(
            "revision={revision} projected=sha1:{review} upstream=origin/main observed={} generation={} tip=sha1:{merged} contained=true\n",
            pin.revision, pin.generation,
        )
    );
    assert_eq!(repo.git_upstream(&upstream).unwrap().unwrap().tip, pin);
    assert_eq!(repo.branch_context().unwrap(), from);
    assert_eq!(
        fs::read(work.join("proposed")).unwrap(),
        b"live unpublished bytes\n"
    );
    assert_eq!(counts(&work), records);
    assert_eq!(objects(&git_dir), present);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_pull_merge_keeps_the_exact_published_head_through_a_peers_second_parent() {
    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let native = root.join("merge-editor");
    let upstream: RefName = "origin/main".parse().unwrap();
    let https = avc::git::GitHttpsOptions::default();
    let who = "Ada <ada@example.test>";
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&root)
            .args(["--experimental", "git", "clone"])
            .arg(f.git.canonicalize().unwrap())
            .arg(&native)
            .args(["--branch", "main"])
            .output()
            .unwrap(),
    );
    let pull = |extra: &[&str]| {
        cli_command(
            &native,
            &[
                "--experimental",
                "git",
                "pull",
                "--upstream",
                "origin/main",
                "--merge",
            ],
        )
        .env("AVC_AUTHOR", who)
        .args(extra)
        .output()
        .unwrap()
    };
    let push = || {
        success(cli(
            &native,
            &["--experimental", "git", "push", "--upstream", "origin/main"],
        ))
    };
    let mut repo = Repository::open(&native).unwrap();
    let original = repo.status().unwrap();
    assert!(success(pull(&["--rebase"])).contains("already contains"));
    assert_eq!(repo.status().unwrap(), original);
    f.advance();
    assert!(success(pull(&["--rebase"])).contains("operation=git-advance-here"));
    assert_ne!(repo.status().unwrap(), original);

    let inode = fs::metadata(&native).unwrap().ino();
    fs::write(native.join("README"), b"shared native bytes\n").unwrap();
    success(cli(
        &native,
        &[
            "--experimental",
            "commit",
            "--author",
            who,
            "-m",
            "Native contribution",
        ],
    ));
    let authored = repo.status().unwrap();
    let head = authored.revision.unwrap();
    push();
    assert!(success(pull(&[])).contains("already contains"));
    assert_eq!(repo.status().unwrap(), authored);
    let published = text(git(&f.git, &["rev-parse", "refs/heads/main"], b""));
    let result = hash(&f.git, "blob", b"peer contribution\n");
    let added = format!("100644 blob {result}\tpeer-file\0");
    let mut listing = f.listing.clone();
    listing.extend_from_slice(added.as_bytes());
    let side_tree = text(git(&f.git, &["mktree", "-z"], &listing));
    let take_commit = |tree: &str, parents: &[&str], message: &str| {
        let mut args = vec![
            "-c",
            "user.name=Peer",
            "-c",
            "user.email=peer@example.test",
            "commit-tree",
            tree,
            "-m",
            message,
        ];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        text(git(&f.git, &args, b""))
    };
    let first = f.commit.to_string().replace("sha1:", "");
    let side = take_commit(&side_tree, &[&first], "Peer branch");
    let mut listing = git(&f.git, &["ls-tree", "-z", &published], b"");
    listing.extend_from_slice(added.as_bytes());
    let tree = text(git(&f.git, &["mktree", "-z"], &listing));
    let merged = take_commit(&tree, &[&side, &published], "Peer merge");
    git(
        &f.git,
        &["update-ref", "refs/heads/main", &merged, &published],
        b"",
    );

    let prior = repo.git_upstream(&upstream).unwrap().unwrap().tip;
    let invalid_author = pull(&["--rebase", "--author", "not a Git identity"]);
    assert!(!invalid_author.status.success(), "{invalid_author:?}");
    assert!(text(invalid_author.stderr).contains("Git identity"));
    assert_eq!(repo.git_upstream(&upstream).unwrap().unwrap().tip, prior);

    let observed =
        Repository::fetch_git_for_pull(&native, &upstream, "pull-merge-pin", &https).unwrap();
    let anchor = observed.receipt().after.revision;
    let repeat = repo
        .observe_git_upstream(&upstream, "pull-merge-same-tip", &https)
        .unwrap();
    assert_eq!(repeat.after.revision, anchor);
    let key = "local-000000000000000000000000000000ab";
    let stale = Repository::merge_replay_git_pull(&native, observed, key, &https, who, "stale")
        .unwrap_err();
    assert!(stale.to_string().contains("upstream changed after fetch"));
    assert_eq!(repo.status().unwrap(), authored);
    assert!(repo.receipt(key).unwrap().is_none());
    assert!(!native.join("peer-file").exists());

    let unpublished = root.join("unpublished-editor");
    Repository::add_worktree(&native, Some(head), &unpublished).unwrap();
    success(cli(
        &unpublished,
        &["--experimental", "branch", "new", "unpublished"],
    ));
    fs::write(unpublished.join("README"), b"not published\n").unwrap();
    success(cli(
        &unpublished,
        &[
            "--experimental",
            "commit",
            "--author",
            who,
            "-m",
            "Local only",
        ],
    ));
    let local = Repository::open(&unpublished).unwrap();
    let local_pin = local.branch_context().unwrap();
    let diverged = cli(
        &unpublished,
        &[
            "--experimental",
            "git",
            "pull",
            "--upstream",
            "origin/main",
            "--merge",
            "--author",
            who,
        ],
    );
    assert!(!diverged.status.success(), "{diverged:?}");
    let error = text(diverged.stderr);
    assert!(
        error.contains("not a proven fast-forward") && error.contains("Fetch is recorded"),
        "{error}"
    );
    assert_eq!(local.branch_context().unwrap(), local_pin);
    assert_eq!(
        fs::read(unpublished.join("README")).unwrap(),
        b"not published\n"
    );
    assert!(!unpublished.join("peer-file").exists());

    // A default-route pull must keep the exact shared native commit, even
    // though the remote merge reaches it only through its second parent.
    success(cli(
        &unpublished,
        &["--experimental", "git", "upstream", "use", "origin/main"],
    ));
    let pull_both = || {
        cli(
            &unpublished,
            &[
                "--experimental",
                "git",
                "pull",
                "--merge",
                "--rebase",
                "--prepare",
                "--author",
                who,
            ],
        )
    };
    let folder = fs::metadata(&unpublished).unwrap().ino();
    fs::write(unpublished.join("note"), b"keep live note").unwrap();
    fs::write(unpublished.join("peer-file"), b"obstructing edit").unwrap();
    let obstructed = pull_both();
    assert!(!obstructed.status.success());
    assert!(text(obstructed.stderr).contains("peer-file"));
    assert_eq!(local.branch_context().unwrap(), local_pin);
    assert!(Repository::pending_switch(&unpublished).unwrap().is_none());
    assert_eq!(
        fs::read(unpublished.join("peer-file")).unwrap(),
        b"obstructing edit"
    );
    fs::remove_file(unpublished.join("peer-file")).unwrap();
    let output = success(pull_both());
    assert!(output.contains("operation=git-rebase-here"), "{output}");
    let replayed = local.status().unwrap();
    let tip = local.revision(replayed.revision.unwrap()).unwrap();
    let before = local.revision(local_pin.0.revision.unwrap()).unwrap();
    assert_eq!(
        (tip.change, tip.author, tip.message),
        (before.change, before.author, before.message)
    );
    let merge = local.revision(tip.parents[0]).unwrap();
    assert_eq!(merge.parents, [head, anchor]);
    assert_eq!(merge.root, local.revision(anchor).unwrap().root);
    assert_eq!(fs::metadata(&unpublished).unwrap().ino(), folder);
    assert_eq!(
        fs::read(unpublished.join("README")).unwrap(),
        b"not published\n"
    );
    assert_eq!(
        fs::read(unpublished.join("peer-file")).unwrap(),
        b"peer contribution\n"
    );
    assert_eq!(
        fs::read(unpublished.join("note")).unwrap(),
        b"keep live note"
    );
    assert!(success(pull_both()).contains("already contains"));
    assert_eq!(local.status().unwrap(), replayed);
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b"")),
        merged
    );

    // An overlapping live addition blocks application but not the fetch.
    fs::write(native.join("README"), b"unrelated live edit").unwrap();
    fs::write(native.join("peer-file"), b"obstruction").unwrap();
    let blocked = pull(&[]);
    assert!(!blocked.status.success(), "{blocked:?}");
    assert!(text(blocked.stderr).contains("Fetch is recorded"));
    assert_eq!(fs::read(native.join("peer-file")).unwrap(), b"obstruction");
    assert_eq!(repo.status().unwrap(), authored);
    assert_eq!(
        repo.git_upstream(&upstream).unwrap().unwrap().tip.revision,
        anchor
    );
    fs::rename(native.join("peer-file"), native.join("draft")).unwrap();

    let output = success(pull(&["--rebase", "-m", "Integrate peer merge"]));
    assert!(output.contains("operation=git-merge-here"), "{output}");
    let integrated = repo.status().unwrap();
    let revision = repo.revision(integrated.revision.unwrap()).unwrap();
    assert_eq!(revision.parents, [head, anchor]);
    assert_eq!(revision.root, repo.revision(anchor).unwrap().root);
    assert_eq!(revision.author, who);
    assert_eq!(revision.message, "Integrate peer merge");
    assert!(success(pull(&[])).contains("already contains"));
    assert_eq!(repo.status().unwrap(), integrated);
    assert_eq!(fs::metadata(&native).unwrap().ino(), inode);
    assert_eq!(
        fs::read(native.join("README")).unwrap(),
        b"unrelated live edit"
    );
    assert_eq!(fs::read(native.join("draft")).unwrap(), b"obstruction");
    assert_eq!(
        fs::read(native.join("peer-file")).unwrap(),
        b"peer contribution\n"
    );
    push();
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main^1"], b"")),
        published
    );
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main^2"], b"")),
        merged
    );
    git(&f.git, &["fsck", "--strict"], b"");
}

#[test]
fn git_update_moves_the_branch_only_after_a_verified_worktree_is_visible() {
    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let native = root.join("native");
    let parent = root.join("updates");
    fs::create_dir(&parent).unwrap();
    let destination = parent.join("next");
    let stranded = root.join("stranded");
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&root)
            .args([
                "--experimental",
                "git",
                "clone",
                f.git.canonicalize().unwrap().to_str().unwrap(),
                native.to_str().unwrap(),
                "--branch",
                "main",
            ])
            .output()
            .unwrap(),
    );
    let fetch = || {
        success(cli(
            &native,
            &[
                "--experimental",
                "git",
                "fetch",
                "--upstream",
                "origin/main",
            ],
        ))
    };
    let update = |to: &Path, key| {
        cli(
            &native,
            &[
                "--experimental",
                "git",
                "update",
                "--upstream",
                "origin/main",
                "--to",
                to.to_str().unwrap(),
                "--request-key",
                key,
            ],
        )
    };
    let rejects = |out: std::process::Output, reason| {
        assert!(!out.status.success(), "{out:?}");
        let error = String::from_utf8(out.stderr).unwrap();
        assert!(error.contains(reason), "{error}");
    };
    let repo = Repository::open(&native).unwrap();
    let original = repo.status().unwrap();
    fs::write(native.join("README"), b"local unsaved bytes").unwrap();
    rejects(update(&destination, "not-new"), "already based on");
    assert!(!destination.exists());

    let unrelated = hash(
        &f.git,
        "commit",
        &commit_bytes(&f.tree, None, b"Unrelated root\n"),
    );
    let unrelated_tip = hash(
        &f.git,
        "commit",
        &commit_bytes(&f.tree, Some(&unrelated), b"Unrelated tip\n"),
    );
    git(
        &f.git,
        &["update-ref", "refs/heads/main", &unrelated_tip],
        b"",
    );
    fetch();
    rejects(
        update(&destination, "diverged"),
        "not a proven fast-forward",
    );
    assert!(!destination.exists());

    // A well-formed payload in the wrong slot fools Git's unverified graph
    // walk into treating the unrelated branch as a descendant of our base.
    let base = f.commit.to_string().replace("sha1:", "");
    let forged_parent = hash(
        &f.git,
        "commit",
        &commit_bytes(&f.tree, Some(&base), b"Wrong slot\n"),
    );
    let slot = |oid: &str| f.git.join("objects").join(&oid[..2]).join(&oid[2..]);
    let wrong = slot(&unrelated);
    fs::remove_file(&wrong).unwrap();
    fs::copy(slot(&forged_parent), &wrong).unwrap();
    git(
        &f.git,
        &["merge-base", "--is-ancestor", &base, &unrelated_tip],
        b"",
    );
    rejects(
        update(&destination, "corrupt-ancestry"),
        "commit hash mismatch",
    );
    assert!(!destination.exists());
    assert_eq!(repo.status().unwrap(), original);
    assert!(repo.receipt("corrupt-ancestry").unwrap().is_none());

    git(&f.git, &["update-ref", "refs/heads/main", &base], b"");
    let middle = f.advance().to_string().replace("sha1:", "");
    rejects(update(&destination, "stale"), "stale Git branch tip");
    let tree = text(git(
        &f.git,
        &["rev-parse", &format!("{middle}^{{tree}}")],
        b"",
    ));
    let tip = hash(
        &f.git,
        "commit",
        &commit_bytes(&tree, Some(&middle), b"Second advance\n"),
    );
    git(&f.git, &["update-ref", "refs/heads/main", &tip], b"");
    fetch();
    let pin = repo
        .git_upstream(&"origin/main".parse().unwrap())
        .unwrap()
        .unwrap();
    let upstream_objects = objects(&f.git);
    let db = rusqlite::Connection::open(native.join(".avc/store.sqlite")).unwrap();

    // Both saved anchors must verify, including the old source that won't be
    // materialized. Refusal must precede registration and branch handoff.
    let incoming_root = repo.revision(pin.tip.revision).unwrap().root;
    assert_ne!(original.root, incoming_root);
    let worktrees = || {
        db.query_row("SELECT count(*) FROM worktrees", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let before_count = worktrees();
    let immutable: String = db
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name = 'objects_no_update'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    for (id, key) in [
        (original.root, "damaged-basis"),
        (incoming_root, "damaged-target"),
    ] {
        let id = id.to_bytes().unwrap();
        let payload: Vec<u8> = db
            .query_row(
                "SELECT payload FROM objects WHERE id = ?1",
                [id.as_slice()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            db.execute(
                "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
                [id.as_slice()]
            )
            .unwrap(),
            1
        );
        rejects(update(&destination, key), "hash mismatch");
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);
        assert_eq!(worktrees(), before_count);
        assert_eq!(repo.status().unwrap(), original);
        assert_eq!(repo.branch_context().unwrap().1.unwrap().as_str(), "main");
        assert_eq!(
            fs::read(native.join("README")).unwrap(),
            b"local unsaved bytes"
        );
        assert!(repo.receipt(key).unwrap().is_none());
        assert_eq!(
            db.execute(
                "UPDATE objects SET payload = ?1 WHERE id = ?2",
                rusqlite::params![payload, id.as_slice()]
            )
            .unwrap(),
            1
        );
    }

    db.execute_batch(&immutable).unwrap();

    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("sentinel"), b"keep").unwrap();
    rejects(update(&destination, "exists"), "already exists");
    assert_eq!(fs::read(destination.join("sentinel")).unwrap(), b"keep");
    fs::remove_dir_all(&destination).unwrap();

    // Deny the last write after both generation steps and the branch transfer.
    // The transaction must leave the already-published worktree detached.
    db.execute_batch("CREATE TRIGGER test_interrupt_update BEFORE INSERT ON git_branch_updates BEGIN SELECT RAISE(ABORT, 'deny update receipt'); END").unwrap();
    rejects(update(&stranded, "abort"), "deny update receipt");
    assert_eq!(repo.status().unwrap(), original);
    assert_eq!(repo.branch_context().unwrap().1.unwrap().as_str(), "main");
    let detached = Repository::open(&stranded)
        .unwrap()
        .branch_context()
        .unwrap();
    assert!(detached.1.is_none());
    assert_eq!(detached.0.revision, Some(pin.tip.revision));
    assert_eq!(detached.0.generation, 0);
    assert!(repo.receipt("abort").unwrap().is_none());
    db.execute_batch("DROP TRIGGER test_interrupt_update")
        .unwrap();

    // Advance only the observation generation between proof and handoff. The
    // same Git OID is not enough to own the originally checked native lease.
    let refreshed = root.join("refreshed");
    db.execute_batch("CREATE TRIGGER test_refresh_update AFTER INSERT ON worktrees BEGIN
        INSERT INTO operations(request_key, kind, ref_name, before_ref_generation, after_ref_generation, after_ref_revision, git_commit)
        SELECT 'competing-refresh', 'refresh-git', ref_name, after_ref_generation, after_ref_generation + 1, after_ref_revision, git_commit
        FROM operations WHERE ref_name = 'origin/main' ORDER BY after_ref_generation DESC LIMIT 1;
        END").unwrap();
    rejects(
        update(&refreshed, "stale-lease"),
        "upstream observation changed",
    );
    assert_eq!(repo.status().unwrap(), original);
    assert!(
        Repository::open(&refreshed)
            .unwrap()
            .branch_context()
            .unwrap()
            .1
            .is_none()
    );
    db.execute_batch("DROP TRIGGER test_refresh_update")
        .unwrap();

    let output = success(update(&destination, "advance"));
    assert!(
        output.contains(&format!("target={}", pin.tip.revision)),
        "{output}"
    );
    assert_eq!(
        fs::read(native.join("README")).unwrap(),
        b"local unsaved bytes"
    );
    let (old, branch) = repo.branch_context().unwrap();
    assert!(branch.is_none());
    assert_eq!(old.root, original.root);
    assert_eq!(old.revision, original.revision);
    assert_eq!(old.generation, original.generation + 1);
    let new_repo = Repository::open(&destination).unwrap();
    let (new, branch) = new_repo.branch_context().unwrap();
    assert_eq!(new.revision, Some(pin.tip.revision));
    assert_eq!(new.generation, 1);
    assert_eq!(branch.unwrap().as_str(), "main");
    assert!(!destination.join(".git").exists());
    assert_eq!(
        fs::read(destination.join("README")).unwrap(),
        b"line one\r\nline two\n"
    );
    assert!(!native.join("upstream").exists());
    assert_eq!(
        fs::read(destination.join("upstream")).unwrap(),
        b"upstream only\n"
    );
    let arrival = success(cli(&destination, &["history", "operations"]));
    assert!(arrival.contains("operation=git-update-arrive"), "{arrival}");
    let arrival_key = arrival
        .split_once("request=\"")
        .unwrap()
        .1
        .split_once('\"')
        .unwrap()
        .0;
    let Some(Receipt::Selection(departure)) = repo.receipt("advance").unwrap() else {
        panic!("missing departure")
    };
    let Some(Receipt::Selection(arrival)) = new_repo.receipt(arrival_key).unwrap() else {
        panic!("missing arrival")
    };
    assert!(
        matches!(departure.operation, Operation::GitBranchUpdate(update) if !update.arrival && update.revision == pin.tip.revision)
    );
    assert!(
        matches!(arrival.operation, Operation::GitBranchUpdate(update) if update.arrival && update.revision == pin.tip.revision)
    );
    rejects(
        cli(&destination, &["--experimental", "history", "undo"]),
        "undo does not change branch attachment",
    );
    assert_eq!(objects(&f.git), upstream_objects);
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b"")),
        tip
    );

    // After acknowledgment loss, replay does not even require the remote.
    let away = root.join("away.git");
    fs::rename(&f.git, &away).unwrap();
    fs::write(destination.join("README"), b"new worktree edit").unwrap();
    assert_eq!(success(update(&destination, "advance")), output);
    assert_eq!(
        fs::read(destination.join("README")).unwrap(),
        b"new worktree edit"
    );
    rejects(update(&root.join("other"), "advance"), "request key reused");
    success(cli(
        &destination,
        &[
            "--experimental",
            "commit",
            "-m",
            "Local",
            "--author",
            "Ada <ada@example.test>",
        ],
    ));
    let local = new_repo.branch_context().unwrap();
    let other = root.join("other");
    let update_local = || {
        cli(
            &destination,
            &[
                "--experimental",
                "git",
                "update",
                "--upstream",
                "origin/main",
                "--to",
                other.to_str().unwrap(),
            ],
        )
    };
    assert!(!update_local().status.success());
    assert!(!other.exists());
    // A new request needs the remote even though an existing receipt does
    // not. When available, it still cannot advance over unpublished work.
    fs::rename(&away, &f.git).unwrap();
    rejects(update_local(), "requires an exact linear advance");
    fs::rename(&f.git, &away).unwrap();
    assert!(!other.exists());
    assert_eq!(new_repo.branch_context().unwrap(), local);

    // Retrying the committed request reuses its exact original destination
    // argument, not a fresh filesystem resolution of the directory.
    let parked = root.join("updates-parked");
    fs::rename(&parent, &parked).unwrap();
    assert_eq!(success(update(&destination, "advance")), output);
    assert!(!destination.exists());
    assert_eq!(
        fs::read(parked.join("next/README")).unwrap(),
        b"new worktree edit"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn native_publication_continues_linear_peer_history_in_the_same_folder() {
    use std::os::unix::fs::MetadataExt as _;
    let f = Fixture::with_raw_name(false);
    let dir = f._temp.path().canonicalize().unwrap();
    let native = dir.join("editor");
    let peer = dir.join("peer");
    let remote = f.git.canonicalize().unwrap();
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&dir)
            .args([
                "--experimental",
                "git",
                "clone",
                remote.to_str().unwrap(),
                native.to_str().unwrap(),
                "--branch",
                "main",
            ])
            .output()
            .unwrap(),
    );
    let repo = Repository::open(&native).unwrap();
    let name: RefName = "origin/main".parse().unwrap();
    let avc = |cwd: &Path, command| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(cwd)
            .args([
                "--experimental",
                "git",
                command,
                "--upstream",
                "origin/main",
            ])
            .output()
            .unwrap()
    };
    let authored = |path, value| {
        fs::write(native.join(path), value).unwrap();
        success(cli(
            &native,
            &[
                "--experimental",
                "commit",
                "--author",
                "AVC <avc@example.test>",
                "-m",
                path,
                path,
            ],
        ));
        repo_head(&native)
    };
    let a = authored("native-a", b"published by AVC\n".as_slice());
    success(avc(&native, "push"));
    let tip = || text(git(&remote, &["rev-parse", "refs/heads/main"], b""));
    let a_git = tip();
    git(
        &dir,
        &[
            "clone",
            "--branch",
            "main",
            remote.to_str().unwrap(),
            peer.to_str().unwrap(),
        ],
        b"",
    );
    let peer_commit = |message| {
        git(
            &peer,
            &[
                "-c",
                "user.name=Peer",
                "-c",
                "user.email=peer@example.test",
                "commit",
                "-am",
                message,
            ],
            b"",
        );
        text(git(&peer, &["rev-parse", "HEAD"], b""))
    };
    fs::write(peer.join("README"), b"intermediate README\n").unwrap();
    let x_git = peer_commit("Intermediate peer commit");
    fs::write(peer.join("README"), b"peer tip README\n").unwrap();
    let b_git = peer_commit("Peer tip");
    git(&peer, &["push", "origin", "main"], b"");
    let rewritten = hash(
        &remote,
        "commit",
        &commit_bytes(
            &text(git(&peer, &["rev-parse", "HEAD^{tree}"], b"")),
            Some(&f.commit.to_string()[5..]),
            b"Unrelated rewrite, equal tree\n",
        ),
    );
    git(
        &remote,
        &["update-ref", "refs/heads/main", &rewritten, &b_git],
        b"",
    );
    success(avc(&native, "fetch"));
    let cwd = native.join("a");
    let inode = fs::metadata(&cwd).unwrap().ino();
    fs::write(cwd.join("nested"), b"unrelated editor bytes").unwrap();
    let before = repo.status().unwrap();
    let db_before = counts(&native);
    let refused = avc(&cwd, "update");
    assert!(!refused.status.success() && text(refused.stderr).contains("exact linear advance"));
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(counts(&native), db_before);
    assert_eq!(Repository::pending_switch(&native).unwrap(), None);
    let gitlink_tree = text(git(
        &remote,
        &["mktree"],
        format!("160000 commit {a_git}\tsubmodule\n").as_bytes(),
    ));
    let unsupported = hash(
        &remote,
        "commit",
        &commit_bytes(&gitlink_tree, Some(&a_git), b"Unsupported intermediate\n"),
    );
    let endpoint_tree = text(git(
        &remote,
        &["rev-parse", &format!("{b_git}^{{tree}}")],
        b"",
    ));
    let following = hash(
        &remote,
        "commit",
        &commit_bytes(&endpoint_tree, Some(&unsupported), b"Remove the gitlink\n"),
    );
    git(
        &remote,
        &["update-ref", "refs/heads/main", &following, &rewritten],
        b"",
    );
    success(avc(&native, "fetch"));
    let db_before = counts(&native);
    let refused = avc(&cwd, "update");
    assert!(!refused.status.success() && text(refused.stderr).contains("gitlinks"));
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(counts(&native), db_before);
    assert_eq!(Repository::pending_switch(&native).unwrap(), None);
    git(
        &remote,
        &["update-ref", "refs/heads/main", &b_git, &following],
        b"",
    );
    assert_eq!(tip(), b_git);
    success(avc(&native, "fetch"));
    let observed = repo.git_upstream(&name).unwrap().unwrap();
    let args = [
        "--experimental",
        "git",
        "update",
        "--upstream",
        "origin/main",
        "--request-key",
        "local-00000000000000000000000000000017",
    ];
    let run_update = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&cwd)
            .args(args)
            .output()
            .unwrap()
    };
    let update = || run_update(&args);
    // A late refusal must roll both staged objects and raw origins back with
    // the worktree lease, before applying any live file move.
    let db = rusqlite::Connection::open(native.join(".avc/store.sqlite")).unwrap();
    let db_before = counts(&native);
    db.execute_batch(
        "CREATE TRIGGER refuse_move BEFORE INSERT ON branch_switches
                      BEGIN SELECT RAISE(ABORT, 'denied continuation lease'); END;",
    )
    .unwrap();
    let mut denied = args;
    *denied.last_mut().unwrap() = "local-00000000000000000000000000000018";
    let refusal = run_update(&denied);
    assert!(
        !refusal.status.success() && text(refusal.stderr).contains("denied continuation lease")
    );
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(counts(&native), db_before);
    assert_eq!(Repository::pending_switch(&native).unwrap(), None);
    assert_eq!(
        fs::read(native.join("README")).unwrap(),
        b"line one\r\nline two\n"
    );
    db.execute_batch("DROP TRIGGER refuse_move").unwrap();
    let receipt = success(update());
    let b = repo_head(&native);
    let x = repo.revision(b).unwrap().parents[0];
    assert_ne!(b, observed.tip.revision);
    assert_eq!(
        repo.revision(b).unwrap().root,
        repo.revision(observed.tip.revision).unwrap().root
    );
    assert_eq!(
        repo.git_origin(observed.tip.revision)
            .unwrap()
            .unwrap()
            .commit,
        b_git.parse().unwrap()
    );
    assert_eq!(
        repo.git_origin(b).unwrap().unwrap().commit,
        b_git.parse().unwrap()
    );
    assert_eq!(
        repo.git_origin(x).unwrap().unwrap().commit,
        x_git.parse().unwrap()
    );
    assert_eq!(repo.revision(x).unwrap().parents, [a]);
    assert_eq!(
        fs::read(native.join("README")).unwrap(),
        b"peer tip README\n"
    );
    assert_eq!(
        fs::read(cwd.join("nested")).unwrap(),
        b"unrelated editor bytes"
    );
    assert_eq!(fs::metadata(&cwd).unwrap().ino(), inode);
    let c = authored("native-c", b"next AVC edit\n".as_slice());
    assert_eq!(repo.revision(c).unwrap().parents, [b]);
    assert_eq!(success(update()), receipt);
    assert_eq!(tip(), b_git);
    success(avc(&native, "push"));
    let c_git = tip();
    assert_eq!(
        text(git(&remote, &["show", "-s", "--format=%P", &c_git], b"")),
        b_git
    );
    assert_eq!(
        git(&remote, &["show", &format!("{c_git}:a/nested")], b""),
        b"nested"
    );
    let transfer = dir.join("portable.avc");
    repo.export_history_file(&transfer).unwrap();
    if std::env::var_os("AVC_REFERENCE_CHECK").is_some() {
        success(
            Command::new("uv")
                .args(["run", "--offline", "reference/bundle.py", "--history"])
                .arg(&transfer)
                .output()
                .unwrap(),
        );
    }
    let offline = dir.join("offline.git");
    fs::rename(&remote, &offline).unwrap();
    let fresh = dir.join("fresh");
    fs::create_dir(&fresh).unwrap();
    let mut restored = Repository::init(&fresh).unwrap();
    restored
        .import_history(fs::File::open(&transfer).unwrap(), "restore")
        .unwrap();
    let target = dir.join("exit.git");
    git(&dir, &["init", "--bare", target.to_str().unwrap()], b"");
    assert_eq!(
        restored.export_git(&target, c).unwrap(),
        c_git.parse().unwrap()
    );
    for oid in [a_git, x_git, b_git.clone(), c_git.clone()] {
        assert_eq!(
            git(&target, &["cat-file", "commit", &oid], b""),
            git(&offline, &["cat-file", "commit", &oid], b"")
        );
    }
    assert_eq!(
        git(&target, &["show", &format!("{c_git}:native-c")], b""),
        b"next AVC edit\n"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn same_folder_update_keeps_more_than_a_buffer_of_peer_history() {
    use avc::repository::{MAX_CLOSURE_BYTES, MAX_OBJECT_BYTES};
    let fixture = Fixture::with_raw_name(false);
    let dir = fixture._temp.path().canonicalize().unwrap();
    let native = dir.join("editor");
    let remote = fixture.git.canonicalize().unwrap();
    let upstream = GitUpstream::new(remote.to_str().unwrap(), "refs/heads/main").unwrap();
    let options = avc::git::GitHttpsOptions::default();
    Repository::clone_git(&upstream, Some(fixture.commit), &options, &native).unwrap();
    let mut repo = Repository::open(&native).unwrap();
    let name: RefName = "origin/main".parse().unwrap();
    let departure = repo
        .commit(
            "AVC <avc@example.test>",
            "Published native change",
            repo.status().unwrap().generation,
            "author",
        )
        .unwrap()
        .after
        .revision
        .unwrap();
    assert!(matches!(
        repo.push_git(&name, 1, fixture.commit, departure, "push")
            .unwrap(),
        GitPushResult::Acknowledged(_)
    ));
    let published = text(git(&remote, &["rev-parse", "refs/heads/main"], b""));
    let subtree = text(git(&remote, &["rev-parse", &format!("{published}:a")], b""));
    let mut parent = published.clone();
    let len = if cfg!(debug_assertions) {
        1024
    } else {
        MAX_OBJECT_BYTES - 1024
    };
    let versions = MAX_CLOSURE_BYTES / MAX_OBJECT_BYTES + 1;
    let mut expected = Vec::new();
    for tag in 0..=versions {
        let bytes = if tag == versions {
            b"small observed tip\n".to_vec()
        } else {
            vec![tag as u8; len]
        };
        let blob = hash(&remote, "blob", &bytes);
        let tree = text(git(
            &remote,
            &["mktree"],
            format!("100644 blob {blob}\tREADME\n040000 tree {subtree}\ta\n").as_bytes(),
        ));
        let raw = commit_bytes(&tree, Some(&parent), format!("Snapshot {tag}\n").as_bytes());
        parent = hash(&remote, "commit", &raw);
        expected.push((
            parent.parse::<GitOid>().unwrap(),
            raw,
            Id::hash(avc::BLOB_KIND, &bytes).unwrap(),
        ));
    }
    git(
        &remote,
        &["update-ref", "refs/heads/main", &parent, &published],
        b"",
    );
    repo.refresh_git(&name, 1, parent.parse().unwrap(), "fetch")
        .unwrap();
    let branch = native.join("a");
    fs::write(branch.join("nested"), b"outside of the checked delta").unwrap();
    let args = [
        "--experimental",
        "git",
        "update",
        "--upstream",
        "origin/main",
        "--request-key",
        "local-00000000000000000000000000000009",
    ];
    let update = || {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&branch)
            .args(args)
            .output()
            .unwrap()
    };
    let receipt = success(update());
    let tip = repo_head(&native);
    repo.verify(tip).unwrap();
    let mut id = tip;
    for (oid, raw, blob) in expected.into_iter().rev() {
        let stored = repo.git_origin(id).unwrap().unwrap();
        assert_eq!((stored.commit, stored.raw_commit), (oid, raw));
        let revision = repo.revision(id).unwrap();
        let source = repo.load_root(revision.root).unwrap();
        assert_eq!(
            source.read(revision.root, &[b"README".to_vec()]).unwrap(),
            Entry::File {
                blob,
                executable: false
            }
        );
        assert_eq!(revision.parents.len(), 1);
        id = revision.parents[0];
    }
    assert_eq!(id, departure);
    assert_eq!(
        fs::read(native.join("README")).unwrap(),
        b"small observed tip\n"
    );
    assert_eq!(
        fs::read(branch.join("nested")).unwrap(),
        b"outside of the checked delta"
    );
    fs::rename(&remote, dir.join("offline.git")).unwrap();
    assert_eq!(success(update()), receipt);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn linear_git_import_window_matches_linked_receipt_verification() {
    let f = Fixture::with_raw_name(false);
    let home = f._temp.path().canonicalize().unwrap();
    let editor = home.join("editor");
    let destination = home.join("linked");
    let remote = f.git.canonicalize().unwrap();
    let upstream = GitUpstream::new(remote.to_str().unwrap(), "refs/heads/main").unwrap();
    let options = avc::git::GitHttpsOptions::default();
    Repository::clone_git(&upstream, Some(f.commit), &options, &editor).unwrap();
    let mut repo = Repository::open(&editor).unwrap();
    let name: RefName = "origin/main".parse().unwrap();
    let base = author(&mut repo, "AVC <avc@example.test>", "native-parent");
    assert!(matches!(
        repo.push_git(&name, 1, f.commit, base, "publish").unwrap(),
        GitPushResult::Acknowledged(_)
    ));
    let initial = repo.status().unwrap();
    let published = text(git(&remote, &["rev-parse", "refs/heads/main"], b""));
    let mut parent = published.clone();
    let blob = hash(&remote, "blob", b"long peer advance\n");
    let tree = text(git(
        &remote,
        &["mktree"],
        format!("100644 blob {blob}\tREADME\n").as_bytes(),
    ));
    let mut exact = Vec::new();
    for i in 0..=256 {
        let raw = commit_bytes(&tree, Some(&parent), format!("Peer {i}\n").as_bytes());
        parent = hash(&remote, "commit", &raw);
        exact.push((parent.parse::<GitOid>().unwrap(), raw));
    }
    let (overflow, _) = exact.pop().unwrap();
    git(
        &remote,
        &["update-ref", "refs/heads/main", &parent, &published],
        b"",
    );
    repo.refresh_git(&name, 1, overflow, "fetch-overflow")
        .unwrap();
    let before = fs::read(editor.join("README")).unwrap();
    fs::write(editor.join("private"), b"untracked note").unwrap();
    let update = |key| {
        cli(
            &editor,
            &[
                "--experimental",
                "git",
                "update",
                "--upstream",
                "origin/main",
                "--to",
                destination.to_str().unwrap(),
                "--request-key",
                key,
            ],
        )
    };
    let overflow_key = "local-00000000000000000000000000000a01";
    let update_key = "local-00000000000000000000000000000a02";
    let failure = update(overflow_key);
    assert!(!failure.status.success());
    let error = text(failure.stderr);
    assert!(error.contains("linear Git update commits"), "{error}");
    assert_eq!(repo.status().unwrap(), initial);
    assert_eq!(fs::read(editor.join("README")).unwrap(), before);
    assert!(repo.receipt(overflow_key).unwrap().is_none());
    assert!(!destination.exists());

    let tip = exact.last().unwrap().0;
    git(
        &remote,
        &[
            "update-ref",
            "refs/heads/main",
            &tip.to_string().replace("sha1:", ""),
            &parent,
        ],
        b"",
    );
    repo.refresh_git(&name, 2, tip, "fetch-window").unwrap();
    let output = success(update(update_key));
    let updated = repo_head(&destination);
    let mut id = updated;
    for (oid, raw) in exact.into_iter().rev() {
        let origin = repo.git_origin(id).unwrap().unwrap();
        assert_eq!((origin.commit, origin.raw_commit), (oid, raw));
        let revision = repo.revision(id).unwrap();
        assert_eq!(revision.parents.len(), 1);
        id = revision.parents[0];
    }
    assert_eq!(id, base);
    repo.verify(updated).unwrap();
    assert_eq!(
        fs::read(destination.join("README")).unwrap(),
        b"long peer advance\n"
    );
    assert_eq!(repo_head(&editor), base);
    assert_eq!(fs::read(editor.join("README")).unwrap(), before);
    assert_eq!(fs::read(editor.join("private")).unwrap(), b"untracked note");
    fs::rename(&remote, home.join("offline.git")).unwrap();
    assert_eq!(success(update(update_key)), output);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn linked_update_retains_each_successor_and_leaves_old_edits_in_place() {
    use avc::repository::GitUpdateMode;

    let fixture = Fixture::with_raw_name(false);
    let dir = fixture._temp.path().canonicalize().unwrap();
    let editor = dir.join("editor");
    let next = dir.join("next");
    let latest = dir.join("latest");
    let remote = fixture.git.canonicalize().unwrap();
    let options = avc::git::GitHttpsOptions::default();
    let upstream = GitUpstream::new(remote.to_str().unwrap(), "refs/heads/main").unwrap();
    let name: RefName = "origin/main".parse().unwrap();
    Repository::clone_git(&upstream, Some(fixture.commit), &options, &editor).unwrap();
    let mut repo = Repository::open(&editor).unwrap();
    let base = repo
        .commit(
            "AVC <avc@example.test>",
            "Published native change",
            repo.status().unwrap().generation,
            "author",
        )
        .unwrap()
        .after
        .revision
        .unwrap();
    assert!(matches!(
        repo.push_git(&name, 1, fixture.commit, base, "push")
            .unwrap(),
        GitPushResult::Acknowledged(_)
    ));
    let published = text(git(&remote, &["rev-parse", "refs/heads/main"], b""));
    let mut peer_commit = |parent: &str, message: &str| {
        let raw = commit_bytes(&fixture.tree, Some(parent), message.as_bytes());
        let oid = hash(&remote, "commit", &raw);
        git(
            &remote,
            &["update-ref", "refs/heads/main", &oid, parent],
            b"",
        );
        let generation = repo.git_upstream(&name).unwrap().unwrap().tip.generation;
        repo.refresh_git(&name, generation, oid.parse().unwrap(), message)
            .unwrap();
        (oid, raw)
    };
    let (one, raw_one) = peer_commit(&published, "peer-one");
    let (two, raw_two) = peer_commit(&one, "peer-two");

    fs::write(editor.join("README"), b"not part of either revision").unwrap();
    let old = fs::metadata(editor.join("README")).unwrap();
    let update = |from: &Path, to: &Path, key| {
        Repository::update_git_worktree(from, &name, to, key, &options, GitUpdateMode::Advance)
    };
    let before = counts(&editor);
    let db = rusqlite::Connection::open(editor.join(".avc/store.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER deny_link BEFORE INSERT ON worktrees
                      BEGIN SELECT RAISE(ABORT, 'denied linked registration'); END;",
    )
    .unwrap();
    let error = update(&editor, &next, "denied").unwrap_err();
    assert!(error.to_string().contains("denied linked registration"));
    assert_eq!(counts(&editor), before);
    assert!(!next.exists());
    db.execute_batch("DROP TRIGGER deny_link").unwrap();

    let receipt = update(&editor, &next, "first-link").unwrap();
    let Operation::GitBranchUpdate(advance) = &receipt.operation else {
        panic!("missing departure receipt");
    };
    let next_repo = Repository::open(&next).unwrap();
    let head = next_repo.status().unwrap().revision.unwrap();
    assert_eq!(
        (advance.previous, advance.revision, advance.commit),
        (base, head, two.parse().unwrap())
    );
    assert_eq!(advance.merge_parent, None);
    assert!(advance.replay.is_none());
    let [middle] = next_repo
        .revision(head)
        .unwrap()
        .parents
        .try_into()
        .unwrap();
    assert_eq!(next_repo.revision(middle).unwrap().parents, [base]);
    for (id, oid, raw) in [(head, &two, raw_two), (middle, &one, raw_one)] {
        let origin = next_repo.git_origin(id).unwrap().unwrap();
        assert_eq!(
            (origin.commit, origin.raw_commit),
            (oid.parse().unwrap(), raw)
        );
    }
    let after = fs::metadata(editor.join("README")).unwrap();
    assert_eq!(
        (old.ino(), old.modified().unwrap()),
        (after.ino(), after.modified().unwrap())
    );
    assert_eq!(
        fs::read(editor.join("README")).unwrap(),
        b"not part of either revision"
    );
    assert_eq!(
        fs::read(next.join("README")).unwrap(),
        b"line one\r\nline two\n"
    );
    assert_eq!(repo_head(&editor), base);
    assert!(
        Repository::open(&editor)
            .unwrap()
            .branch_context()
            .unwrap()
            .1
            .is_none()
    );
    assert_eq!(
        Repository::branch_path(&editor, &"main".parse().unwrap()).unwrap(),
        next
    );

    let error = update(&next, &latest, "unchanged").unwrap_err();
    assert!(error.to_string().contains("already based on"));
    assert!(!latest.exists());
    let (three, raw_three) = peer_commit(&two, "peer-three");
    let second = update(&next, &latest, "second-link").unwrap();
    let current = Repository::open(&latest).unwrap();
    let new_head = current.status().unwrap().revision.unwrap();
    assert_eq!(current.revision(new_head).unwrap().parents, [head]);
    let origin = current.git_origin(new_head).unwrap().unwrap();
    assert_eq!(
        (origin.commit, origin.raw_commit),
        (three.parse().unwrap(), raw_three)
    );
    assert_eq!(
        Repository::branch_path(&editor, &"main".parse().unwrap()).unwrap(),
        latest
    );
    fs::rename(&remote, dir.join("offline.git")).unwrap();
    assert_eq!(update(&editor, &next, "first-link").unwrap(), receipt);
    assert_eq!(update(&next, &latest, "second-link").unwrap(), second);

    // The anchor survives, but it cannot substitute for a missing retained
    // intermediate in the receipt's owning corridor.
    db.execute_batch("DROP TRIGGER git_origins_no_delete")
        .unwrap();
    db.execute(
        "DELETE FROM git_origins WHERE revision = ?1",
        [middle.to_bytes().unwrap().as_slice()],
    )
    .unwrap();
    let error = update(&editor, &next, "first-link").unwrap_err();
    assert!(error.to_string().contains("missing retained Git origin"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn repo_head(path: &Path) -> Id {
    Repository::open(path)
        .unwrap()
        .status()
        .unwrap()
        .revision
        .unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn peer_fast_forward_updates_the_editors_existing_folder_and_replays_offline() {
    use std::os::unix::fs::MetadataExt as _;
    let rejects = |out: std::process::Output, reason: &str| {
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!out.status.success() && stderr.contains(reason), "{stderr}");
    };
    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let native = root.join("native");
    let peer = root.join("peer");
    let remote = f.git.canonicalize().unwrap();
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&root)
            .args(["--experimental", "git", "clone"])
            .arg(&remote)
            .arg(&native)
            .args(["--branch", "main"])
            .output()
            .unwrap(),
    );
    git(
        &root,
        &[
            "clone",
            "--branch",
            "main",
            remote.to_str().unwrap(),
            peer.to_str().unwrap(),
        ],
        b"",
    );
    fs::write(peer.join("README"), b"peer saves a new README\n").unwrap();
    fs::create_dir(peer.join("module")).unwrap();
    fs::write(peer.join("module/code"), b"peer adds a module\n").unwrap();
    git(&peer, &["add", "README", "module"], b"");
    git(
        &peer,
        &[
            "-c",
            "user.name=Peer",
            "-c",
            "user.email=peer@example.test",
            "commit",
            "-m",
            "Edit README and add module",
        ],
        b"",
    );
    git(&peer, &["push", "origin", "main"], b"");
    let fetch = || {
        success(cli(
            &native,
            &[
                "--experimental",
                "git",
                "fetch",
                "--upstream",
                "origin/main",
            ],
        ))
    };
    fetch();
    let repo = Repository::open(&native).unwrap();
    let upstream: RefName = "origin/main".parse().unwrap();
    let before = repo.branch_context().unwrap();
    let cwd = native.join("a");
    let dir_id = fs::metadata(&cwd).unwrap().ino();
    fs::write(cwd.join("nested"), b"unrelated unsaved-to-AVC edits").unwrap();
    let key = "local-00000000000000000000000000000003";
    let update = || {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&cwd)
            .args([
                "--experimental",
                "git",
                "update",
                "--upstream",
                "origin/main",
                "--request-key",
                key,
            ])
            .output()
            .unwrap()
    };
    git(
        &peer,
        &[
            "-c",
            "user.name=Peer",
            "-c",
            "user.email=peer@example.test",
            "commit",
            "--allow-empty",
            "-m",
            "Advance again",
        ],
        b"",
    );
    git(&peer, &["push", "origin", "main"], b"");
    let head = text(git(&peer, &["rev-parse", "HEAD"], b""));
    rejects(update(), "stale Git branch tip");
    assert_eq!(repo.branch_context().unwrap(), before);
    assert_eq!(Repository::pending_switch(&native).unwrap(), None);
    assert!(!native.join("module").exists());
    fetch();
    let pin = repo.git_upstream(&upstream).unwrap().unwrap();
    rejects(
        cli(
            &native,
            &[
                "--experimental",
                "git",
                "update",
                "--upstream",
                "origin/main",
                "--merge",
                "--rebase",
                "--author",
                "Ada <ada@example.test>",
            ],
        ),
        "no shared native prefix",
    );
    fs::write(native.join("README"), b"overlapping edit").unwrap();
    rejects(update(), "local edits");
    assert_eq!(repo.branch_context().unwrap(), before);
    assert_eq!(Repository::pending_switch(&native).unwrap(), None);
    assert!(!native.join("module").exists());
    assert_eq!(
        fs::read(native.join("README")).unwrap(),
        b"overlapping edit"
    );
    let base = &f
        .entries
        .iter()
        .find(|(name, ..)| name == b"README")
        .unwrap()
        .3;
    fs::write(native.join("README"), base).unwrap();
    let output = success(update());
    assert!(output.contains("operation=git-advance-here branch=main upstream=origin/main"));
    assert!(output.contains("Updated main from origin/main in this directory."));
    assert_eq!(fs::metadata(&cwd).unwrap().ino(), dir_id);
    assert_eq!(
        fs::read(cwd.join("nested")).unwrap(),
        b"unrelated unsaved-to-AVC edits"
    );
    assert_eq!(
        fs::read(native.join("README")).unwrap(),
        b"peer saves a new README\n"
    );
    assert_eq!(
        fs::read(native.join("module/code")).unwrap(),
        b"peer adds a module\n"
    );
    assert_eq!(
        fs::read(native.join(".avc").join(format!("switch-{key}/0"))).unwrap(),
        *base
    );
    let (after, branch) = repo.branch_context().unwrap();
    assert_eq!(branch, before.1);
    assert_eq!(after.revision, Some(pin.tip.revision));
    assert_eq!(after.generation, before.0.generation + 1);
    assert_eq!(
        text(git(&remote, &["rev-parse", "refs/heads/main"], b"")),
        head
    );
    rejects(
        cli(&native, &["--experimental", "history", "undo"]),
        "undo does not change branch attachment",
    );

    let offline = root.join("offline.git");
    fs::rename(&remote, &offline).unwrap();
    fs::write(native.join("README"), b"later editor save").unwrap();
    assert_eq!(success(update()), output);
    assert_eq!(repo.status().unwrap(), after);
    assert_eq!(
        fs::read(native.join("README")).unwrap(),
        b"later editor save"
    );
    success(cli(
        &native,
        &[
            "--experimental",
            "commit",
            "-m",
            "My edit",
            "--author",
            "Ada <ada@example.test>",
            "README",
        ],
    ));
    let child = repo.status().unwrap().revision.unwrap();
    assert_eq!(
        repo.revision(child).unwrap().parents,
        vec![pin.tip.revision]
    );
    fs::rename(offline, &remote).unwrap();
    rejects(
        cli(
            &native,
            &[
                "--experimental",
                "git",
                "update",
                "--upstream",
                "origin/main",
            ],
        ),
        "exact linear advance",
    );
    assert_eq!(repo.status().unwrap().revision, Some(child));
    assert_eq!(
        fs::read(native.join("README")).unwrap(),
        b"later editor save"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_update_replays_local_commits_without_overwriting_work_or_duplicating_upstream_commits() {
    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let native = root.join("native");
    let next = root.join("next");
    let git_path = f.git.canonicalize().unwrap();
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&root)
            .args(["--experimental", "git", "clone"])
            .arg(&git_path)
            .arg(&native)
            .args(["--branch", "main"])
            .output()
            .unwrap(),
    );
    let repo = Repository::open(&native).unwrap();
    let base = repo.status().unwrap().revision.unwrap();
    let commit = |project: &Path, file: &str, bytes: &[u8], message: &str| {
        fs::write(project.join(file), bytes).unwrap();
        success(cli(
            project,
            &[
                "--experimental",
                "commit",
                "--author",
                "Ada <ada@example.test>",
                "-m",
                message,
                file,
            ],
        ));
        Repository::open(project)
            .unwrap()
            .status()
            .unwrap()
            .revision
            .unwrap()
    };
    let first = commit(&native, "README", b"local README\n", "Edit README");
    let second = commit(&native, "guide", b"new guide\n", "Add guide");
    let original = repo.status().unwrap();
    fs::write(native.join("README"), b"not committed").unwrap();
    let conflicted = root.join("conflicted");
    Repository::add_worktree(&native, Some(base), &conflicted).unwrap();
    success(cli(
        &conflicted,
        &["--experimental", "branch", "new", "conflict"],
    ));
    commit(
        &conflicted,
        "upstream",
        b"different local addition",
        "Competing addition",
    );
    let conflict_repo = Repository::open(&conflicted).unwrap();
    let conflict_before = conflict_repo.branch_context().unwrap();
    let advance = f.advance();
    let fetch = |project: &Path| {
        success(cli(
            project,
            &[
                "--experimental",
                "git",
                "fetch",
                "--upstream",
                "origin/main",
            ],
        ))
    };
    fetch(&native);
    let name = "origin/main".parse().unwrap();
    let onto = repo.git_upstream(&name).unwrap().unwrap().tip.revision;
    let update = |project: &Path, to: &Path, key, replay| {
        let mut args = vec![
            "--experimental",
            "git",
            "update",
            "--upstream",
            "origin/main",
            "--to",
            to.to_str().unwrap(),
            "--request-key",
            key,
        ];
        if replay {
            args.push("--rebase");
        }
        cli(project, &args)
    };
    let refuses = |out: std::process::Output, why: &str| {
        assert!(!out.status.success(), "{out:?}");
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains(why), "{err}");
    };
    let rejected = root.join("rejected");
    let before = counts(&native);
    let here_key = "local-00000000000000000000000000000018";
    refuses(
        cli(
            &conflicted,
            &[
                "--experimental",
                "git",
                "update",
                "--upstream",
                "origin/main",
                "--rebase",
                "--request-key",
                here_key,
            ],
        ),
        "would conflict",
    );
    assert_eq!(
        fs::read(conflicted.join("upstream")).unwrap(),
        b"different local addition"
    );
    assert!(Repository::pending_switch(&conflicted).unwrap().is_none());
    assert!(
        !conflicted
            .join(".avc")
            .join(format!("switch-{here_key}"))
            .exists()
    );
    refuses(
        update(&conflicted, &rejected, "conflict", true),
        "would conflict",
    );
    assert!(!rejected.exists());
    assert_eq!(counts(&native), before);
    assert_eq!(conflict_repo.branch_context().unwrap(), conflict_before);
    assert_eq!(repo.status().unwrap(), original);

    // A failed registration must not commit any of the proposed revisions.
    let db = rusqlite::Connection::open(native.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER test_deny_registration BEFORE INSERT ON worktrees BEGIN SELECT RAISE(ABORT, 'deny registration'); END").unwrap();
    refuses(
        update(&native, &rejected, "rollback", true),
        "deny registration",
    );
    assert!(!rejected.exists());
    assert_eq!(counts(&native), before);
    assert_eq!(repo.status().unwrap(), original);
    db.execute_batch("DROP TRIGGER test_deny_registration")
        .unwrap();

    let remote_objects = objects(&f.git);
    let output = success(update(&native, &next, "replay", true));
    let next_repo = Repository::open(&next).unwrap();
    let (selection, branch) = next_repo.branch_context().unwrap();
    assert_eq!(branch.unwrap().as_str(), "main");
    let Some(Receipt::Selection(receipt)) = repo.receipt("replay").unwrap() else {
        panic!("missing update receipt");
    };
    let Operation::GitBranchUpdate(update_receipt) = receipt.operation else {
        panic!("wrong update receipt");
    };
    let replay = update_receipt.replay.unwrap();
    assert_eq!((replay.base, replay.onto), (base, onto));
    assert_eq!(replay.rewrites.len(), 2);
    assert_eq!(replay.rewrites[0].before, first);
    assert_eq!(replay.rewrites[1].before, second);
    let mut parent = onto;
    for pair in &replay.rewrites {
        let old = repo.revision(pair.before).unwrap();
        let new = repo.revision(pair.after).unwrap();
        assert_eq!(new.parents, [parent]);
        assert_eq!(
            (
                new.change,
                new.author,
                new.message,
                new.time_ns,
                new.timezone_minutes
            ),
            (
                old.change,
                old.author,
                old.message,
                old.time_ns,
                old.timezone_minutes
            )
        );
        parent = pair.after;
        assert!(output.contains(&format!("Rewrite: {} -> {}", pair.before, pair.after)));
    }
    assert_eq!(selection.revision, Some(parent));
    assert_eq!(fs::read(next.join("README")).unwrap(), b"local README\n");
    assert_eq!(fs::read(next.join("guide")).unwrap(), b"new guide\n");
    assert_eq!(fs::read(next.join("upstream")).unwrap(), b"upstream only\n");
    assert_eq!(fs::read(native.join("README")).unwrap(), b"not committed");
    assert!(repo.branch_context().unwrap().1.is_none());
    assert_eq!(repo.status().unwrap().revision, original.revision);
    assert_eq!(objects(&f.git), remote_objects);
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b"")),
        advance.to_string().strip_prefix("sha1:").unwrap()
    );
    let parked = root.join("parked.git");
    fs::rename(&f.git, &parked).unwrap();
    assert_eq!(success(update(&native, &next, "replay", true)), output);
    refuses(
        update(&native, &next, "replay", false),
        "request key reused",
    );
    fs::rename(&parked, &f.git).unwrap();

    // Publish only the first rewritten commit, then advance Git once more.
    // Checking only the full local tip would replay that already-shared prefix.
    let prefix = root.join("prefix");
    Repository::add_worktree(&next, Some(replay.rewrites[0].after), &prefix).unwrap();
    success(cli(
        &prefix,
        &["--experimental", "git", "push", "--upstream", "origin/main"],
    ));
    let shared = replay.rewrites[0].after;
    let unpublished = replay.rewrites[1].after;
    let published = text(git(&f.git, &["rev-parse", "refs/heads/main"], b""));
    assert_eq!(
        git(&f.git, &["show", "refs/heads/main:README"], b""),
        b"local README\n"
    );
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main^"], b"")),
        advance.to_string().strip_prefix("sha1:").unwrap()
    );
    let tree = text(git(&f.git, &["rev-parse", "refs/heads/main^{tree}"], b""));
    let advanced = hash(
        &f.git,
        "commit",
        &commit_bytes(&tree, Some(&published), b"Peer follow-up\n"),
    );
    git(
        &f.git,
        &["update-ref", "refs/heads/main", &advanced, &published],
        b"",
    );
    fetch(&next);
    let before = counts(&native);
    fs::write(
        next.join("guide"),
        b"later edit stays in the detached folder",
    )
    .unwrap();
    db.execute_batch("CREATE TRIGGER test_deny_registration BEFORE INSERT ON worktrees BEGIN SELECT RAISE(ABORT, 'deny registration'); END").unwrap();
    refuses(
        update(&next, &rejected, "rollback-prefix", true),
        "deny registration",
    );
    assert_eq!(next_repo.status().unwrap(), selection);
    assert_eq!(counts(&native), before);
    assert!(!rejected.exists());
    db.execute_batch("DROP TRIGGER test_deny_registration")
        .unwrap();

    let output = success(update(&next, &rejected, "shared-prefix", true));
    let Some(Receipt::Selection(receipt)) = next_repo.receipt("shared-prefix").unwrap() else {
        panic!("missing shared-prefix update receipt");
    };
    let Operation::GitBranchUpdate(update_receipt) = receipt.operation else {
        panic!("wrong update receipt");
    };
    let replay = update_receipt.replay.unwrap();
    assert_eq!(replay.base, shared);
    assert_eq!(next_repo.revision(replay.onto).unwrap().parents, [shared]);
    let origin = next_repo.git_origin(replay.onto).unwrap().unwrap();
    assert_eq!(origin.commit, advanced.parse().unwrap());
    assert_eq!(origin.parents, [published.parse().unwrap()]);
    assert_eq!(replay.rewrites.len(), 1);
    assert_eq!(replay.rewrites[0].before, unpublished);
    let rewritten = replay.rewrites[0].after;
    assert_eq!(
        next_repo.revision(rewritten).unwrap().parents,
        [replay.onto]
    );
    assert_eq!(repo_head(&rejected), rewritten);
    assert_eq!(repo_head(&next), unpublished);
    assert!(next_repo.branch_context().unwrap().1.is_none());
    assert_eq!(fs::read(rejected.join("guide")).unwrap(), b"new guide\n");
    assert_eq!(
        fs::read(next.join("guide")).unwrap(),
        b"later edit stays in the detached folder"
    );
    fs::rename(&f.git, &parked).unwrap();
    assert_eq!(
        success(update(&next, &rejected, "shared-prefix", true)),
        output
    );
    db.execute_batch("DROP TRIGGER git_origins_no_delete")
        .unwrap();
    db.execute(
        "DELETE FROM git_origins WHERE revision = ?1",
        [replay.onto.to_bytes().unwrap().as_slice()],
    )
    .unwrap();
    refuses(
        update(&next, &rejected, "shared-prefix", true),
        "missing retained Git origin",
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_rebase_here_retains_the_editor_and_qualifies_exact_rewrites() {
    use std::os::unix::fs::MetadataExt;

    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let project = root.join("editor");
    let remote = f.git.canonicalize().unwrap();
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&root)
            .args(["--experimental", "git", "clone"])
            .arg(&remote)
            .arg(&project)
            .args(["--branch", "main"])
            .output()
            .unwrap(),
    );
    let repo = Repository::open(&project).unwrap();
    let base = repo.status().unwrap().revision.unwrap();
    let mut original = Vec::new();
    for (file, bytes) in [("README", "native README\n"), ("guide", "native guide\n")] {
        fs::write(project.join(file), bytes).unwrap();
        success(cli(
            &project,
            &[
                "--experimental",
                "commit",
                "--author",
                "Ada <ada@example.test>",
                "-m",
                file,
                file,
            ],
        ));
        original.push(repo.status().unwrap().revision.unwrap());
    }
    let editor = project.join("a");
    let inode = fs::metadata(&editor).unwrap().ino();
    fs::write(editor.join("nested"), b"uncommitted tracked editor note").unwrap();
    let observed_git = f.advance();
    let editor_cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&editor)
            .args(args)
            .output()
            .unwrap()
    };
    success(editor_cli(&[
        "--experimental",
        "git",
        "fetch",
        "--upstream",
        "origin/main",
    ]));
    let name = "origin/main".parse().unwrap();
    let pin = repo.git_upstream(&name).unwrap().unwrap();
    let before = repo.branch_context().unwrap();
    let before_counts = counts(&project);
    let update = |key: &str, replay| {
        let mut args = vec![
            "--experimental",
            "git",
            "update",
            "--upstream",
            "origin/main",
            "--request-key",
            key,
        ];
        if replay {
            args.push("--rebase");
        }
        editor_cli(&args)
    };
    let rejects = |out: std::process::Output, reason: &str| {
        assert!(!out.status.success(), "{out:?}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains(reason), "{stderr}");
    };
    let key = "local-00000000000000000000000000000016";
    fs::write(project.join("upstream"), b"blocking editor file").unwrap();
    rejects(update(key, true), "occupied path upstream");
    assert_eq!(
        fs::read(project.join("upstream")).unwrap(),
        b"blocking editor file"
    );
    assert_eq!(repo.branch_context().unwrap(), before);
    assert_eq!(counts(&project), before_counts);
    assert!(Repository::pending_switch(&project).unwrap().is_none());
    assert!(!project.join(".avc").join(format!("switch-{key}")).exists());
    fs::remove_file(project.join("upstream")).unwrap();

    let db = rusqlite::Connection::open(project.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER test_deny_move BEFORE INSERT ON branch_switches BEGIN SELECT RAISE(ABORT, 'deny move'); END").unwrap();
    rejects(
        update("local-00000000000000000000000000000017", true),
        "deny move",
    );
    assert_eq!(repo.branch_context().unwrap(), before);
    assert_eq!(counts(&project), before_counts);
    assert!(!project.join("upstream").exists());
    assert!(Repository::pending_switch(&project).unwrap().is_none());
    db.execute_batch("DROP TRIGGER test_deny_move").unwrap();

    let remote_objects = objects(&remote);
    let output = success(update(key, true));
    assert!(output.contains(
        "operation=git-rebase-here branch=main upstream=origin/main upstream-generation=2"
    ));
    let Some(Receipt::Selection(receipt)) = repo.receipt(key).unwrap() else {
        panic!("missing in-place replay receipt");
    };
    let Operation::GitRebaseHere {
        replay,
        generation: 2,
        ..
    } = &receipt.operation
    else {
        panic!("wrong in-place replay receipt: {:?}", receipt.operation);
    };
    assert_eq!((replay.base, replay.onto), (base, pin.tip.revision));
    assert_eq!(
        replay.rewrites.iter().map(|p| p.before).collect::<Vec<_>>(),
        original
    );
    let mut previous = replay.onto;
    for pair in &replay.rewrites {
        let old = repo.revision(pair.before).unwrap();
        let new = repo.revision(pair.after).unwrap();
        assert_eq!(new.parents, [previous]);
        assert_eq!(
            (
                new.change,
                new.author,
                new.message,
                new.time_ns,
                new.timezone_minutes
            ),
            (
                old.change,
                old.author,
                old.message,
                old.time_ns,
                old.timezone_minutes
            )
        );
        previous = pair.after;
    }
    let (after, attached) = repo.branch_context().unwrap();
    assert_eq!(attached, before.1);
    assert_eq!(after.revision, Some(previous));
    assert_eq!(after.generation, before.0.generation + 1);
    assert_eq!(fs::metadata(&editor).unwrap().ino(), inode);
    assert_eq!(
        fs::read(editor.join("nested")).unwrap(),
        b"uncommitted tracked editor note"
    );
    assert_eq!(
        fs::read(project.join("README")).unwrap(),
        b"native README\n"
    );
    assert_eq!(fs::read(project.join("guide")).unwrap(), b"native guide\n");
    assert_eq!(
        fs::read(project.join("upstream")).unwrap(),
        b"upstream only\n"
    );
    assert_eq!(objects(&remote), remote_objects);

    let offline = root.join("offline.git");
    fs::rename(&remote, &offline).unwrap();
    fs::write(project.join("upstream"), b"later editor write").unwrap();
    assert_eq!(success(update(key, true)), output);
    rejects(update(key, false), "request key reused");
    assert_eq!(repo.status().unwrap(), after);
    assert_eq!(
        fs::read(project.join("upstream")).unwrap(),
        b"later editor write"
    );
    fs::rename(&offline, &remote).unwrap();
    success(editor_cli(&[
        "--experimental",
        "git",
        "push",
        "--upstream",
        "origin/main",
    ]));
    let ancestry = text(git(
        &remote,
        &["rev-list", "--parents", "--max-count=2", "refs/heads/main"],
        b"",
    ));
    let parent_pairs: Vec<Vec<_>> = ancestry
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(parent_pairs.len(), 2);
    assert_eq!((parent_pairs[0].len(), parent_pairs[1].len()), (2, 2));
    assert_eq!(parent_pairs[0][1], parent_pairs[1][0]);
    assert_eq!(
        parent_pairs[1][1],
        observed_git.to_string().strip_prefix("sha1:").unwrap()
    );
    assert_eq!(
        git(&remote, &["show", "refs/heads/main:upstream"], b""),
        b"upstream only\n"
    );
    git(&remote, &["fsck", "--strict"], b"");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_replay_resolves_two_commits_before_moving_the_editor() {
    resolve_replay_in_editor(false);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_merge_replay_resolves_two_commits_before_moving_the_editor() {
    resolve_replay_in_editor(true);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn resolve_replay_in_editor(integrated: bool) {
    use std::os::unix::fs::MetadataExt;
    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let project = root.join("editor");
    let remote = f.git.canonicalize().unwrap();
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&root)
            .args(["--experimental", "git", "clone"])
            .arg(&remote)
            .arg(&project)
            .args(["--branch", "main"])
            .output()
            .unwrap(),
    );
    let repo = Repository::open(&project).unwrap();
    let commit = |file: &str, bytes: &[u8]| {
        fs::write(project.join(file), bytes).unwrap();
        success(cli(
            &project,
            &[
                "--experimental",
                "commit",
                "--author",
                "Ada <ada@example.test>",
                "-m",
                file,
                file,
            ],
        ));
        repo.status().unwrap().revision.unwrap()
    };
    let shared = commit("shared", b"shared native prefix\n");
    let push = ["--experimental", "git", "push", "--upstream", "origin/main"];
    success(cli(&project, &push));
    let published = text(git(&remote, &["rev-parse", "refs/heads/main"], b""));
    let original = [
        commit("extra", b"non-conflicting step\n"),
        commit("README", b"local readme\n"),
        commit("guide", b"local guide\n"),
    ];
    let (before, branch) = repo.branch_context().unwrap();
    let inode = fs::metadata(&project).unwrap().ino();
    let mut listing = git(&remote, &["ls-tree", "-z", &published], b"")
        .split_inclusive(|&b| b == 0)
        .filter(|entry| !entry.ends_with(b"\tREADME\0"))
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    for (name, bytes) in [
        ("README", &b"peer readme\n"[..]),
        ("guide", &b"peer guide\n"[..]),
        ("upstream", &b"upstream only\n"[..]),
    ] {
        let oid = hash(&remote, "blob", bytes);
        listing.extend_from_slice(format!("100644 blob {oid}\t{name}\0").as_bytes());
    }
    let tree = text(git(&remote, &["mktree", "-z"], &listing));
    let upstream = hash(
        &remote,
        "commit",
        &commit_bytes(&tree, Some(&published), b"peer edit\n"),
    );
    git(
        &remote,
        &["update-ref", "refs/heads/main", &upstream, &published],
        b"",
    );
    let blocked = cli(
        &project,
        &[
            "--experimental",
            "git",
            "pull",
            "--upstream",
            "origin/main",
            "--rebase",
        ],
    );
    assert!(!blocked.status.success());
    let detail = text(blocked.stderr);
    assert!(
        detail.contains(&format!("would conflict when replaying {}", original[1])),
        "{detail}"
    );
    assert!(detail.contains("Fetch is recorded"), "{detail}");
    assert_eq!(repo.branch_context().unwrap(), (before, branch.clone()));
    assert!(Repository::pending_switch(&project).unwrap().is_none());
    assert!(!project.join("upstream").exists());
    assert_eq!(fs::read(project.join("README")).unwrap(), b"local readme\n");
    let pin = repo
        .git_upstream(&"origin/main".parse().unwrap())
        .unwrap()
        .unwrap()
        .tip;
    let second = "local-00000000000000000000000000000082";
    let final_key = "local-00000000000000000000000000000083";
    let prep = |key, merge_message: Option<&str>| {
        let mut args = vec![
            "--experimental",
            "git",
            "update",
            "--upstream",
            "origin/main",
            "--rebase",
            "--prepare",
            "--request-key",
            key,
        ];
        if let Some(message) = merge_message {
            args.extend([
                "--merge",
                "--author",
                "Ada <ada@example.test>",
                "-m",
                message,
            ]);
        }
        cli(&project, &args)
    };
    let message = integrated.then_some("Integrate teammate's Git history");
    let advance = |preparation, key| {
        cli(
            &project,
            &[
                "--experimental",
                "git",
                "update",
                "--continue",
                preparation,
                "--request-key",
                key,
            ],
        )
    };
    let cancelled = "local-00000000000000000000000000000084";
    let cancel = |preparation| {
        cli(
            &project,
            &["--experimental", "git", "update", "--cancel", preparation],
        )
    };
    let old_checkpoint = success(prep(cancelled, message));
    success(cli(
        &project,
        &[
            "--experimental",
            "git",
            "fetch",
            "--upstream",
            "origin/main",
        ],
    ));
    let fresh = repo
        .git_upstream(&"origin/main".parse().unwrap())
        .unwrap()
        .unwrap()
        .tip;
    assert_eq!(fresh.revision, pin.revision);
    assert_eq!(fresh.generation, pin.generation + 1);
    let stale = advance(cancelled, second);
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("upstream observation changed"));
    assert_eq!(success(prep(cancelled, message)), old_checkpoint);
    success(cancel(cancelled));
    assert_eq!(repo.status().unwrap().root, before.root);
    assert_eq!(repo.status().unwrap().revision, before.revision);
    let wrong = cli(&project, &["--experimental", "git", "pull", "--prepare"]);
    assert!(!wrong.status.success());
    assert!(text(wrong.stderr).contains("--rebase"));
    let upstream_name = "origin/main".parse().unwrap();
    assert_eq!(
        repo.git_upstream(&upstream_name).unwrap().unwrap().tip,
        fresh
    );
    let mut args = vec!["--experimental", "git", "pull", "--rebase", "--prepare"];
    if let Some(message) = message {
        args.extend([
            "--merge",
            "--author",
            "Ada <ada@example.test>",
            "-m",
            message,
        ]);
    }
    let initial = success(cli(&project, &args));
    let first = initial
        .split_once("git update --continue ")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap()
        .trim_end_matches("`.");
    let Some(Receipt::Selection(saved)) = repo.receipt(first).unwrap() else {
        panic!("missing replay checkpoint receipt: {initial}");
    };
    let Operation::ReplayPrepare { draft, .. } = saved.operation else {
        panic!("expected a typed replay draft");
    };
    let fetched = repo.git_upstream(&upstream_name).unwrap().unwrap();
    assert_eq!(fetched.tip.revision, fresh.revision);
    assert_eq!(fetched.tip.generation, fresh.generation + 1);
    let git_pin = draft.git.unwrap();
    assert_eq!(git_pin.upstream, upstream_name);
    assert_eq!(git_pin.observed, fetched.tip);
    assert_eq!(draft.checkpoint.base, shared);
    assert_eq!(draft.checkpoint.blocked, original[1]);
    assert_eq!(draft.checkpoint.prefix[0].before, original[0]);
    assert_eq!(draft.checkpoint.prefix.len(), 1);
    assert!(Repository::pending_switch(&project).unwrap().is_none());
    assert!(initial.contains("rewritten=1"));
    assert!(success(cli(&project, &["status"])).contains(&format!("--continue {first}")));
    assert!(success(cli(&project, &["diff", "--saved"])).contains("README"));
    assert_eq!(
        success(cli(&project, &["diff"])),
        "Pre-operation source -> disk (tracked paths only)\nNo differences in the comparison.\n",
    );
    assert_eq!(repo.status().unwrap().revision, before.revision);
    assert_eq!(fs::read(project.join("README")).unwrap(), b"local readme\n");
    assert!(!project.join("upstream").exists());
    assert!(!advance(first, second).status.success());
    let resolve = |path: &str, bytes| {
        let shown = success(cli(&project, &["show", path]));
        let token = shown
            .lines()
            .next()
            .unwrap()
            .strip_prefix("Conflict ")
            .unwrap();
        let supplier = root.join("resolution");
        fs::write(&supplier, bytes).unwrap();
        success(cli(
            &project,
            &[
                "--experimental",
                "source",
                "resolve",
                path,
                "--expect",
                token,
                "--file",
                supplier.to_str().unwrap(),
            ],
        ));
    };
    resolve("README", &b"resolved README\n"[..]);
    let offline = root.join("offline.git");
    fs::rename(&remote, &offline).unwrap();
    let retry = success(prep(first, message));
    assert!(initial.ends_with(&retry), "{initial:?} vs. {retry:?}");
    if integrated {
        for wrong in [None, Some("Different merge message")] {
            let refused = prep(first, wrong);
            assert!(!refused.status.success());
            assert!(text(refused.stderr).contains("request key reused"));
        }
    }
    let selection = repo.status().unwrap();
    let records = counts(&project);
    let db = rusqlite::Connection::open(project.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER test_deny_replay_checkpoint BEFORE INSERT ON replay_drafts BEGIN SELECT RAISE(ABORT, 'deny checkpoint'); END").unwrap();
    let denied = advance(first, second);
    assert!(
        !denied.status.success()
            && String::from_utf8_lossy(&denied.stderr).contains("deny checkpoint")
    );
    assert_eq!(repo.status().unwrap(), selection);
    assert_eq!(counts(&project), records);
    assert!(repo.receipt(second).unwrap().is_none());
    db.execute_batch("DROP TRIGGER test_deny_replay_checkpoint")
        .unwrap();
    let paused = success(advance(first, second));
    assert!(paused.contains("rewritten=2"));
    assert!(paused.contains(&original[2].to_string()));
    assert_eq!(success(advance(first, second)), paused);
    assert!(!advance(first, final_key).status.success());
    assert_eq!(repo.status().unwrap().revision, before.revision);
    assert_eq!(fs::read(project.join("README")).unwrap(), b"local readme\n");
    assert_eq!(
        success(cli(&project, &["diff"])),
        "Pre-operation source -> disk (tracked paths only)\nNo differences in the comparison.\n",
    );
    resolve("guide", &b"resolved guide\n"[..]);
    fs::write(project.join("guide"), b"overlapping live edit\n").unwrap();
    let resolved = repo.status().unwrap();
    let obstructed = advance(second, final_key);
    assert!(
        !obstructed.status.success()
            && String::from_utf8_lossy(&obstructed.stderr).contains("guide"),
        "{obstructed:?}"
    );
    assert_eq!(repo.status().unwrap(), resolved);
    assert!(!project.join("upstream").exists());
    fs::write(project.join("guide"), b"local guide\n").unwrap();
    fs::write(project.join("a/nested"), b"unrelated editor bytes").unwrap();
    let finished = success(advance(second, final_key));
    assert_eq!(success(advance(second, final_key)), finished);
    assert!(!advance(first, final_key).status.success());
    assert_eq!(fs::metadata(&project).unwrap().ino(), inode);
    assert_eq!(
        fs::read(project.join("README")).unwrap(),
        b"resolved README\n"
    );
    assert_eq!(
        fs::read(project.join("guide")).unwrap(),
        b"resolved guide\n"
    );
    assert_eq!(
        fs::read(project.join("a/nested")).unwrap(),
        b"unrelated editor bytes"
    );
    assert_eq!(
        fs::read(project.join("upstream")).unwrap(),
        b"upstream only\n"
    );
    assert_eq!(repo.branch_context().unwrap().1, branch);
    let Some(Receipt::Selection(receipt)) = repo.receipt(final_key).unwrap() else {
        panic!("missing replay receipt")
    };
    let Operation::GitRebaseHere {
        replay,
        preparation,
        merge_parent,
        ..
    } = receipt.operation
    else {
        panic!("wrong replay receipt")
    };
    assert_eq!(preparation.as_deref(), Some(second));
    assert_eq!(replay.base, shared);
    assert_ne!(replay.onto, pin.revision);
    let continued = repo.revision(replay.onto).unwrap();
    assert_eq!(merge_parent, integrated.then_some(pin.revision));
    if integrated {
        assert_eq!(continued.parents, [shared, pin.revision]);
        assert_eq!(continued.root, repo.revision(pin.revision).unwrap().root);
        assert_eq!(continued.message, message.unwrap());
        assert!(repo.git_origin(replay.onto).unwrap().is_none());
    } else {
        assert_eq!(continued.parents, [shared]);
        assert_eq!(
            repo.git_origin(replay.onto).unwrap().unwrap().commit,
            format!("sha1:{upstream}").parse().unwrap()
        );
    }
    let mut parent = replay.onto;
    assert_eq!(replay.rewrites.len(), 3);
    for (pair, original) in replay.rewrites.iter().zip(original) {
        assert_eq!(pair.before, original);
        let old = repo.revision(original).unwrap();
        let new = repo.revision(pair.after).unwrap();
        assert_eq!(new.parents, [parent]);
        assert_eq!(
            (
                new.change,
                new.author,
                new.message,
                new.time_ns,
                new.timezone_minutes
            ),
            (
                old.change,
                old.author,
                old.message,
                old.time_ns,
                old.timezone_minutes
            )
        );
        parent = pair.after;
    }
    assert_eq!(repo.status().unwrap().revision, Some(parent));
    fs::rename(offline, &remote).unwrap();
    success(cli(&project, &push));
    let git_merge = "refs/heads/main~3";
    let observed = text(git(
        &remote,
        &[
            "rev-parse",
            if integrated {
                "refs/heads/main~3^2"
            } else {
                git_merge
            },
        ],
        b"",
    ));
    assert_eq!(observed, upstream);
    if integrated {
        assert_eq!(
            text(git(&remote, &["rev-parse", "refs/heads/main~3^1"], b"")),
            published
        );
    }
    assert_eq!(
        git(&remote, &["show", "refs/heads/main:guide"], b""),
        b"resolved guide\n"
    );
    git(&remote, &["fsck", "--strict"], b"");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_update_merges_a_peers_advance_without_rewriting_native_history() {
    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let native = root.join("native");
    let next = root.join("next");
    let peer = root.join("peer");
    let remote = f.git.canonicalize().unwrap();
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&root)
            .args(["--experimental", "git", "clone"])
            .arg(&remote)
            .arg(&native)
            .args(["--branch", "main"])
            .output()
            .unwrap(),
    );
    let who = "Ada <ada@example.test>";
    fs::write(native.join("README"), b"shared native edit\n").unwrap();
    success(cli(
        &native,
        &[
            "--experimental",
            "commit",
            "--author",
            who,
            "-m",
            "Native edit",
        ],
    ));
    let repo = Repository::open(&native).unwrap();
    let original = repo.status().unwrap();
    let head = original.revision.unwrap();
    let publish = |project: &Path| {
        success(cli(
            project,
            &["--experimental", "git", "push", "--upstream", "origin/main"],
        ))
    };
    publish(&native);
    let tip = || text(git(&f.git, &["rev-parse", "refs/heads/main"], b""));
    let published = tip();
    git(
        &root,
        &[
            "clone",
            "--branch",
            "main",
            remote.to_str().unwrap(),
            peer.to_str().unwrap(),
        ],
        b"",
    );
    let peer_advance = |name: &str, bytes: &[u8]| {
        fs::write(peer.join(name), bytes).unwrap();
        git(&peer, &["add", "--", name], b"");
        git(
            &peer,
            &[
                "-c",
                "user.name=Peer",
                "-c",
                "user.email=peer@example.test",
                "commit",
                "-m",
                name,
            ],
            b"",
        );
        git(&peer, &["push", "origin", "main"], b"");
        tip()
    };
    let branch: RefName = "origin/main".parse().unwrap();
    let fetch = |project: &Path| {
        success(cli(
            project,
            &[
                "--experimental",
                "git",
                "fetch",
                "--upstream",
                "origin/main",
            ],
        ));
        repo.git_upstream(&branch).unwrap().unwrap().tip.revision
    };
    let update = |project: &Path, to: &Path, key: &str, extras: &[&str]| {
        let mut command = cli_command(
            project,
            &[
                "--experimental",
                "git",
                "update",
                "--upstream",
                "origin/main",
                "--to",
                to.to_str().unwrap(),
                "--request-key",
                key,
            ],
        );
        command
            .env("AVC_AUTHOR", who)
            .args(extras)
            .output()
            .unwrap()
    };
    let refuses = |output: std::process::Output, reason: &str| {
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(reason), "{stderr}");
    };
    fetch(&native);
    let before = counts(&native);
    refuses(
        update(&native, &next, "equal-tip", &["--merge"]),
        "upstream already matches the branch head",
    );
    assert_eq!(counts(&native), before);
    assert!(!next.exists());
    let advanced = peer_advance("peer-file", b"peer edit\n");
    let anchor = fetch(&native);
    let local = root.join("local");
    Repository::add_worktree(&native, Some(head), &local).unwrap();
    success(cli(&local, &["--experimental", "branch", "new", "local"]));
    fs::write(local.join("README"), b"not shared\n").unwrap();
    success(cli(
        &local,
        &[
            "--experimental",
            "commit",
            "--author",
            who,
            "-m",
            "Not shared",
        ],
    ));
    let unpublished = Repository::open(&local).unwrap();
    let local_context = unpublished.branch_context().unwrap();
    let before = counts(&native);
    let remote_objects = objects(&f.git);
    refuses(
        update(&local, &next, "not-shared", &["--merge"]),
        "not a proven fast-forward",
    );
    assert_eq!(unpublished.branch_context().unwrap(), local_context);
    assert_eq!(counts(&native), before);
    assert!(!next.exists());
    refuses(
        update(&native, &next, "no-suffix", &["--merge", "--rebase"]),
        "use only --merge",
    );
    refuses(
        update(
            &native,
            &next,
            "invalid-author",
            &["--merge", "--author", "Not a Git identity"],
        ),
        "Git",
    );
    assert_eq!(counts(&native), before);
    assert!(!next.exists());

    fs::write(native.join("README"), b"untouched live edit").unwrap();
    let output = success(update(&native, &next, "integrate", &["--merge"]));
    let next_repo = Repository::open(&next).unwrap();
    let (selection, name) = next_repo.branch_context().unwrap();
    assert_eq!(name.unwrap().as_str(), "main");
    let merged = selection.revision.unwrap();
    let merge = repo.revision(merged).unwrap();
    assert_eq!(merge.parents, [head, anchor]);
    assert_eq!(merge.root, repo.revision(anchor).unwrap().root);
    assert_eq!(merge.author, who);
    assert_eq!(merge.message, "Merge origin/main");
    assert!(output.contains(&format!("Merge: {merged} parents={head} {anchor}")));
    let (detached, name) = repo.branch_context().unwrap();
    assert!(name.is_none());
    assert_eq!(
        (detached.root, detached.revision),
        (original.root, Some(head))
    );
    assert_eq!(
        fs::read(native.join("README")).unwrap(),
        b"untouched live edit"
    );
    assert_eq!(
        fs::read(next.join("README")).unwrap(),
        b"shared native edit\n"
    );
    assert_eq!(fs::read(next.join("peer-file")).unwrap(), b"peer edit\n");
    assert_eq!(tip(), advanced);
    assert_eq!(objects(&f.git), remote_objects);

    // Exact metadata binds retries, but the remote and destination need not exist.
    let parked = root.join("offline.git");
    let moved = root.join("parked-next");
    fs::rename(&f.git, &parked).unwrap();
    fs::rename(&next, &moved).unwrap();
    assert_eq!(
        success(update(&native, &next, "integrate", &["--merge"])),
        output
    );
    refuses(
        update(&native, &next, "integrate", &["--merge", "-m", "Different"]),
        "request key reused",
    );
    refuses(
        update(
            &native,
            &next,
            "integrate",
            &["--merge", "--author", "Other <other@example.test>"],
        ),
        "request key reused",
    );
    refuses(
        update(&native, &next, "integrate", &[]),
        "request key reused",
    );
    assert!(!next.exists());
    fs::rename(&parked, &f.git).unwrap();
    fs::rename(&moved, &next).unwrap();
    publish(&next);
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main^1"], b"")),
        published
    );
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main^2"], b"")),
        advanced
    );
    git(&peer, &["pull", "--ff-only"], b"");
    assert_eq!(fs::read(peer.join("peer-file")).unwrap(), b"peer edit\n");

    // A Git teammate lands a real merge. Its parents are not a linear
    // continuation; integrate that exact tree without closing the editor.
    let shared = tip();
    git(&peer, &["branch", "side"], b"");
    peer_advance("next-file", b"second peer edit\n");
    git(&peer, &["switch", "side"], b"");
    fs::write(peer.join("feature"), b"side branch edit\n").unwrap();
    git(&peer, &["add", "feature"], b"");
    let identity = ["-c", "user.name=Peer", "-c", "user.email=peer@example.test"];
    git(
        &peer,
        &[&identity[..], &["commit", "-m", "Side branch"]].concat(),
        b"",
    );
    git(&peer, &["switch", "main"], b"");
    git(
        &peer,
        &[
            &identity[..],
            &["merge", "--no-ff", "-m", "Peer merge", "side"],
        ]
        .concat(),
        b"",
    );
    git(&peer, &["push", "origin", "main"], b"");
    let advanced = tip();
    let anchor = fetch(&next);
    let key = "local-00000000000000000000000000000001";
    let here = |offline: bool, options: &[&str]| {
        let mut command = cli_command(
            &next,
            &[
                "--experimental",
                "git",
                "update",
                "--upstream",
                "origin/main",
                "--request-key",
                key,
                "--author",
                who,
            ],
        );
        if offline {
            command.env("PATH", "");
        }
        command.args(options).output().unwrap()
    };
    let editor = fs::metadata(&next).unwrap().ino();
    let prior = next_repo.branch_context().unwrap();
    let inventory = counts(&native);
    fs::write(next.join("note"), b"unrelated live bytes").unwrap();
    fs::write(next.join("feature"), b"overlapping new file").unwrap();
    let choice = ["--merge", "-m", "Preserve both histories"];
    refuses(here(false, &choice), "occupied path");
    assert_eq!(next_repo.branch_context().unwrap(), prior);
    assert_eq!(counts(&native), inventory);
    assert_eq!(
        fs::read(next.join("feature")).unwrap(),
        b"overlapping new file"
    );
    fs::remove_file(next.join("feature")).unwrap();
    let output = success(here(false, &choice));
    let final_revision = next_repo.status().unwrap().revision.unwrap();
    let revision = repo.revision(final_revision).unwrap();
    assert_eq!(revision.parents, [merged, anchor]);
    assert_eq!(revision.root, repo.revision(anchor).unwrap().root);
    assert_eq!(revision.message, "Preserve both histories");
    assert_eq!(fs::metadata(&next).unwrap().ino(), editor);
    assert_eq!(
        fs::read(next.join("note")).unwrap(),
        b"unrelated live bytes"
    );
    assert_eq!(
        fs::read(next.join("feature")).unwrap(),
        b"side branch edit\n"
    );
    assert_eq!(
        fs::read(next.join("next-file")).unwrap(),
        b"second peer edit\n"
    );
    assert_eq!(tip(), advanced);
    assert!(output.contains("operation=git-merge-here branch=main upstream=origin/main"));
    assert!(output.contains(&format!("merge-parent={anchor}")));
    fs::rename(&f.git, &parked).unwrap();
    assert_eq!(success(here(true, &choice)), output);
    refuses(
        here(true, &["--merge", "-m", "Different"]),
        "request key reused",
    );
    fs::rename(&parked, &f.git).unwrap();
    publish(&next);
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main^1"], b"")),
        shared
    );
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main^2"], b"")),
        advanced
    );
    git(&f.git, &["fsck", "--strict"], b"");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_divergence_can_be_replayed_and_resolved_without_touching_live_files() {
    let f = Fixture::with_raw_name(false);
    let (native, mut repo) = f.native();
    let work = native.path();
    let name = track_main(&f, &mut repo);
    let ours = b"local README replacement\n";
    fs::write(work.join("README"), ours).unwrap();
    put(&mut repo, "local", b"README", ours);
    let original = author(&mut repo, "Native <native@example.test>", "Edit README");
    let prior = repo.revision(original).unwrap();

    let theirs = b"remote README replacement\n";
    let remote_blob = hash(&f.git, "blob", theirs);
    let mut listing = f
        .listing
        .split_inclusive(|&byte| byte == 0)
        .filter(|entry| !entry.ends_with(b"\tREADME\0"))
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    listing.extend_from_slice(format!("100644 blob {remote_blob}\tREADME\0").as_bytes());
    let tree = text(git(&f.git, &["mktree", "-z"], &listing));
    let old = f.commit.to_string();
    let old = old.strip_prefix("sha1:").unwrap();
    let remote = hash(
        &f.git,
        "commit",
        &commit_bytes(&tree, Some(old), b"Edit upstream README\n"),
    );
    git(
        &f.git,
        &["update-ref", "refs/heads/main", &remote, old],
        b"",
    );
    let push = ["--experimental", "git", "push", "--upstream", name.as_str()];
    assert!(!cli(work, &push).status.success());
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b"")),
        remote
    );
    success(cli(
        work,
        &[
            "--experimental",
            "git",
            "fetch",
            "--upstream",
            name.as_str(),
        ],
    ));
    let target = repo.git_upstream(&name).unwrap().unwrap().tip.revision;
    let rebased = cli(
        work,
        &["--experimental", "rebase", "--onto", &target.to_string()],
    );
    assert!(String::from_utf8_lossy(&rebased.stderr).contains("Unresolved source conflicts"));
    success(rebased);
    let conflict = success(cli(work, &["show", "README"]));
    let witness = conflict
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Conflict ")
        .unwrap();
    // Inspect all three byte alternatives without guessing term order.
    for bytes in [&b"line one\r\nline two\n"[..], &ours[..], &theirs[..]] {
        let blob = Object::Blob(bytes.to_vec()).id().unwrap().to_string();
        let out = cli(work, &["show", "README", "--variant", &blob]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, bytes);
    }
    let other_blob = Object::Blob(vec![0, 255, 1, 13, 10]).id().unwrap();
    let other = cli(
        work,
        &["show", "README", "--variant", &other_blob.to_string()],
    );
    assert!(
        !other.status.success() && other.stdout.is_empty(),
        "{other:?}"
    );
    let resolution = b"Local and remote README decisions combined\r\n";
    let edited = work.join("readme.resolution");
    fs::write(&edited, resolution).unwrap();
    let resolve = |expect| {
        cli(
            work,
            &[
                "--experimental",
                "source",
                "resolve",
                "README",
                "--expect",
                expect,
                "--file",
                edited.to_str().unwrap(),
            ],
        )
    };
    let wrong = Id::hash(avc::CONFLICT_KIND, b"not the observed conflict")
        .unwrap()
        .to_string();
    let unresolved = repo.status().unwrap();
    assert!(!resolve(&wrong).status.success());
    assert_eq!(repo.status().unwrap(), unresolved);
    success(resolve(witness));
    success(cli(work, &["--experimental", "amend"]));
    let head = repo
        .revision(repo.status().unwrap().revision.unwrap())
        .unwrap();
    assert_eq!(head.parents, [target]);
    assert_eq!(head.change, prior.change);
    assert_eq!(head.author, prior.author);
    assert_eq!(head.message, prior.message);
    assert_eq!(fs::read(work.join("README")).unwrap(), ours);
    success(cli(work, &push));
    let child = text(git(&f.git, &["rev-parse", "refs/heads/main"], b""));
    assert_eq!(
        text(git(&f.git, &["show", "-s", "--format=%P", &child], b"")),
        remote
    );
    assert_eq!(
        text(git(
            &f.git,
            &["diff-tree", "--no-commit-id", "--name-only", "-r", &child],
            b""
        )),
        "README"
    );
    assert_eq!(
        git(&f.git, &["show", &format!("{child}:README")], b""),
        resolution
    );
}

#[test]
fn cli_push_then_refresh_and_push_again_preserves_ancestry_and_exact_source() {
    let f = Fixture::new();
    let (native, mut repo) = f.native();
    let name = track_main(&f, &mut repo);
    let old = f.commit.to_string();
    let old_hex = old.strip_prefix("sha1:").unwrap();
    git(
        &f.git,
        &["update-ref", "refs/heads/untouched", old_hex],
        b"",
    );
    put(&mut repo, "edit", b"new", b"published\r\n");
    let revision = author(&mut repo, "Native <native@example.test>", "child");
    put(&mut repo, "dirty", b"draft", b"not selected for push");
    let selected = repo.status().unwrap();
    let revision_text = revision.to_string();
    let args = [
        "git",
        "push",
        "--upstream",
        name.as_str(),
        "--revision",
        &revision_text,
        "--expected-generation",
        "1",
        "--expected-commit",
        &old,
        "--request-key",
        "publish",
    ];
    assert!(!cli(native.path(), &args).status.success());
    let args = [&["--experimental"][..], &args].concat();
    let output = success(cli(native.path(), &args));
    assert!(output.contains("publication=acknowledged"));
    let Some(Receipt::GitPush(first)) = repo.receipt("publish").unwrap() else {
        panic!("missing push receipt")
    };
    let actual = text(git(&f.git, &["rev-parse", "refs/heads/main"], b""));
    assert_eq!(actual.parse::<GitOid>().unwrap(), first.candidate);
    assert_eq!(first.expected, f.commit);
    assert_eq!(first.revision, revision);
    assert_eq!(
        text(git(&f.git, &["show", "-s", "--format=%P", &actual], b"")),
        old_hex
    );
    assert_eq!(
        git(&f.git, &["show", &format!("{actual}:new")], b""),
        b"published\r\n"
    );
    assert_eq!(
        text(git(
            &f.git,
            &["ls-tree", "--name-only", &actual, "draft"],
            b""
        )),
        ""
    );
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/untouched"], b"")),
        old_hex
    );
    assert_eq!(repo.status().unwrap(), selected);
    assert_eq!(repo.git_upstream(&name).unwrap().unwrap().commit, f.commit);

    // The new observation has an import anchor unrelated to the original
    // native ID. The next push proves fast-forward in Git, not in that DAG.
    let refresh = repo
        .refresh_git(&name, 1, first.candidate, "observed-publish")
        .unwrap();
    assert_ne!(refresh.after.revision, revision);
    let next = author(&mut repo, "Native <native@example.test>", "second");
    let GitPushResult::Acknowledged(second) = repo
        .push_git(&name, 2, first.candidate, next, "publish-2")
        .unwrap()
    else {
        panic!("second push did not acknowledge")
    };
    let second_hex = second.candidate.to_string().replace("sha1:", "");
    assert_eq!(
        text(git(
            &f.git,
            &["show", "-s", "--format=%P", &second_hex],
            b""
        )),
        actual
    );
    fs::rename(&f.git, f.git.with_extension("offline")).unwrap();
    assert_eq!(success(cli(native.path(), &args)), output);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_update_obtains_ancestry_over_authenticated_https_without_pushing() {
    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let server = https::HttpsServer::start(&root);
    let ca = server.ca_file();
    let native = root.join("native-https");
    let next = root.join("updated-https");
    let invoke = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_avc"));
        cmd.current_dir(&root);
        server.command(&mut cmd);
        let result = cmd
            .args([
                "--experimental",
                "git",
                "--https-auth",
                "--https-ca-file",
                ca.to_str().unwrap(),
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(!has_secret(&result.stdout) && !has_secret(&result.stderr));
        result
    };
    let run = |args: &[&str]| success(invoke(args));
    run(&[
        "clone",
        &server.url("foreign.git"),
        native.to_str().unwrap(),
        "--branch",
        "main",
    ]);
    let oid = f.advance();
    let before = objects(&f.git);
    let fetch = run(&[
        "fetch",
        "--upstream",
        "origin/main",
        "--repository",
        native.to_str().unwrap(),
    ]);
    assert!(fetch.contains(&oid.to_string()));
    let update = run(&[
        "update",
        "--upstream",
        "origin/main",
        "--to",
        next.to_str().unwrap(),
        "--repository",
        native.to_str().unwrap(),
    ]);
    assert!(update.contains(&oid.to_string()));
    assert_eq!(fs::read(next.join("upstream")).unwrap(), b"upstream only\n");
    assert_eq!(objects(&f.git), before);
    assert_eq!(server.receives(), 0);
    assert!(!server.saw_webdav());

    let mut shared = None;
    for (message, bytes) in [
        ("Shared", b"first".as_slice()),
        ("Local", b"second".as_slice()),
    ] {
        fs::write(next.join("README"), bytes).unwrap();
        success(cli(
            &next,
            &[
                "--experimental",
                "commit",
                "--author",
                "Ada <ada@example.test>",
                "-m",
                message,
            ],
        ));
        if message == "Shared" {
            shared = Some(repo_head(&next));
            run(&[
                "push",
                "--upstream",
                "origin/main",
                "--repository",
                next.to_str().unwrap(),
            ]);
        }
    }
    let published = text(git(&f.git, &["rev-parse", "refs/heads/main"], b""));
    let tree = text(git(&f.git, &["rev-parse", "refs/heads/main^{tree}"], b""));
    let newer = hash(
        &f.git,
        "commit",
        &commit_bytes(&tree, Some(&published), b"Another Git commit\n"),
    );
    git(
        &f.git,
        &["update-ref", "refs/heads/main", &newer, &published],
        b"",
    );
    run(&[
        "fetch",
        "--upstream",
        "origin/main",
        "--repository",
        next.to_str().unwrap(),
    ]);
    let replayed = root.join("replayed-https");
    let old = repo_head(&next);
    let before = objects(&f.git);
    let args = [
        "update",
        "--rebase",
        "--upstream",
        "origin/main",
        "--repository",
        next.to_str().unwrap(),
        "--to",
        replayed.to_str().unwrap(),
        "--request-key",
        "https-linked-replay",
    ];
    fs::write(next.join("README"), b"later editor bytes").unwrap();
    let output = run(&args);
    assert!(output.contains(&format!("Rewrite: {old} ->")));
    let repo = Repository::open(&replayed).unwrap();
    let head = repo_head(&replayed);
    let [parent] = repo.revision(head).unwrap().parents.try_into().unwrap();
    assert_eq!(repo.revision(parent).unwrap().parents, [shared.unwrap()]);
    let origin = repo.git_origin(parent).unwrap().unwrap();
    assert_eq!(origin.commit, newer.parse().unwrap());
    assert_eq!(origin.parents, [published.parse().unwrap()]);
    assert_eq!(repo_head(&next), old);
    assert_eq!(
        fs::read(next.join("README")).unwrap(),
        b"later editor bytes"
    );
    assert_eq!(fs::read(replayed.join("README")).unwrap(), b"second");
    assert_eq!(objects(&f.git), before);
    assert_eq!(server.receives(), 1);
    assert!(!server.saw_webdav());
    fs::rename(&f.git, root.join("offline.git")).unwrap();
    assert_eq!(run(&args), output);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn https_pull_reuses_the_verified_snapshot_and_rejects_a_tip_change_while_deepening() {
    let f = Fixture::with_raw_name(false);
    let root = f._temp.path().canonicalize().unwrap();
    let native = root.join("https-editor");
    let upstream: RefName = "origin/main".parse().unwrap();
    let mut payload = vec![0; 1024 * 1024];
    blake3::Hasher::new().finalize_xof().fill(&mut payload);
    let oid = hash(&f.git, "blob", &payload);
    let mut listing = f.listing;
    listing.extend_from_slice(format!("100644 blob {oid}\tasset\0").as_bytes());
    let tree = text(git(&f.git, &["mktree", "-z"], &listing));
    let first = f.commit.to_string().replace("sha1:", "");
    let step = |tree: &str, before: &str, description: &[u8]| {
        let tip = hash(
            &f.git,
            "commit",
            &commit_bytes(tree, Some(before), description),
        );
        git(
            &f.git,
            &["update-ref", "refs/heads/main", &tip, before],
            b"",
        );
        tip
    };
    let base = step(&tree, &first, b"Base with an unchanged asset\n");
    let server = https::HttpsServer::start(&root);
    let ca = server.ca_file();
    let auth = avc::git::GitHttpsOptions::basic(https::USER, https::TOKEN)
        .unwrap()
        .with_ca_file(ca.clone());
    let run = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_avc"));
        server.command(&mut cmd);
        let out = cmd
            .current_dir(&root)
            .args([
                "--experimental",
                "git",
                "--https-auth",
                "--https-ca-file",
                ca.to_str().unwrap(),
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(!has_secret(&out.stdout) && !has_secret(&out.stderr));
        success(out)
    };
    run(&[
        "clone",
        &server.url("foreign.git"),
        native.to_str().unwrap(),
        "--branch",
        "main",
    ]);
    let repo = Repository::open(&native).unwrap();
    let before = repo.branch_context().unwrap();
    let inode = fs::metadata(&native).unwrap().ino();
    fs::write(native.join("editor-note"), b"keep open and unchanged").unwrap();

    let added = hash(&f.git, "blob", b"incoming peer bytes\n");
    listing.extend_from_slice(format!("100644 blob {added}\tpeer-file\0").as_bytes());
    let next_tree = text(git(&f.git, &["mktree", "-z"], &listing));
    let next = step(&next_tree, &base, b"First peer advance\n");
    let pinned =
        Repository::fetch_git_for_pull(&native, &upstream, "https-deepen-first", &auth).unwrap();
    let observation = pinned.receipt().after;
    let latest = step(&next_tree, &next, b"Concurrent peer advance\n");
    let key = "local-00000000000000000000000000000051";
    let who = "Ada <ada@example.test>";
    let stale = Repository::replay_or_prepare_git_pull(
        &native,
        pinned,
        key,
        &auth,
        Some((who, "Integrate")),
    )
    .unwrap_err();
    assert!(
        matches!(stale, Error::StaleGitTip { expected, actual }
        if expected == next.parse().unwrap() && actual == latest.parse().unwrap()),
        "{stale}"
    );
    assert_eq!(repo.branch_context().unwrap(), before);
    assert_eq!(
        repo.git_upstream(&upstream).unwrap().unwrap().tip,
        observation
    );
    assert!(repo.receipt(key).unwrap().is_none());
    assert!(!native.join("peer-file").exists());

    let start = server.upload_bytes().len();
    let out = run(&[
        "pull",
        "--merge",
        "--rebase",
        "--author",
        who,
        "--repository",
        native.to_str().unwrap(),
    ]);
    assert!(out.contains("operation=git-advance-here"), "{out}");
    let uploads = server.upload_bytes();
    let sizes = &uploads[start..];
    // Allow negotiation packets and compression variance, but not another
    // copy of the unchanged, incompressible asset during the ancestry fetch.
    assert!(
        sizes.iter().filter(|&&n| n >= payload.len()).count() == 1,
        "{sizes:?}"
    );
    assert!(
        sizes.iter().sum::<usize>() < payload.len() + 256 * 1024,
        "{sizes:?}"
    );
    let after = repo.status().unwrap();
    let origin = repo.git_origin(after.revision.unwrap()).unwrap().unwrap();
    assert_eq!(origin.commit, latest.parse().unwrap());
    assert_eq!(fs::metadata(&native).unwrap().ino(), inode);
    assert_eq!(fs::read(native.join("asset")).unwrap(), payload);
    assert_eq!(
        fs::read(native.join("peer-file")).unwrap(),
        b"incoming peer bytes\n"
    );
    assert_eq!(
        fs::read(native.join("editor-note")).unwrap(),
        b"keep open and unchanged"
    );
    // The opt-in conflict path should keep the verified shallow HTTPS stage,
    // just as the clean pull does. Exercise a fresh peer edit to the same file.
    fs::write(native.join("peer-file"), b"editor version\n").unwrap();
    success(cli(
        &native,
        &[
            "--experimental",
            "commit",
            "--author",
            who,
            "-m",
            "Editor version",
            "peer-file",
        ],
    ));
    let authored = repo.status().unwrap();
    let mut conflicting = listing
        .split_inclusive(|&b| b == 0)
        .filter(|entry| !entry.ends_with(b"\tpeer-file\0"))
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    let peer = hash(&f.git, "blob", b"conflicting peer version\n");
    conflicting.extend_from_slice(format!("100644 blob {peer}\tpeer-file\0").as_bytes());
    let tree = text(git(&f.git, &["mktree", "-z"], &conflicting));
    let incoming = step(&tree, &latest, b"Peer conflicts with editor\n");
    let start = server.upload_bytes().len();
    let out = run(&[
        "pull",
        "--rebase",
        "--prepare",
        "--repository",
        native.to_str().unwrap(),
    ]);
    assert!(out.contains("git update --continue"), "{out}");
    let uploads = server.upload_bytes();
    let sizes = &uploads[start..];
    assert_eq!(
        sizes.iter().filter(|&&n| n >= payload.len()).count(),
        1,
        "{sizes:?}"
    );
    assert!(
        sizes.iter().sum::<usize>() < payload.len() + 256 * 1024,
        "{sizes:?}"
    );
    assert_eq!(repo.status().unwrap().revision, authored.revision);
    assert_eq!(
        repo.git_upstream(&upstream).unwrap().unwrap().commit,
        incoming.parse().unwrap()
    );
    assert_eq!(
        fs::read(native.join("peer-file")).unwrap(),
        b"editor version\n"
    );
    assert_eq!(fs::metadata(&native).unwrap().ino(), inode);
    assert!(Repository::pending_switch(&native).unwrap().is_none());
    let contains = run(&[
        "contains",
        &after.revision.unwrap().to_string(),
        "--upstream",
        "origin/main",
        "--repository",
        native.to_str().unwrap(),
    ]);
    assert!(contains.contains(&format!("projected=sha1:{latest}")));
    assert!(contains.ends_with("contained=true\n"));
    assert_eq!(server.receives(), 0);
    assert!(!server.saw_webdav());
}

#[test]
fn git_push_creates_only_the_named_absent_branch_from_an_exact_base() {
    let f = Fixture::new();
    let (native, mut repo) = f.native();
    let work = native.path();
    let upstream = track_main(&f, &mut repo);
    let old = f.commit.to_string();
    let old_hex = old.strip_prefix("sha1:").unwrap();
    let base = repo.status().unwrap().revision.unwrap().to_string();
    put(
        &mut repo,
        "topic-bytes",
        b"topic",
        b"exact published bytes\r\n",
    );
    let revision = author(&mut repo, "Native <native@example.test>", "review me").to_string();
    put(&mut repo, "only-saved", b"draft", b"do not publish");
    let selected = repo.status().unwrap();
    let track = repo.git_upstream(&upstream).unwrap();
    let push = |branch: &str, revision: &str, key: &str| {
        cli(
            work,
            &[
                "--experimental",
                "git",
                "push",
                "--upstream",
                upstream.as_str(),
                "--create",
                branch,
                "--expected-generation",
                "1",
                "--expected-commit",
                &old,
                "--revision",
                revision,
                "--request-key",
                key,
            ],
        )
    };
    for branch in [
        "topic",
        "refs/tags/topic",
        "refs/heads/main",
        "refs/heads/../topic",
    ] {
        assert!(
            !push(branch, &revision, "invalid-target").status.success(),
            "{branch}"
        );
        assert!(repo.receipt("invalid-target").unwrap().is_none());
    }
    git(
        &f.git,
        &["symbolic-ref", "refs/heads/dangling", "refs/heads/missing"],
        b"",
    );
    assert!(
        !push("refs/heads/dangling", &revision, "symbolic")
            .status
            .success()
    );
    assert!(repo.receipt("symbolic").unwrap().is_none());
    assert_eq!(
        text(git(&f.git, &["symbolic-ref", "refs/heads/dangling"], b"")),
        "refs/heads/missing"
    );
    git(
        &f.git,
        &["symbolic-ref", "--delete", "refs/heads/dangling"],
        b"",
    );

    success(push("refs/heads/same-base", &base, "publish-base"));
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/same-base"], b"")),
        old_hex
    );
    let target = "refs/heads/review/topic";
    let published = success(push(target, &revision, "new-review"));
    assert!(
        published.contains("expected=absent") && published.contains("publication=acknowledged")
    );
    let Some(Receipt::GitPush(receipt)) = repo.receipt("new-review").unwrap() else {
        panic!("missing Git branch creation receipt")
    };
    assert_eq!(receipt.new_branch.unwrap().branch(), target);
    let candidate = text(git(&f.git, &["rev-parse", target], b""));
    assert_eq!(candidate.parse::<GitOid>().unwrap(), receipt.candidate);
    assert_eq!(
        text(git(&f.git, &["show", "-s", "--format=%P", &candidate], b"")),
        old_hex
    );
    assert_eq!(
        git(&f.git, &["show", &format!("{candidate}:topic")], b""),
        b"exact published bytes\r\n"
    );
    assert!(git(&f.git, &["ls-tree", &candidate, "draft"], b"").is_empty());
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b"")),
        old_hex
    );
    assert_eq!(repo.status().unwrap(), selected);
    assert_eq!(repo.git_upstream(&upstream).unwrap(), track);
    assert_eq!(fs::read(work.join("live")).unwrap(), b"untouched");
    assert!(
        !push(target, &revision, "same-oid-different-key")
            .status
            .success()
    );
    assert!(repo.receipt("same-oid-different-key").unwrap().is_none());
    assert!(
        !push("refs/heads/other", &revision, "new-review")
            .status
            .success()
    );
    assert!(
        !push("refs/heads/review", &revision, "namespace-in-use")
            .status
            .success()
    );
    assert_eq!(text(git(&f.git, &["rev-parse", target], b"")), candidate);
    assert_eq!(success(push(target, &revision, "new-review")), published);
    assert_eq!(
        success(cli(
            work,
            &["--experimental", "git", "push", "--resume", "new-review"]
        )),
        published
    );
    success(cli(
        work,
        &[
            "--experimental",
            "git",
            "upstream",
            "add",
            "review/topic",
            "--remote",
            f.git.to_str().unwrap(),
            "--branch",
            target,
            "--commit",
            &candidate,
            "--request-key",
            "bind-review",
        ],
    ));
    let followup = author(&mut repo, "Native <native@example.test>", "address review");
    let GitPushResult::Acknowledged(followup) = repo
        .push_git(
            &"review/topic".parse().unwrap(),
            1,
            receipt.candidate,
            followup,
            "push-review",
        )
        .unwrap()
    else {
        panic!("follow-up push did not finish")
    };
    let tip = text(git(&f.git, &["rev-parse", target], b""));
    assert_eq!(tip.parse::<GitOid>().unwrap(), followup.candidate);
    assert_eq!(
        text(git(&f.git, &["show", "-s", "--format=%P", &tip], b"")),
        candidate
    );
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b"")),
        old_hex
    );

    let moved = f.advance();
    let stale = push("refs/heads/stale-base", &revision, "stale-base");
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("stale Git push target"));
    assert!(repo.receipt("stale-base").unwrap().is_none());
    repo.refresh_git(&upstream, 1, moved, "observe-main")
        .unwrap();
    let no_ancestry = repo
        .publish_git(
            avc::repository::GitPushRequest {
                key: "unrelated-candidate",
                name: &upstream,
                generation: 2,
                expected: moved,
                revision: revision.parse().unwrap(),
                create: Some("refs/heads/unrelated"),
            },
            &Default::default(),
        )
        .unwrap_err();
    assert!(
        no_ancestry
            .to_string()
            .contains("not a proven fast-forward")
    );
    assert!(repo.receipt("unrelated-candidate").unwrap().is_none());
    git(&f.git, &["fsck", "--full", "--strict"], b"");
}

#[test]
fn git_https_creates_branches_with_an_absence_lease_and_read_only_retry() {
    let f = Fixture::new();
    let server = https::HttpsServer::start(f.git.parent().unwrap());
    let (native, mut repo) = f.native();
    let ca = server.ca_file();
    let remote = server.url("foreign.git");
    let old = f.commit.to_string();
    let old_hex = old.strip_prefix("sha1:").unwrap();
    let auth = ["--https-auth", "--https-ca-file", ca.to_str().unwrap()];
    let run = |options: &[&str], args: &[&str]| {
        let mut cmd = cli_command(native.path(), &["--experimental", "git"]);
        server.command(&mut cmd);
        cmd.args(options).args(args).output().unwrap()
    };
    success(run(
        &auth,
        &[
            "upstream",
            "add",
            "network",
            "--remote",
            &remote,
            "--branch",
            "refs/heads/main",
            "--commit",
            &old,
            "--request-key",
            "topic-base",
        ],
    ));
    put(&mut repo, "net-topic", b"topic", b"approved for review\n");
    let revision = author(&mut repo, "Native <native@example.test>", "publish feature").to_string();
    let push = |opts: &[&str], branch: &str, key: &str| {
        run(
            opts,
            &[
                "push",
                "--upstream",
                "network",
                "--create",
                branch,
                "--expected-generation",
                "1",
                "--expected-commit",
                &old,
                "--revision",
                &revision,
                "--request-key",
                key,
            ],
        )
    };
    let topic = "refs/heads/topic";
    let live = |branch| text(git(&f.git, &["rev-parse", branch], b""));
    // The server creates topic with a *fast-forwardable* tip after Git sees it
    // absent. The wire old-OID must be zero, not the base commit.
    server.on_receive("race-topic-oid", old_hex.as_bytes());
    let raced = push(&auth, topic, "create-race");
    assert!(!raced.status.success());
    assert!(String::from_utf8_lossy(&raced.stdout).contains("publication=pending"));
    assert_eq!(server.receives(), 1);
    assert_eq!(live(topic), old_hex);
    assert!(!push(&auth, topic, "already-there").status.success());
    assert!(repo.receipt("already-there").unwrap().is_none());
    let ack = success(push(&auth, "refs/heads/ack", "create-ack"));
    assert!(ack.contains("expected=absent") && ack.contains("publication=acknowledged"));
    assert_eq!(ack, success(push(&[], "refs/heads/ack", "create-ack")));
    assert_eq!(server.receives(), 2);

    git(&f.git, &["update-ref", "-d", topic, old_hex], b"");
    server.on_receive("drop-reply", b"");
    let lost = push(&auth, topic, "create-lost");
    assert!(!lost.status.success());
    assert!(String::from_utf8_lossy(&lost.stderr).contains("candidate observed, writer unknown"));
    let Some(Receipt::GitPush(receipt)) = repo.receipt("create-lost").unwrap() else {
        panic!("missing Git create intent")
    };
    assert!(!receipt.acknowledged);
    assert_eq!(receipt.new_branch.unwrap().branch(), topic);
    let candidate = live(topic);
    assert_eq!(candidate.parse::<GitOid>().unwrap(), receipt.candidate);
    assert_eq!(live("refs/heads/ack"), candidate);
    assert_eq!(live("refs/heads/main"), old_hex);
    assert_eq!(
        git(&f.git, &["show", &format!("{candidate}:topic")], b""),
        b"approved for review\n"
    );
    assert_eq!(server.receives(), 3);
    let resume = ["push", "--resume", "create-lost"];
    let retry = run(&auth, &resume);
    assert!(!retry.status.success());
    assert!(String::from_utf8_lossy(&retry.stderr).contains("candidate observed, writer unknown"));
    git(&f.git, &["update-ref", "-d", topic, &candidate], b"");
    let retry = run(&auth, &resume);
    assert!(!retry.status.success());
    assert!(String::from_utf8_lossy(&retry.stderr).contains("branch missing"));
    assert_eq!(server.receives(), 3);
    assert!(!server.saw_webdav());
    git(&f.git, &["fsck", "--full", "--strict"], b"");
}

#[test]
fn authenticated_https_push_enforces_server_lease_and_reconciles_lost_reply() {
    let f = Fixture::new();
    let server = https::HttpsServer::start(f.git.parent().unwrap());
    let (native, mut repo) = f.native();
    let ca = server.ca_file();
    let remote = server.url("foreign.git");
    let pin = f.commit.to_string();
    let run = |options: &[&str], args: &[&str]| {
        let mut cmd = cli_command(native.path(), &["--experimental", "git"]);
        server.command(&mut cmd);
        let result = cmd.args(options).args(args).output().unwrap();
        for data in [&result.stdout, &result.stderr] {
            assert!(!has_secret(data), "transport secret appeared in output");
        }
        result
    };
    let ca_only = ["--https-ca-file", ca.to_str().unwrap()];
    let auth = ["--https-auth", "--https-ca-file", ca.to_str().unwrap()];
    let add = |url| {
        [
            "upstream",
            "add",
            "network",
            "--remote",
            url,
            "--branch",
            "refs/heads/main",
            "--commit",
            &pin,
            "--request-key",
            "https-bind",
        ]
    };
    assert!(!run(&ca_only, &add(&remote)).status.success()); // no implicit env auth
    assert!(!run(&["--https-auth"], &add(&remote)).status.success()); // TLS is verified
    let redirect = server.url("redirect.git");
    assert!(!run(&auth, &add(&redirect)).status.success());
    assert!(repo.receipt("https-bind").unwrap().is_none());
    let initial = success(run(&auth, &add(&remote)));
    assert_eq!(success(run(&[], &add(&remote))), initial); // durable, no cert/token needed

    put(
        &mut repo,
        "net-edit",
        b"network",
        b"exact TLS publication\r\n",
    );
    let first = author(&mut repo, "Native <native@example.test>", "net-one").to_string();
    let push = |revision, generation, expected, req| {
        [
            "push",
            "--upstream",
            "network",
            "--revision",
            revision,
            "--expected-generation",
            generation,
            "--expected-commit",
            expected,
            "--request-key",
            req,
        ]
    };
    let first_push = push(&first, "1", &pin, "https-first");
    assert!(!run(&ca_only, &first_push).status.success());
    assert!(repo.receipt("https-first").unwrap().is_none());
    let first_ack = success(run(&auth, &first_push));
    assert!(first_ack.contains("publication=acknowledged"));
    assert_eq!(server.receives(), 1);
    let live = || text(git(&f.git, &["rev-parse", "refs/heads/main"], b""));
    let published = live();
    assert_eq!(
        text(git(&f.git, &["show", "-s", "--format=%P", &published], b"")),
        pin.strip_prefix("sha1:").unwrap()
    );
    assert_eq!(
        git(&f.git, &["show", &format!("{published}:network")], b""),
        b"exact TLS publication\r\n"
    );
    assert_eq!(success(run(&[], &first_push)), first_ack);
    success(run(
        &auth,
        &[
            "fetch",
            "--upstream",
            "network",
            "--commit",
            &published,
            "--expected-generation",
            "1",
            "--request-key",
            "https-refresh",
        ],
    ));

    let second = author(&mut repo, "Native <native@example.test>", "net-two").to_string();
    server.on_receive(
        "dumb-receive",
        format!("{published}\trefs/heads/main\n").as_bytes(),
    );
    let dumb = run(&auth, &push(&second, "2", &published, "https-dumb"));
    assert!(!dumb.status.success());
    assert!(String::from_utf8_lossy(&dumb.stdout).contains("publication=pending"));
    assert!(
        !server.saw_webdav(),
        "implicit WebDAV fallback bypassed the lease protocol"
    );
    assert_eq!(server.receives(), 1);

    let tree = text(git(&f.git, &["show", "-s", "--format=%T", &published], b""));
    let competing = hash(
        &f.git,
        "commit",
        &commit_bytes(&tree, Some(&published), b"upstream race\n"),
    );
    // Move the server branch after push advertising and before receive-pack's
    // actual ref transaction. Only the old-OID check at the server can win.
    server.on_receive("race-oid", competing.as_bytes());
    let raced = run(&auth, &push(&second, "2", &published, "https-race"));
    assert!(!raced.status.success(), "upstream race was overwritten");
    assert!(String::from_utf8_lossy(&raced.stdout).contains("publication=pending"));
    assert!(String::from_utf8_lossy(&raced.stderr).contains(&competing));
    assert_eq!(live(), competing);
    assert_eq!(server.receives(), 2);

    git(
        &f.git,
        &["update-ref", "refs/heads/main", &published, &competing],
        b"",
    );
    server.on_receive("drop-reply", b"");
    let lost_args = push(&second, "2", &published, "https-lost");
    let lost = run(&auth, &lost_args);
    assert!(!lost.status.success());
    assert!(String::from_utf8_lossy(&lost.stderr).contains("candidate observed, writer unknown"));
    let Some(Receipt::GitPush(receipt)) = repo.receipt("https-lost").unwrap() else {
        panic!("missing HTTPS intent")
    };
    assert!(!receipt.acknowledged);
    assert_eq!(live().parse::<GitOid>().unwrap(), receipt.candidate);
    assert_eq!(server.receives(), 3);
    let retry = run(&auth, &lost_args);
    assert!(!retry.status.success());
    assert!(String::from_utf8_lossy(&retry.stderr).contains("candidate observed, writer unknown"));
    let resume = ["push", "--resume", "https-lost"];
    let unauthenticated_retry = run(&ca_only, &resume);
    assert!(!unauthenticated_retry.status.success());
    assert!(String::from_utf8_lossy(&unauthenticated_retry.stderr).contains("branch unavailable"));
    git(
        &f.git,
        &["update-ref", "refs/heads/main", &published, &live()],
        b"",
    );
    let retry = run(&auth, &resume);
    assert!(!retry.status.success());
    assert!(String::from_utf8_lossy(&retry.stderr).contains(&published));
    assert_eq!(live(), published);
    assert_eq!(server.receives(), 3);
    for file in fs::read_dir(native.path().join(".avc")).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_file() {
            assert!(
                !has_secret(&fs::read(file.path()).unwrap()),
                "transport secret persisted"
            );
        }
    }
}

fn has_secret(data: &[u8]) -> bool {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let basic = STANDARD.encode(format!("{}:{}", https::USER, https::TOKEN));
    [https::TOKEN.as_bytes(), basic.as_bytes()]
        .into_iter()
        .any(|secret| data.windows(secret.len()).any(|part| part == secret))
}

#[cfg(unix)]
#[test]
fn local_native_push_stages_only_missing_objects_before_borrowing_receiver() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut f = Fixture::new();
    // Force the corrupt slot below into a later cat-file window. Populate
    // the old source before native import, so only the edited path is new.
    // This first path exceeds the inline plan budget, so all the later
    // fillers (including the damaged slot) use staged candidate bytes.
    let spill = hash(&f.git, "blob", &vec![b'1'; 4 * 1024 * 1024 + 1]);
    f.listing
        .extend_from_slice(format!("100644 blob {spill}\t0-spill\0").as_bytes());
    let mut filler = Vec::new();
    for i in 0..40 {
        let bytes = format!("unchanged {i:02}\n");
        let oid = hash(&f.git, "blob", bytes.as_bytes());
        f.listing
            .extend_from_slice(format!("100644 blob {oid}\tfiller-{i:02}\0").as_bytes());
        filler.push(oid);
    }
    f.tree = text(git(&f.git, &["mktree", "-z"], &f.listing));
    let old = f.commit.to_string();
    f.raw = commit_bytes(&f.tree, Some(&old[5..]), b"Wide old source\n");
    f.commit = hash(&f.git, "commit", &f.raw).parse().unwrap();
    let new = f.commit.to_string();
    git(
        &f.git,
        &["update-ref", "refs/heads/main", &new[5..], &old[5..]],
        b"",
    );
    let (native, mut repo) = f.native();
    let name = track_main(&f, &mut repo);
    let edit = b"new README 2\n";
    put(&mut repo, "edit", b"README", edit);
    let revision = author(&mut repo, "Native <native@example.test>", "publish").to_string();
    let expected = f.commit.to_string();
    let work = tempfile::tempdir().unwrap();
    let commands = work.path().join("commands");
    let wrapper = work.path().join("git");
    let path = std::env::var_os("PATH").unwrap();
    let git_exe = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    let remote = f.git.canonicalize().unwrap();
    fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
root='' kind='' write='' hash='' batch='' cat='' buffered='' next=''
for arg do
  case "$next" in
    root) root="$arg"; next=''; continue;;
    kind) kind="$arg"; next=''; continue;;
  esac
  case "$arg" in
    --git-dir) next=root;;
    hash-object) hash=1;;
    --stdin-paths) batch=1;;
    --batch-command) cat=1;;
    --buffer) buffered=1;;
    -t) next=kind;;
    -w) write=1;;
  esac
done
if [ -n "$hash" ]; then
  if [ -n "$write" ]; then
    if [ -e "$root/objects/info/alternates" ]; then
      printf 'unexpected write with alternate\n' >&2
      exit 97
    fi
    if [ "$root" = '{}' ]; then slot=receiver; else slot=scratch; fi
    printf 'write %s %s\n' "$slot" "$kind" >> '{}'
  else
    [ -n "$batch" ] || {{ printf 'unexpected unbatched syntax check\n' >&2; exit 98; }}
    printf 'check %s\n' "$kind" >> '{}'
  fi
fi
if [ -n "$cat" ] && [ -n "$buffered" ]; then printf 'slot batch\n' >> '{}'; fi
exec '{}' "$@"
"#,
            remote.display(),
            commands.display(),
            commands.display(),
            commands.display(),
            git_exe.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(work.path().to_owned()).chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let run = || {
        cli_command(
            native.path(),
            &[
                "--experimental",
                "git",
                "push",
                "--upstream",
                name.as_str(),
                "--revision",
                &revision,
                "--expected-generation",
                "1",
                "--expected-commit",
                &expected,
                "--request-key",
                "sparse-stage",
            ],
        )
        .env("PATH", &path)
        .output()
        .unwrap()
    };

    // A missing candidate slot in the first window cannot authorize writes
    // when a later window contains a present but same-size corrupt slot.
    let new_blob = text(git(&remote, &["hash-object", "--stdin"], edit));
    let original = filler.iter().max().unwrap();
    let other = hash(&remote, "blob", b"unchanged XX\n");
    let loose = |oid: &str| remote.join("objects").join(&oid[..2]).join(&oid[2..]);
    // There are at most 14 non-filler slots other than this blob.
    assert!(filler.iter().filter(|oid| **oid < new_blob).count() + 14 < 32);
    assert!(!loose(&new_blob).exists());
    let slot = loose(original);
    let saved = work.path().join("original");
    fs::rename(&slot, &saved).unwrap();
    fs::copy(loose(&other), &slot).unwrap();
    let before = objects(&remote);
    let refusal = run();
    assert!(!refusal.status.success());
    assert!(text(refusal.stderr).contains("stored Git candidate differs from plan"));
    assert!(repo.receipt("sparse-stage").unwrap().is_none());
    assert_eq!(objects(&remote), before);
    assert!(!loose(&new_blob).exists());
    assert_eq!(
        text(git(&remote, &["rev-parse", "refs/heads/main"], b"")),
        &expected[5..]
    );
    let refused_calls = fs::read_to_string(&commands).unwrap();
    assert!(!refused_calls.contains("write "));
    assert_eq!(
        refused_calls
            .lines()
            .filter(|line| *line == "slot batch")
            .count(),
        1
    );
    fs::rename(saved, slot).unwrap();

    fs::write(&commands, "").unwrap();
    success(run());
    let calls = fs::read_to_string(&commands).unwrap();
    assert!(!calls.lines().any(|line| line == "check blob"), "{calls}");
    // Two full recipient scans plus both isolated and real write readbacks.
    assert_eq!(
        calls.lines().filter(|line| *line == "slot batch").count(),
        4,
        "{calls}"
    );
    // One batch per kind for graph projection, private staging qualification,
    // and the actual receiver recheck after intent; never per structured object.
    for kind in ["check tree", "check commit"] {
        assert_eq!(
            calls.lines().filter(|line| *line == kind).count(),
            3,
            "{calls}"
        );
    }
    let mut writes = calls
        .lines()
        .filter(|line| line.starts_with("write "))
        .collect::<Vec<_>>();
    writes.sort_unstable();
    assert_eq!(
        writes,
        [
            "write receiver blob",
            "write receiver commit",
            "write receiver tree",
            "write scratch blob",
            "write scratch commit",
            "write scratch tree"
        ]
    );
    let candidate = text(git(&remote, &["rev-parse", "refs/heads/main"], b""));
    assert_eq!(
        text(git(
            &remote,
            &["show", "-s", "--format=%P", &candidate],
            b""
        )),
        &expected[5..]
    );
    assert_eq!(git(&remote, &["show", "refs/heads/main:README"], b""), edit);
}

#[test]
fn push_preflight_refuses_stale_nonfastforward_and_incomplete_graphs_without_target_writes() {
    let f = Fixture::new();
    let native = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(native.path()).unwrap();
    let name = track_main(&f, &mut repo);
    put(
        &mut repo,
        "source-unrelated",
        b"unrelated",
        b"not a descendant",
    );
    let unrelated = author(&mut repo, "Native <native@example.test>", "unrelated");
    let before = objects(&f.git);
    let refused = repo
        .push_git(&name, 1, f.commit, unrelated, "non-fast-forward")
        .unwrap_err();
    assert!(
        refused.to_string().contains("not a proven fast-forward"),
        "{refused}"
    );
    assert_eq!(objects(&f.git), before);
    assert!(repo.receipt("non-fast-forward").unwrap().is_none());

    let old_native = repo.git_upstream(&name).unwrap().unwrap().tip.revision;
    repo.select_revision(old_native, repo.status().unwrap().generation, "base")
        .unwrap();
    let child = author(&mut repo, "Native <native@example.test>", "candidate");
    let older = repo.git_origin(old_native).unwrap().unwrap().parents[0]
        .to_string()
        .replace("sha1:", "");
    let file = f.git.join("objects").join(&older[..2]).join(&older[2..]);
    let bytes = fs::read(&file).unwrap();
    fs::remove_file(&file).unwrap();
    let before = objects(&f.git);
    let refused = repo
        .push_git(&name, 1, f.commit, child, "incomplete")
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("complete candidate object graph"),
        "{refused}"
    );
    assert_eq!(objects(&f.git), before);
    assert!(repo.receipt("incomplete").unwrap().is_none());
    fs::write(&file, bytes).unwrap();

    let latest = f.advance();
    let before = objects(&f.git);
    let refused = repo
        .push_git(&name, 1, f.commit, child, "stale")
        .unwrap_err();
    assert!(
        refused.to_string().contains("stale Git push target"),
        "{refused}"
    );
    assert_eq!(objects(&f.git), before);
    assert!(repo.receipt("stale").unwrap().is_none());
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b""))
            .parse::<GitOid>()
            .unwrap(),
        latest
    );
}

#[test]
fn competing_pushes_with_the_same_git_lease_cannot_both_publish() {
    let f = Fixture::new();
    let (native, mut repo) = f.native();
    let name = track_main(&f, &mut repo);
    let one = author(&mut repo, "Native <native@example.test>", "one");
    let two = author(&mut repo, "Native <native@example.test>", "two");
    let clients = [("push-one", one), ("push-two", two)]
        .map(|(key, id)| (Repository::open(native.path()).unwrap(), key, id));
    let barrier = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        clients
            .map(|(mut client, key, id)| {
                let (barrier, name, old) = (&barrier, &name, f.commit);
                scope.spawn(move || {
                    barrier.wait();
                    client.push_git(name, 1, old, id, key)
                })
            })
            .map(|task| task.join().unwrap())
    });
    let mut winners = results.iter().filter_map(|outcome| match outcome {
        Ok(GitPushResult::Acknowledged(receipt)) => Some(receipt.candidate),
        _ => None,
    });
    let winner = winners
        .next()
        .unwrap_or_else(|| panic!("no acknowledged publisher: {results:?}"));
    assert!(winners.next().is_none(), "both publishers acknowledged");
    for result in results {
        match result {
            // Readback may run while the winning writer is still in flight.
            Ok(GitPushResult::Pending {
                observation: GitPushObservation::Other(oid),
                ..
            }) => assert!(oid == winner || oid == f.commit),
            Ok(GitPushResult::Pending {
                observation: GitPushObservation::Unavailable,
                ..
            }) => {}
            Ok(GitPushResult::Acknowledged(_)) => {}
            Err(refused) => assert!(
                refused.to_string().contains("stale Git push target"),
                "{refused}"
            ),
            pending => panic!("unexpected push outcome: {pending:?}"),
        }
    }
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b""))
            .parse::<GitOid>()
            .unwrap(),
        winner
    );
}

#[test]
fn unacknowledged_push_is_observed_but_never_replayed_after_branch_returns_to_old_tip() {
    let f = Fixture::new();
    let (native, mut repo) = f.native();
    let name = track_main(&f, &mut repo);
    let child = author(&mut repo, "Native <native@example.test>", "candidate");
    let db = rusqlite::Connection::open(native.path().join(".avc/store.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER deny_intent BEFORE INSERT ON operations WHEN NEW.kind = 'push-git' BEGIN SELECT RAISE(ABORT, 'deny publication intent'); END;").unwrap();
    let before = objects(&f.git);
    let denied = repo
        .push_git(&name, 1, f.commit, child, "lost")
        .unwrap_err();
    assert!(denied.to_string().contains("deny publication intent"));
    assert_eq!(objects(&f.git), before);
    assert!(repo.receipt("lost").unwrap().is_none());
    db.execute_batch("DROP TRIGGER deny_intent; CREATE TRIGGER deny_ack BEFORE INSERT ON git_push_acks BEGIN SELECT RAISE(ABORT, 'deny publication acknowledgement'); END;").unwrap();
    let GitPushResult::Pending {
        receipt,
        observation,
        issue: Some(issue),
    } = repo.push_git(&name, 1, f.commit, child, "lost").unwrap()
    else {
        panic!("expected pending Git intent")
    };
    assert_eq!(observation, GitPushObservation::Candidate);
    assert!(
        issue
            .to_string()
            .contains("deny publication acknowledgement")
    );
    assert!(!receipt.acknowledged);
    assert_eq!(
        repo.receipt("lost").unwrap(),
        Some(Receipt::GitPush(receipt.clone()))
    );
    db.execute_batch("DROP TRIGGER deny_ack").unwrap();
    let old = f.commit.to_string().replace("sha1:", "");
    let new = receipt.candidate.to_string().replace("sha1:", "");
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b"")),
        new
    );
    git(&f.git, &["update-ref", "refs/heads/main", &old, &new], b"");
    let GitPushResult::Pending {
        receipt: retry,
        observation,
        issue: None,
    } = repo.push_git(&name, 1, f.commit, child, "lost").unwrap()
    else {
        panic!("retry repeated publication")
    };
    assert_eq!(retry, receipt);
    assert_eq!(observation, GitPushObservation::Other(f.commit));
    assert_eq!(
        text(git(&f.git, &["rev-parse", "refs/heads/main"], b"")),
        old
    );
    assert!(matches!(
        repo.push_git(&name, 2, f.commit, child, "lost"),
        Err(Error::RequestKeyReuse(_))
    ));
    assert!(matches!(
        repo.set_reference(&"unbound".parse().unwrap(), child, 0, "lost"),
        Err(Error::RequestKeyReuse(_))
    ));
}

#[test]
fn fetch_owns_origin_payload_and_name_in_one_transaction() {
    let f = Fixture::new();
    let (native, mut repo) = f.native();
    let upstream = f.advance();
    let name: RefName = "upstream/main".parse().unwrap();
    let original = repo.status().unwrap();
    let seeded = repo
        .set_reference(&name, original.revision.unwrap(), 0, "seed")
        .unwrap();
    let before = counts(native.path());
    let db = rusqlite::Connection::open(native.path().join(".avc/store.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER deny_fetch BEFORE INSERT ON operations WHEN NEW.kind = 'fetch-git' BEGIN SELECT RAISE(ABORT, 'deny fetch receipt'); END;").unwrap();
    let err = repo
        .fetch_git(&f.git, upstream, &name, 1, "fetch")
        .unwrap_err();
    assert!(err.to_string().contains("deny fetch receipt"), "{err}");
    assert_eq!(counts(native.path()), before);
    assert_eq!(repo.reference(&name).unwrap(), Some(seeded.after));
    assert_eq!(repo.status().unwrap(), original);
    assert_eq!(repo.receipt("fetch").unwrap(), None);
    db.execute_batch("DROP TRIGGER deny_fetch").unwrap();

    let fetched = repo.fetch_git(&f.git, upstream, &name, 1, "fetch").unwrap();
    let anchor = fetched.after.revision;
    assert_eq!(fetched.before, Some(seeded.after));
    assert_eq!(fetched.after.generation, 2);
    assert_eq!(
        fetched.operation,
        RefOperation::FetchGit { commit: upstream }
    );
    assert_eq!(repo.status().unwrap(), original);
    assert!(repo.revision(anchor).unwrap().parents.is_empty());
    assert_eq!(
        repo.git_origin(anchor).unwrap().unwrap().parents,
        vec![f.commit]
    );
    assert!(matches!(
        repo.set_reference(&name, anchor, 1, "fetch"),
        Err(Error::RequestKeyReuse(_))
    ));
    let missing_dir = f.git.with_extension("missing");
    assert!(matches!(
        repo.fetch_git(&missing_dir, f.commit, &name, 1, "fetch"),
        Err(Error::RequestKeyReuse(_))
    ));
    assert!(matches!(
        repo.fetch_git(&missing_dir, upstream, &name, 1, "fresh-key"),
        Err(Error::StaleReference {
            expected: 1,
            actual: 2,
            ..
        })
    ));
    assert_eq!(
        repo.set_reference(&name, original.revision.unwrap(), 2, "repin")
            .unwrap()
            .after
            .generation,
        3
    );
    assert_eq!(
        repo.fetch_git(&missing_dir, upstream, &name, 1, "fetch")
            .unwrap(),
        fetched
    );

    // Portable selected history owns the fetched origin, not the local label.
    repo.select_revision(anchor, original.generation, "select-upstream")
        .unwrap();
    let mut portable = Vec::new();
    repo.export_history(&mut portable).unwrap();
    let restored_dir = tempfile::tempdir().unwrap();
    let mut restored = Repository::init(restored_dir.path()).unwrap();
    restored
        .import_history(portable.as_slice(), "restore")
        .unwrap();
    assert_eq!(
        restored.git_origin(anchor).unwrap(),
        repo.git_origin(anchor).unwrap()
    );
    assert_eq!(restored.reference(&name).unwrap(), None);

    // Damage may prevent export, but cannot reclassify an accepted fetched
    // anchor as a native root or erase a completed fetch receipt.
    db.execute_batch("PRAGMA foreign_keys=OFF; DROP TRIGGER git_origins_no_delete")
        .unwrap();
    assert_eq!(
        db.execute(
            "DELETE FROM git_origins WHERE revision = ?1",
            [anchor.to_bytes().unwrap().as_slice()]
        )
        .unwrap(),
        1
    );
    let foreign_before = objects(&f.git);
    assert!(
        repo.export_git(&f.git, anchor)
            .unwrap_err()
            .to_string()
            .contains("missing retained Git origin")
    );
    assert_eq!(objects(&f.git), foreign_before);
    let damaged = counts(native.path());
    let repinned = repo.reference(&name).unwrap();
    let refused = repo
        .fetch_git(&f.git, upstream, &name, 3, "new-fetch")
        .unwrap_err();
    assert!(
        refused.to_string().contains("missing retained Git origin"),
        "{refused}"
    );
    assert_eq!(counts(native.path()), damaged);
    assert_eq!(repo.reference(&name).unwrap(), repinned);
    assert_eq!(repo.receipt("new-fetch").unwrap(), None);
    assert_eq!(repo.receipt("fetch").unwrap(), Some(Receipt::Ref(fetched)));
}

#[test]
fn concurrent_fetch_uses_the_name_cas_and_reconciles_identical_requests() {
    let f = Fixture::new();
    let (native, repo) = f.native();
    let upstream = f.advance();
    let initial = repo.status().unwrap();
    let run = |name: &RefName, keys: [&str; 2]| {
        let barrier = std::sync::Barrier::new(2);
        let barrier = &barrier;
        let git = &f.git;
        let handles = keys.map(|key| (Repository::open(native.path()).unwrap(), key));
        std::thread::scope(|scope| {
            handles
                .map(|(mut handle, key)| {
                    scope.spawn(move || {
                        barrier.wait();
                        handle.fetch_git(git, upstream, name, 0, key)
                    })
                })
                .map(|task| task.join().unwrap())
        })
    };
    let name = "upstream/main".parse().unwrap();
    let mut race = run(&name, ["left", "right"]);
    race.sort_by_key(Result::is_err);
    assert!(race[0].is_ok());
    assert!(matches!(
        race[1],
        Err(Error::StaleReference {
            expected: 0,
            actual: 1,
            ..
        })
    ));
    let second = "shared".parse().unwrap();
    let [a, b] = run(&second, ["same", "same"]);
    assert_eq!(a.unwrap(), b.unwrap());
    assert_eq!(repo.status().unwrap(), initial);
    assert_eq!(repo.references(None, 20).unwrap().len(), 2);
    assert_eq!(counts(native.path()).1, 2); // Original and one fetched origin.
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_published_change_can_be_reversed_without_rewriting_the_git_branch() {
    let f = Fixture::with_raw_name(false);
    let dir = f._temp.path().canonicalize().unwrap();
    let native = dir.join("avc");
    let remote = f.git.canonicalize().unwrap();
    git(
        &remote,
        &["update-ref", "refs/heads/main", &f.commit.to_string()[5..]],
        b"",
    );
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&dir)
            .args([
                "--experimental",
                "git",
                "clone",
                remote.to_str().unwrap(),
                native.to_str().unwrap(),
                "--branch",
                "main",
            ])
            .output()
            .unwrap(),
    );
    let author = "Native <native@example.test>";
    let repo = Repository::open(&native).unwrap();
    let initial = repo.status().unwrap();
    fs::write(native.join("README"), b"regression\n").unwrap();
    success(cli(
        &native,
        &[
            "--experimental",
            "commit",
            "--author",
            author,
            "-m",
            "Regressed",
            "README",
        ],
    ));
    let target = repo.status().unwrap().revision.unwrap();
    fs::write(native.join("later"), b"keep the later change\n").unwrap();
    success(cli(
        &native,
        &[
            "--experimental",
            "commit",
            "--author",
            author,
            "-m",
            "Unrelated fix",
            "later",
        ],
    ));
    success(cli(
        &native,
        &["--experimental", "git", "push", "--upstream", "origin/main"],
    ));
    let remote_tip = || text(git(&remote, &["rev-parse", "refs/heads/main"], b""));
    let shared_tip = remote_tip();
    let stock = dir.join("stock");
    git(
        &dir,
        &[
            "clone",
            "--branch",
            "main",
            remote.to_str().unwrap(),
            stock.to_str().unwrap(),
        ],
        b"",
    );
    git(
        &stock,
        &[
            "-c",
            "user.name=Reviewer",
            "-c",
            "user.email=reviewer@example.test",
            "revert",
            "--no-commit",
            "HEAD^",
        ],
        b"",
    );
    let current = repo.status().unwrap();
    let generation = current.generation.to_string();
    let revision = target.to_string();
    let args = [
        "--experimental",
        "source",
        "revert",
        &revision,
        "--expected-generation",
        &generation,
        "--request-key",
        "undo-regression",
    ];
    let receipt = success(cli(&native, &args));
    let saved = repo.status().unwrap();
    assert_ne!(saved.root, current.root);
    assert_eq!(saved.revision, current.revision);
    for path in ["README", "later"] {
        let actual = cli(&native, &["show", path]);
        assert!(actual.status.success());
        assert_eq!(actual.stdout, fs::read(stock.join(path)).unwrap());
    }
    assert_eq!(remote_tip(), shared_tip);
    assert_eq!(fs::read(native.join("README")).unwrap(), b"regression\n");
    assert_eq!(
        fs::read(native.join("later")).unwrap(),
        b"keep the later change\n"
    );
    assert!(
        !cli(&native, &["--experimental", "source", "revert", &revision])
            .status
            .success()
    );
    success(cli(&native, &["--experimental", "history", "undo"]));
    let restored = repo.status().unwrap();
    assert_eq!(
        (restored.root, restored.revision),
        (current.root, current.revision)
    );
    assert_eq!(success(cli(&native, &args)), receipt);
    let key = "local-00000000000000000000000000000001";
    let live = [
        "--experimental",
        "revert",
        &revision,
        "--author",
        author,
        "-m",
        "Revert regression",
        "--request-key",
        key,
    ];
    let applied = success(cli(&native, &live));
    assert_eq!(success(cli(&native, &live)), applied);
    let committed = repo.status().unwrap();
    assert_eq!(committed.generation, restored.generation + 1);
    assert_eq!(committed.root, saved.root);
    for path in ["README", "later"] {
        assert_eq!(
            fs::read(native.join(path)).unwrap(),
            fs::read(stock.join(path)).unwrap()
        );
    }
    let unchanged = cli(&native, &["--experimental", "source", "revert", &revision]);
    assert!(!unchanged.status.success());
    assert!(text(unchanged.stderr).contains("leave the selected source unchanged"));
    assert_eq!(repo.status().unwrap(), committed);
    assert_eq!(remote_tip(), shared_tip);
    success(cli(
        &native,
        &[
            "--experimental",
            "git",
            "fetch",
            "--upstream",
            "origin/main",
        ],
    ));
    success(cli(
        &native,
        &["--experimental", "git", "push", "--upstream", "origin/main"],
    ));
    let tip = remote_tip();
    assert_eq!(
        text(git(&remote, &["rev-parse", &format!("{tip}^1")], b"")),
        shared_tip
    );
    for path in ["README", "later"] {
        assert_eq!(
            git(&remote, &["show", &format!("{tip}:{path}")], b""),
            fs::read(stock.join(path)).unwrap()
        );
    }
    assert_eq!(
        repo.revision(target).unwrap().parents,
        [initial.revision.unwrap()]
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_update_merges_the_shared_prefix_and_replays_only_unpublished_commits() {
    let f = Fixture::with_raw_name(false);
    let dir = f._temp.path().canonicalize().unwrap();
    let native = dir.join("avc");
    let remote = f.git.canonicalize().unwrap();
    let peer = dir.join("peer");
    let next = dir.join("next");
    let avatar = "Native <native@example.test>";
    git(
        &remote,
        &["update-ref", "refs/heads/main", &f.commit.to_string()[5..]],
        b"",
    );
    success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&dir)
            .args([
                "--experimental",
                "git",
                "clone",
                remote.to_str().unwrap(),
                native.to_str().unwrap(),
                "--branch",
                "main",
            ])
            .output()
            .unwrap(),
    );
    let head = || {
        Repository::open(&native)
            .unwrap()
            .status()
            .unwrap()
            .revision
            .unwrap()
    };
    let commit = |path: &str, bytes| {
        fs::write(native.join(path), bytes).unwrap();
        success(cli(
            &native,
            &[
                "--experimental",
                "commit",
                "--author",
                avatar,
                "-m",
                path,
                path,
            ],
        ));
        head()
    };
    let shared = commit("shared", b"submitted\n".as_slice());
    let upstream = "origin/main";
    let push = |project| {
        success(cli(
            project,
            &["--experimental", "git", "push", "--upstream", upstream],
        ))
    };
    push(&native);
    let tip = || text(git(&remote, &["rev-parse", "refs/heads/main"], b""));
    let published = tip();
    let first_local = commit("local", b"unpublished\n");
    let old_tip = commit("later", b"another unpublished commit\n");
    git(
        &dir,
        &[
            "clone",
            "--branch",
            "main",
            remote.to_str().unwrap(),
            peer.to_str().unwrap(),
        ],
        b"",
    );
    fs::write(peer.join("peer"), b"colleague\n").unwrap();
    fs::write(peer.join("local"), b"overlapping addition\n").unwrap();
    git(&peer, &["add", "peer", "local"], b"");
    let peer_commit = |msg| {
        git(
            &peer,
            &[
                "-c",
                "user.name=Peer",
                "-c",
                "user.email=peer@example.test",
                "commit",
                "-m",
                msg,
            ],
            b"",
        );
        git(&peer, &["push", "origin", "main"], b"");
        tip()
    };
    peer_commit("Peer advance");
    let fetch = || {
        success(cli(
            &native,
            &["--experimental", "git", "fetch", "--upstream", upstream],
        ))
    };
    fetch();
    let update = |flags: &[&str], key| {
        cli(
            &native,
            &[
                &[
                    "--experimental",
                    "git",
                    "update",
                    "--upstream",
                    upstream,
                    "--to",
                    next.to_str().unwrap(),
                    "--request-key",
                    key,
                ][..],
                flags,
            ]
            .concat(),
        )
    };
    let rebase = ["--rebase"];
    let merge = ["--merge", "--author", avatar];
    let both = ["--merge", "--rebase", "--author", avatar];
    let mix_here = |editor: &Path, flags: &[&str], key| {
        cli(
            editor,
            &[
                [
                    "--experimental",
                    "git",
                    "update",
                    "--upstream",
                    upstream,
                    "--request-key",
                    key,
                ]
                .as_slice(),
                flags,
            ]
            .concat(),
        )
    };
    let in_place_key = "local-00000000000000000000000000000043";
    let refuses = |out: std::process::Output, reason| {
        assert!(!out.status.success());
        let stderr = text(out.stderr);
        assert!(stderr.contains(reason), "{stderr}");
    };
    let before_pull = Repository::open(&native)
        .unwrap()
        .git_upstream(&upstream.parse().unwrap())
        .unwrap()
        .unwrap();
    let conflicted_pull = cli(
        &native,
        &[
            "--experimental",
            "git",
            "pull",
            "--merge",
            "--rebase",
            "--author",
            avatar,
        ],
    );
    assert!(!conflicted_pull.status.success());
    let error = text(conflicted_pull.stderr);
    assert!(
        error.contains("would conflict when replaying") && error.contains("Fetch is recorded"),
        "{error}"
    );
    let after_pull = Repository::open(&native)
        .unwrap()
        .git_upstream(&upstream.parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(after_pull.tip.generation, before_pull.tip.generation + 1);
    assert_eq!(after_pull.tip.revision, before_pull.tip.revision);
    assert_eq!(head(), old_tip);
    assert!(!native.join("peer").exists());
    assert_eq!(fs::read(native.join("local")).unwrap(), b"unpublished\n");
    let prior = counts(&native);
    refuses(
        update(&both, "would-conflict"),
        "would conflict when replaying",
    );
    refuses(
        update(&rebase, "linked-rebase-conflict"),
        "would conflict when replaying",
    );
    refuses(
        mix_here(&native, &both, in_place_key),
        "would conflict when replaying",
    );
    assert_eq!(counts(&native), prior);
    assert!(!next.exists());
    assert!(!native.join("peer").exists());
    assert_eq!(head(), old_tip);

    git(&peer, &["rm", "local"], b"");
    let advanced = peer_commit("Remove overlap");
    fetch();
    let prior = counts(&native);
    refuses(update(&merge, "merge-only"), "not a proven fast-forward");
    assert_eq!(counts(&native), prior);
    assert!(!next.exists());
    let pinned = Repository::open(&native)
        .unwrap()
        .git_upstream(&upstream.parse().unwrap())
        .unwrap()
        .unwrap();

    // The same shared prefix can be kept without a Git merge when every
    // upstream successor is a representable linear commit. Exercise CLI
    // admission, rollback and the usable editor directory on another branch.
    let here = dir.join("here");
    Repository::add_worktree(&native, Some(old_tip), &here).unwrap();
    success(cli(&here, &["--experimental", "branch", "new", "here"]));
    fs::create_dir(here.join("editor")).unwrap();
    fs::write(here.join("editor/note"), b"keep me").unwrap();
    let linked = Repository::open(&here).unwrap();
    let before = linked.branch_context().unwrap();
    let inode = fs::metadata(&here).unwrap().ino();
    let key = "local-00000000000000000000000000000041";
    let db = rusqlite::Connection::open(native.join(".avc/store.sqlite")).unwrap();
    let counts_before = counts(&native);
    let origins = || {
        db.query_row("SELECT COUNT(*) FROM git_origins", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    let origins_before = origins();
    let update_here = |key| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(here.join("editor"))
            .args([
                "--experimental",
                "git",
                "update",
                "--rebase",
                "--upstream",
                upstream,
                "--request-key",
                key,
            ])
            .output()
            .unwrap()
    };
    db.execute_batch("CREATE TRIGGER deny_replay_plan BEFORE INSERT ON branch_switches BEGIN SELECT RAISE(ABORT, 'deny replay plan'); END").unwrap();
    refuses(
        update_here("local-00000000000000000000000000000042"),
        "deny replay plan",
    );
    assert_eq!(counts(&native), counts_before);
    assert_eq!(origins(), origins_before);
    assert_eq!(linked.branch_context().unwrap(), before);
    assert!(!here.join("peer").exists());
    db.execute_batch("DROP TRIGGER deny_replay_plan").unwrap();
    success(update_here(key));
    let Some(Receipt::Selection(receipt)) = linked.receipt(key).unwrap() else {
        panic!("missing replay receipt")
    };
    let Operation::GitRebaseHere { replay, .. } = receipt.operation else {
        panic!("wrong replay receipt")
    };
    assert_eq!(replay.base, shared);
    assert_ne!(replay.onto, pinned.tip.revision);
    assert_eq!(
        replay
            .rewrites
            .iter()
            .map(|pair| pair.before)
            .collect::<Vec<_>>(),
        [first_local, old_tip]
    );
    let upstream_revision = linked.revision(replay.onto).unwrap();
    let middle = upstream_revision.parents[0];
    assert_eq!(linked.revision(middle).unwrap().parents, [shared]);
    assert_eq!(
        linked
            .git_origin(replay.onto)
            .unwrap()
            .unwrap()
            .commit
            .to_string()[5..],
        advanced
    );
    assert_eq!(fs::read(here.join("peer")).unwrap(), b"colleague\n");
    assert_eq!(fs::read(here.join("local")).unwrap(), b"unpublished\n");
    assert_eq!(fs::read(here.join("editor/note")).unwrap(), b"keep me");
    assert_eq!(fs::metadata(&here).unwrap().ino(), inode);
    assert_eq!(head(), old_tip);

    let pull_editor = dir.join("pull-editor");
    Repository::add_worktree(&native, Some(old_tip), &pull_editor).unwrap();
    success(cli(
        &pull_editor,
        &["--experimental", "branch", "new", "pull-editor"],
    ));
    fs::write(
        pull_editor.join("shared"),
        b"unsaved-to-history editor bytes\n",
    )
    .unwrap();
    let pull_inode = fs::metadata(&pull_editor).unwrap().ino();
    let pull = |editor: &Path| {
        cli(
            editor,
            &[
                "--experimental",
                "git",
                "pull",
                "--upstream",
                upstream,
                "--rebase",
            ],
        )
    };
    let pulled = success(pull(&pull_editor));
    assert!(pulled.contains("operation=git-rebase-here"));
    let pulled_repo = Repository::open(&pull_editor).unwrap();
    let (new_state, attached) = pulled_repo.branch_context().unwrap();
    assert_eq!(attached.unwrap().as_str(), "pull-editor");
    assert_eq!(new_state.revision, linked.status().unwrap().revision);
    assert_eq!(fs::metadata(&pull_editor).unwrap().ino(), pull_inode);
    assert_eq!(
        fs::read(pull_editor.join("shared")).unwrap(),
        b"unsaved-to-history editor bytes\n"
    );
    assert_eq!(fs::read(pull_editor.join("peer")).unwrap(), b"colleague\n");
    assert_eq!(
        fs::read(pull_editor.join("later")).unwrap(),
        b"another unpublished commit\n"
    );
    assert!(success(pull(&pull_editor)).contains("already contains the fetched Git tip"));
    assert_eq!(pulled_repo.status().unwrap(), new_state);

    let pull_ff = dir.join("pull-ff");
    Repository::add_worktree(&native, Some(shared), &pull_ff).unwrap();
    success(cli(
        &pull_ff,
        &["--experimental", "branch", "new", "pull-ff"],
    ));
    assert!(success(pull(&pull_ff)).contains("operation=git-advance-here"));
    let ff = Repository::open(&pull_ff).unwrap();
    assert_eq!(ff.status().unwrap().revision, Some(replay.onto));
    assert_eq!(fs::read(pull_ff.join("peer")).unwrap(), b"colleague\n");
    assert!(success(pull(&pull_ff)).contains("already contains the fetched Git tip"));

    let mixed = dir.join("mixed-editor");
    Repository::add_worktree(&native, Some(old_tip), &mixed).unwrap();
    success(cli(
        &mixed,
        &["--experimental", "branch", "new", "mixed-editor"],
    ));
    let mixed_repo = Repository::open(&mixed).unwrap();
    let before = mixed_repo.branch_context().unwrap();
    let inode = fs::metadata(&mixed).unwrap().ino();
    fs::write(mixed.join("shared"), b"keep the editor's newer bytes").unwrap();
    fs::write(mixed.join("peer"), b"do not replace this untracked file").unwrap();
    assert!(!mix_here(&mixed, &both, in_place_key).status.success());
    assert_eq!(mixed_repo.branch_context().unwrap(), before);
    assert!(mixed_repo.receipt(in_place_key).unwrap().is_none());
    assert_eq!(
        fs::read(mixed.join("peer")).unwrap(),
        b"do not replace this untracked file"
    );
    fs::remove_file(mixed.join("peer")).unwrap();
    let mixed_result = success(mix_here(&mixed, &both, in_place_key));
    assert!(mixed_result.contains("Integrated the fetched Git snapshot"));
    let Some(Receipt::Selection(in_place)) = mixed_repo.receipt(in_place_key).unwrap() else {
        panic!("missing same-folder receipt")
    };
    let Operation::GitRebaseHere {
        merge_parent: Some(incoming),
        replay: mixed_replay,
        ..
    } = &in_place.operation
    else {
        panic!("wrong same-folder receipt");
    };
    assert_eq!(*incoming, pinned.tip.revision);
    assert_eq!(mixed_replay.base, shared);
    assert_eq!(
        mixed_repo.revision(mixed_replay.onto).unwrap().parents,
        [shared, *incoming]
    );
    assert_eq!(
        mixed_repo.revision(mixed_replay.onto).unwrap().root,
        mixed_repo.revision(*incoming).unwrap().root
    );
    assert_eq!(
        mixed_replay
            .rewrites
            .iter()
            .map(|step| step.before)
            .collect::<Vec<_>>(),
        [first_local, old_tip]
    );
    for step in &mixed_replay.rewrites {
        assert_eq!(
            mixed_repo.revision(step.before).unwrap().change,
            mixed_repo.revision(step.after).unwrap().change
        );
    }
    assert_eq!(fs::metadata(&mixed).unwrap().ino(), inode);
    assert_eq!(
        fs::read(mixed.join("shared")).unwrap(),
        b"keep the editor's newer bytes"
    );
    assert_eq!(fs::read(mixed.join("peer")).unwrap(), b"colleague\n");
    assert_eq!(fs::read(mixed.join("local")).unwrap(), b"unpublished\n");
    assert_eq!(
        mixed_repo.branch_context().unwrap(),
        (in_place.after, before.1)
    );
    assert_eq!(tip(), advanced);

    fs::write(native.join("local"), b"uncommitted after capture\n").unwrap();
    let receipt = success(update(&both, "integrate"));
    let repo = Repository::open(&next).unwrap();
    let (arrived, branch) = repo.branch_context().unwrap();
    assert_eq!(branch.unwrap().as_str(), "main");
    let result = arrived.revision.unwrap();
    let mut cursor = result;
    for previous in [old_tip, first_local] {
        let after = repo.revision(cursor).unwrap();
        let before = repo.revision(previous).unwrap();
        assert_eq!(
            (after.change, after.author, after.message, after.time_ns),
            (before.change, before.author, before.message, before.time_ns)
        );
        cursor = after.parents[0];
    }
    assert_eq!(
        repo.revision(cursor).unwrap().parents,
        [shared, pinned.tip.revision]
    );
    assert!(receipt.lines().any(|line| line == format!("Merge: {cursor} parents={shared} {}", pinned.tip.revision)));
    assert_eq!(head(), old_tip);
    assert!(
        Repository::open(&native)
            .unwrap()
            .branch_context()
            .unwrap()
            .1
            .is_none()
    );
    assert_eq!(tip(), advanced);
    for (file, bytes) in [
        ("peer", b"colleague\n".as_slice()),
        ("local", b"unpublished\n"),
        ("shared", b"submitted\n"),
        ("later", b"another unpublished commit\n"),
    ] {
        assert_eq!(fs::read(next.join(file)).unwrap(), bytes);
    }
    assert_eq!(
        fs::read(native.join("local")).unwrap(),
        b"uncommitted after capture\n"
    );
    let parked_remote = remote.with_extension("parked");
    let parked_output = next.with_extension("parked");
    fs::rename(&remote, &parked_remote).unwrap();
    fs::rename(&next, &parked_output).unwrap();
    assert_eq!(success(update(&both, "integrate")), receipt);
    refuses(update(&merge, "integrate"), "request key reused");
    assert_eq!(success(mix_here(&mixed, &both, in_place_key)), mixed_result);
    refuses(
        mix_here(&mixed, &rebase, in_place_key),
        "request key reused",
    );
    refuses(mix_here(&mixed, &merge, in_place_key), "request key reused");
    refuses(
        mix_here(
            &mixed,
            &[
                "--merge",
                "--rebase",
                "--author",
                avatar,
                "-m",
                "other intent",
            ],
            in_place_key,
        ),
        "request key reused",
    );
    fs::rename(&parked_remote, &remote).unwrap();
    fs::rename(&parked_output, &next).unwrap();
    push(&mixed);
    git(&remote, &["fsck", "--strict"], b"");
    let result_oid = tip();
    assert_eq!(
        text(git(
            &remote,
            &["rev-parse", &format!("{result_oid}~2^1")],
            b""
        )),
        published
    );
    assert_eq!(
        text(git(
            &remote,
            &["rev-parse", &format!("{result_oid}~2^2")],
            b""
        )),
        advanced
    );
    git(&peer, &["pull", "--ff-only"], b"");
    assert_eq!(fs::read(peer.join("local")).unwrap(), b"unpublished\n");
    assert_eq!(
        fs::read(peer.join("later")).unwrap(),
        b"another unpublished commit\n"
    );

    // A valid private scope checksum and correct endpoint pair are not enough:
    // cutting out the first rewrite breaks both exact native parent chains.
    let db = rusqlite::Connection::open(native.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("DROP TRIGGER git_branch_updates_no_update")
        .unwrap();
    let mut forged: Vec<u8> = db
        .query_row(
            "SELECT replay_scope FROM git_branch_updates WHERE departure = 'integrate'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let digest = forged.len() - 32;
    forged.truncate(digest);
    forged.drain(78..144);
    forged[74..78].copy_from_slice(&1_u32.to_le_bytes());
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"AVC-RESTACK-SCOPE\0v1\0");
    hasher.update(&forged);
    forged.extend_from_slice(hasher.finalize().as_bytes());
    assert_eq!(
        db.execute(
            "UPDATE git_branch_updates SET replay_scope = ?1 WHERE departure = 'integrate'",
            [forged]
        )
        .unwrap(),
        1
    );
    refuses(
        update(&both, "integrate"),
        "replay lineage does not match its receipt",
    );
}
