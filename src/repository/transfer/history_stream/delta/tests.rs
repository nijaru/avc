use super::*;
use crate::git::{GitHttpsOptions, GitUpstream};
use std::process::{Command, Stdio};

fn edit(repo: &mut Repository, at: &Path, file: &str, bytes: &[u8], key: &str) -> Id {
    fs::write(at.join(file), bytes).unwrap();
    let scope = CaptureScope::recursive(at, vec![vec![file.as_bytes().to_vec()]]).unwrap();
    let selected = repo
        .capture(
            &scope,
            repo.status().unwrap().generation,
            &format!("capture-{key}"),
        )
        .unwrap();
    repo.commit(
        "Ada <ada@example.test>",
        key,
        selected.after.generation,
        key,
    )
    .unwrap()
    .after
    .revision
    .unwrap()
}

fn bytes(repo: &Repository, base: Id, revision: Id) -> Vec<u8> {
    let target = Export::authored(repo, revision).unwrap();
    let base = target.delta_base(repo, base).unwrap().unwrap();
    let mut bytes = Vec::new();
    target.write_delta(repo, &mut bytes, base).unwrap();
    bytes
}

fn check_checkpoint_sizes(repo: &Repository, tip: Id, ancestors: &[Id], format: Format) {
    let target = || Export::authored_as(repo, tip, format).unwrap();
    let encode = |history: Export| {
        let mut bytes = Vec::new();
        history.write(repo, &mut bytes).unwrap();
        bytes
    };
    let mut choices = vec![(tip, encode(target()), Vec::new())];
    for &ancestor in ancestors {
        let export = target().into_ancestor(repo, ancestor).unwrap().unwrap();
        let mut delta = Vec::new();
        let base = target().delta_base(repo, ancestor).unwrap().unwrap();
        target().write_delta(repo, &mut delta, base).unwrap();
        choices.push((ancestor, encode(export), delta));
    }
    let caps: BTreeSet<_> = choices
        .iter()
        .flat_map(|(_, archive, delta)| {
            let required = archive.len().max(delta.len()) as u64;
            [required - 1, required]
        })
        .collect();
    let mut saw_split = false;
    for cap in caps {
        let expected = choices
            .iter()
            .find(|(_, archive, delta)| archive.len().max(delta.len()) as u64 <= cap);
        let planned = target().fit_checkpoint(repo, cap).unwrap();
        assert_eq!(
            planned.as_ref().and_then(|p| p.revision),
            expected.map(|x| x.0),
            "cap {cap}"
        );
        if let (Some(planned), Some((revision, archive, _))) = (planned, expected) {
            saw_split |= *revision != tip;
            assert_eq!(encode(planned), *archive);
        }
    }
    assert!(saw_split, "fixture must exercise an eligible split");
}

#[test]
fn automatic_checkpoint_sizes_count_shared_objects_once() {
    let project = tempfile::tempdir().unwrap();
    let source = project.path().canonicalize().unwrap();
    let mut repo = Repository::init(&source).unwrap();
    let first = edit(&mut repo, &source, "file", &[0xa1; 4096], "first");
    let second = edit(&mut repo, &source, "copy", &[0xa1; 4096], "second");
    let third = edit(&mut repo, &source, "file", &[0xa3; 4096], "third");
    check_checkpoint_sizes(&repo, third, &[first, second], Format::History);
    #[cfg(feature = "experimental-large-blobs")]
    check_checkpoint_sizes(&repo, third, &[first, second], Format::LargeHistory);
}

fn parse(bytes: &[u8], base: Id, revision: Id) -> Result<Delta> {
    let mut file = tempfile::tempfile()?;
    file.write_all(bytes)?;
    Delta::read(file, base, revision, Format::History)
}

#[cfg(feature = "experimental-large-blobs")]
#[test]
fn history_delta_profiles_cannot_be_interchanged() {
    let project = tempfile::tempdir().unwrap();
    let source = project.path().canonicalize().unwrap();
    let mut repo = Repository::init(&source).unwrap();
    let base = edit(&mut repo, &source, "file", b"before", "base");
    let tip = edit(&mut repo, &source, "file", b"after", "tip");
    let target = Export::authored_as(&repo, tip, Format::LargeHistory).unwrap();
    let basis = target.delta_base(&repo, base).unwrap().unwrap();
    let mut large = Vec::new();
    target.write_delta(&repo, &mut large, basis).unwrap();
    assert_eq!(&large[..8], b"AVCDLT02");
    assert_eq!(&large[large.len() - 40..large.len() - 32], b"AVCDEND2");
    assert!(parse(&large, base, tip).is_err());
    let legacy = bytes(&repo, base, tip);
    let read = |data: &[u8]| {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(data).unwrap();
        Delta::read(file, base, tip, Format::LargeHistory)
    };
    assert!(read(&legacy).is_err());
    assert!(read(&large).is_ok());
}

#[test]
fn delta_is_exact_and_publishes_objects_with_the_lease() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().canonicalize().unwrap().join("source");
    let dest = source.with_file_name("receiver");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&dest).unwrap();
    let mut sender = Repository::init(&source).unwrap();
    let mut receiver = Repository::init(&dest).unwrap();
    let name = "incoming/main".parse().unwrap();
    let retained = vec![b'r'; 256 * 1024];
    let base = edit(&mut sender, &source, "file", &retained, "base");
    let before = Repository::push_native(&source, &dest, &name, base, None, "seed")
        .unwrap()
        .after;
    let revision = edit(&mut sender, &source, "new", b"new source", "tip");
    let wire = bytes(&sender, base, revision);
    assert!(wire.len() < 2048, "retained blob must not be in the pack");
    assert!(parse(&wire[..wire.len() - 1], base, revision).is_err());
    assert!(parse(&[&wire[..], &[0]].concat(), base, revision).is_err());
    let mut damaged = wire.clone();
    *damaged.last_mut().unwrap() ^= 1;
    assert!(parse(&damaged, base, revision).is_err());
    assert!(parse(&wire, revision, base).is_err());

    let mut duplicate = parse(&wire, base, revision).unwrap();
    duplicate.index.insert(base, (0, 0));
    assert!(
        duplicate
            .receive(&mut receiver, &name, Some(before), "duplicate")
            .unwrap_err()
            .to_string()
            .contains("repeats an object from the base")
    );

    // Denying the journal row rolls back every new object, not just the ref.
    receiver.connection.execute_batch("CREATE TEMP TRIGGER deny_delta BEFORE INSERT ON operations WHEN NEW.request_key = 'apply' BEGIN SELECT RAISE(ABORT, 'denied delta journal'); END;").unwrap();
    let admit = |receiver: &mut Repository| {
        parse(&wire, base, revision)
            .unwrap()
            .receive(receiver, &name, Some(before), "apply")
    };
    assert!(
        admit(&mut receiver)
            .unwrap_err()
            .to_string()
            .contains("denied delta journal")
    );
    assert!(receiver.revision(revision).is_err());
    assert!(receiver.receipt("apply").unwrap().is_none());
    assert_eq!(receiver.reference(&name).unwrap(), Some(before));
    receiver
        .connection
        .execute_batch("DROP TRIGGER deny_delta")
        .unwrap();

    let blob = Id::hash(crate::BLOB_KIND, b"new source").unwrap();
    receiver
        .connection
        .execute(
            "INSERT INTO objects VALUES (?1, 10, ?2)",
            params![blob.to_bytes().unwrap().as_slice(), b"new source"],
        )
        .unwrap();
    let mut omitted = parse(&wire, base, revision).unwrap();
    omitted.index.remove(&blob).unwrap();
    assert!(
        matches!(omitted.receive(&mut receiver, &name, Some(before), "omitted"), Err(Error::MissingObject(id)) if id == blob)
    );
    assert!(receiver.receipt("omitted").unwrap().is_none());

    let done = admit(&mut receiver).unwrap();
    assert_eq!(
        (done.after.revision, done.after.generation),
        (revision, before.generation + 1)
    );
    assert_eq!(admit(&mut receiver).unwrap(), done);
    assert_eq!(receiver.status().unwrap().revision, None);
}

#[test]
fn publication_delta_validates_retained_history_and_commits_its_outcome_atomically() {
    use crate::repository::transfer::publication::{Outcome, Publication};

    let root = tempfile::tempdir().unwrap();
    let source = root.path().canonicalize().unwrap().join("sender");
    let dest = source.with_file_name("receiver");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&dest).unwrap();
    let mut sender = Repository::init(&source).unwrap();
    let mut holder = Repository::init(&dest).unwrap();
    let name = "main".parse().unwrap();
    let base = edit(&mut sender, &source, "file", b"retained", "base");
    let before = Repository::push_native(&source, &dest, &name, base, None, "seed")
        .unwrap()
        .after;
    let revision = edit(&mut sender, &source, "file", b"new tip", "next");
    let wire = bytes(&sender, base, revision);
    let mut request = Publication {
        principal: &[2; 32],
        key: "advance",
        name: &name,
        revision,
        expected: Some(before),
    };
    let publish = |holder: &mut Repository, request: &Publication<'_>, bytes: &[u8]| {
        let mut file = tempfile::tempfile()?;
        file.write_all(bytes)?;
        holder.receive_publication_delta(file, request, Format::History)
    };
    let status = |holder: &Repository, request: &Publication<'_>| {
        holder
            .publication_status(request.principal, request.key)
            .unwrap()
    };
    holder.connection.execute_batch("CREATE TEMP TRIGGER deny_result BEFORE INSERT ON native_publications BEGIN SELECT RAISE(ABORT, 'denied delta outcome'); END;").unwrap();
    assert!(
        publish(&mut holder, &request, &wire)
            .unwrap_err()
            .to_string()
            .contains("denied delta outcome")
    );
    assert!(holder.revision(revision).is_err());
    assert_eq!(holder.reference(&name).unwrap(), Some(before));
    assert_eq!(status(&holder, &request), None);
    holder
        .connection
        .execute_batch("DROP TRIGGER deny_result")
        .unwrap();
    let result = publish(&mut holder, &request, &wire).unwrap();
    assert!(matches!(&result, Outcome::Published(r) if r.after.revision == revision));
    assert_eq!(status(&holder, &request), Some(result));
    assert!(publish(&mut holder, &request, &wire[..wire.len() - 1]).is_err());

    // A stale request for a different child installs nothing.
    let second = edit(&mut sender, &source, "file", b"other tip", "other");
    let other = bytes(&sender, base, second);
    request.revision = second;
    request.key = "stale";
    let current = holder.reference(&name).unwrap();
    assert!(matches!(
        publish(&mut holder, &request, &other).unwrap(),
        Outcome::Stale { observed: RefState::Live(observed), .. } if Some(observed) == current
    ));
    assert!(holder.revision(second).is_err());

    // The verified base is required, even for a stale request: neither a
    // clean wire envelope nor the current tip repairs a damaged base.
    holder
        .connection
        .execute_batch("DROP TRIGGER objects_no_delete")
        .unwrap();
    let blob = Id::hash(crate::BLOB_KIND, b"retained").unwrap();
    holder
        .connection
        .execute(
            "DELETE FROM objects WHERE id = ?1",
            [blob.to_bytes().unwrap().as_slice()],
        )
        .unwrap();
    request.key = "damaged";
    assert!(
        matches!(publish(&mut holder, &request, &other), Err(Error::MissingObject(id)) if id == blob)
    );
    assert_eq!(status(&holder, &request), None);
    assert_eq!(holder.reference(&name).unwrap(), current);
}

#[test]
fn the_known_base_can_be_the_second_owning_parent() {
    let root = tempfile::tempdir().unwrap();
    let left = root.path().canonicalize().unwrap().join("left");
    let right = left.with_file_name("right");
    fs::create_dir(&left).unwrap();
    let mut parent = Repository::init(&left).unwrap();
    let main = "main".parse().unwrap();
    let shared = edit(&mut parent, &left, "file", b"shared", "shared");
    parent.set_reference(&main, shared, 0, "offer").unwrap();
    let selection = parent.status().unwrap();
    parent
        .change_branch(
            BranchAction::New,
            &"left".parse().unwrap(),
            selection.generation,
            "left-branch",
        )
        .unwrap();
    Repository::clone_native(&left, &main, Some(shared), &right).unwrap();
    let first = edit(&mut parent, &left, "left", b"left", "first");
    let mut child = Repository::open(&right).unwrap();
    let second = edit(&mut child, &right, "right", b"right", "second");
    Repository::push_native(
        &right,
        &left,
        &"from-right".parse().unwrap(),
        second,
        None,
        "offer-right",
    )
    .unwrap();
    assert!(
        Export::authored(&parent, first)
            .unwrap()
            .delta_base(&parent, second)
            .unwrap()
            .is_none()
    );
    let merged = Repository::merge_branch_here(
        &left,
        second,
        "Ada",
        "merge right",
        "local-00000000000000000000000000000001",
    )
    .unwrap()
    .unwrap()
    .after
    .revision
    .unwrap();
    let delta = bytes(&parent, second, merged);
    let pack = parse(&delta, second, merged).unwrap();
    assert!(pack.index.contains_key(&first));
    assert!(!pack.index.contains_key(&second));
    pack.receive(&mut child, &"merged".parse().unwrap(), None, "admit-merge")
        .unwrap();
    assert_eq!(child.revision(merged).unwrap().parents, [first, second]);
    drop(child);
    Repository::advance_branch_here(&right, merged, "local-00000000000000000000000000000002")
        .unwrap();
    for name in ["left", "right"] {
        assert_eq!(fs::read(right.join(name)).unwrap(), name.as_bytes());
    }
}

fn git(path: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut command = Command::new("git")
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    command.stdin.take().unwrap().write_all(input).unwrap();
    let out = command.wait_with_output().unwrap();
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

#[test]
fn git_continuation_delta_owns_exact_projected_parent_and_exits_offline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let origin = root.join("origin.git");
    let sender = root.join("sender");
    let receiver = root.join("receiver");
    let damaged = root.join("damaged");
    git(
        &root,
        &["init", "--object-format=sha1", "--bare", "origin.git"],
        b"",
    );
    let tree = |bytes: &[u8]| {
        let blob = text(git(&origin, &["hash-object", "-w", "--stdin"], bytes));
        text(git(
            &origin,
            &["mktree"],
            format!("100644 blob {blob}\tfile\n").as_bytes(),
        ))
    };
    let raw = |tree: &str, parent: Option<&str>, message| {
        let parent = parent.map_or_else(String::new, |p| format!("parent {p}\n"));
        format!("tree {tree}\n{parent}author Peer <peer@example.test> 1700000000 -0230\ncommitter Peer <peer@example.test> 1700000001 +1200\n\n{message}").into_bytes()
    };
    let store_commit = |raw: &[u8]| {
        text(git(
            &origin,
            &["hash-object", "-w", "-t", "commit", "--stdin"],
            raw,
        ))
    };
    let initial = store_commit(&raw(&tree(&[b'i'; 4096]), None, "anchor"));
    git(&origin, &["update-ref", "refs/heads/main", &initial], b"");
    let upstream = GitUpstream::new(origin.to_str().unwrap(), "refs/heads/main").unwrap();
    let https = GitHttpsOptions::default();
    let anchor = Repository::clone_git(&upstream, Some(initial.parse().unwrap()), &https, &sender)
        .unwrap()
        .0
        .revision
        .unwrap();
    let mut source = Repository::open(&sender).unwrap();
    let base = edit(&mut source, &sender, "file", &[b'n'; 4096], "native");
    let name = "main".parse().unwrap();
    let base_pin = source
        .set_reference(&name, base, 0, "publish-native")
        .unwrap()
        .after;
    for dest in [&receiver, &damaged] {
        Repository::clone_native(&sender, &name, Some(base), dest).unwrap();
    }
    let parent = source.export_git(&origin, base).unwrap().to_string();
    let parent = parent.strip_prefix("sha1:").unwrap();
    let raw_peer = raw(
        &tree(b"git follow-up\n"),
        Some(parent),
        "exact peer bytes without newline λ",
    );
    let oid_peer = store_commit(&raw_peer);
    git(
        &origin,
        &["update-ref", "refs/heads/main", &oid_peer, &initial],
        b"",
    );
    let tracked = "origin/main".parse().unwrap();
    source
        .refresh_git(&tracked, 1, oid_peer.parse().unwrap(), "observe-git")
        .unwrap();
    let revision = Repository::advance_git_here(
        &sender,
        &tracked,
        "local-0000000000000000000000000000000a",
        &https,
    )
    .unwrap()
    .after
    .revision
    .unwrap();
    source
        .set_reference(&name, revision, base_pin.generation, "publish-git")
        .unwrap();
    let wire = bytes(&source, base, revision);
    check_checkpoint_sizes(&source, revision, &[anchor, base], Format::History);
    #[cfg(feature = "experimental-large-blobs")]
    check_checkpoint_sizes(&source, revision, &[anchor, base], Format::LargeHistory);

    let mut broken = Repository::open(&damaged).unwrap();
    broken
        .connection
        .execute_batch(
            "DROP TRIGGER git_origins_no_update; UPDATE git_origins SET checksum = zeroblob(32);",
        )
        .unwrap();
    assert!(
        parse(&wire, base, revision)
            .unwrap()
            .receive(&mut broken, &name, None, "broken-origin")
            .is_err()
    );
    assert!(broken.reference(&name).unwrap().is_none());
    assert!(broken.revision(revision).is_err());
    drop(broken);

    let mut dest = Repository::open(&receiver).unwrap();
    assert_eq!(
        parse(&wire, base, revision)
            .unwrap()
            .receive(&mut dest, &name, None, "receive-git")
            .unwrap()
            .after
            .revision,
        revision
    );
    assert_eq!(
        dest.git_origin(anchor).unwrap(),
        source.git_origin(anchor).unwrap()
    );
    assert_eq!(
        dest.git_origin(revision).unwrap().unwrap().raw_commit,
        raw_peer
    );
    assert_eq!(dest.revision(revision).unwrap().parents, [base]);
    drop(source);
    fs::remove_dir_all(sender).unwrap();
    fs::remove_dir_all(origin).unwrap();
    Repository::advance_branch_here(
        &receiver,
        revision,
        "local-0000000000000000000000000000000b",
    )
    .unwrap();
    assert_eq!(fs::read(receiver.join("file")).unwrap(), b"git follow-up\n");
    git(
        &root,
        &["init", "--object-format=sha1", "--bare", "exit.git"],
        b"",
    );
    let exit = root.join("exit.git");
    let exit_oid = dest.export_git(&exit, revision).unwrap();
    assert_eq!(exit_oid, oid_peer.parse::<GitOid>().unwrap());
    assert_eq!(
        git(&exit, &["cat-file", "commit", &oid_peer], b""),
        raw_peer
    );
    assert_eq!(
        git(&exit, &["show", &format!("{oid_peer}:file")], b""),
        b"git follow-up\n"
    );
    git(&exit, &["fsck", "--strict", &oid_peer], b"");
}
