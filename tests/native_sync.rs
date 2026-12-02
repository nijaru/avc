#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{
    Entry, Id,
    repository::{RefOperation, Repository},
};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn avc(path: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_avc"))
        .current_dir(path)
        .env("PATH", "")
        .args(args)
        .output()
        .unwrap()
}

fn ok(path: &Path, args: &[&str]) -> String {
    let result = avc(path, args);
    assert!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

fn refuse(path: &Path, args: &[&str], detail: &str) {
    let result = avc(path, args);
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        !result.status.success() && error.contains(detail),
        "{args:?}: {error}"
    );
}

fn commit(path: &Path, content: &str) -> Id {
    commit_file(path, "a", content)
}

fn commit_file(path: &Path, file: &str, content: &str) -> Id {
    fs::write(path.join(file), content).unwrap();
    let message = content.replace('\0', "\\0");
    ok(
        path,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            &message,
            file,
        ],
    );
    Repository::open(path)
        .unwrap()
        .status()
        .unwrap()
        .revision
        .unwrap()
}

#[test]
fn independent_native_clone_push_fetch_and_advance_use_no_git() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    let editor = root.join("editor");
    let colleague = root.join("colleague");
    let main = "main".parse().unwrap();
    fs::create_dir(&holder).unwrap();
    fs::create_dir(&editor).unwrap();
    for path in [&holder, &editor] {
        ok(path, &["--experimental", "init"]);
    }
    let holder_repo = Repository::open(&holder).unwrap();
    let untouched = holder_repo.status().unwrap();
    let a = commit(&editor, "first version");
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    let a_id = a.to_string();
    let create = [
        "--experimental",
        "push",
        "../holder",
        "--revision",
        &a_id,
        "--expect",
        "absent",
        "--request-key",
        "publish-first",
    ];
    assert!(ok(&editor, &create).contains("operation=sync-history"));
    assert!(ok(&editor, &create).contains("generation=1"));
    let lease_a = holder_repo.reference(&main).unwrap().unwrap();
    assert_eq!(lease_a.revision, a);
    ok(
        &root,
        &[
            "--experimental",
            "clone",
            "holder",
            "colleague",
            "--revision",
            &a_id,
        ],
    );
    assert_eq!(fs::read(colleague.join("a")).unwrap(), b"first version");
    let peer_repo = Repository::open(&colleague).unwrap();
    assert_eq!(
        peer_repo.branch_context().unwrap().1,
        Some("main".parse().unwrap())
    );
    assert!(peer_repo.reference(&main).unwrap().is_none());
    assert!(peer_repo.receipt("publish-first").unwrap().is_none());
    fs::write(colleague.join("notes"), b"keep these local notes").unwrap();
    let b = commit(&editor, "second version");
    let b_id = b.to_string();
    let lease_arg = format!("1:{a}");
    let push_b = [
        "--experimental",
        "push",
        "../holder",
        "--revision",
        &b_id,
        "--expect",
        &lease_arg,
        "--request-key",
        "publish-second",
    ];
    ok(&editor, &push_b);
    let b_observed = holder_repo.reference(&main).unwrap().unwrap();
    assert_eq!((b_observed.revision, b_observed.generation), (b, 2));
    assert!(ok(&editor, &create).contains("generation=1"));
    assert_eq!(holder_repo.reference(&main).unwrap(), Some(b_observed));
    assert_eq!(holder_repo.status().unwrap(), untouched);
    assert!(!holder.join("a").exists());
    assert_eq!(peer_repo.status().unwrap().revision, Some(a));

    // Another publisher built on the same old tip. Both exact CAS and the
    // history check on a freshly observed lease must refuse its side branch.
    let c = commit(&colleague, "independent version");
    let c_id = c.to_string();
    refuse(
        &colleague,
        &[
            "--experimental",
            "push",
            "../holder",
            "--revision",
            &c_id,
            "--expect",
            &lease_arg,
            "--request-key",
            "publish-side",
        ],
        "stale",
    );
    refuse(
        &colleague,
        &["--experimental", "push", "../holder"],
        "not a fast-forward",
    );
    assert!(holder_repo.revision(c).is_err());
    assert!(holder_repo.receipt("publish-side").unwrap().is_none());
    assert_eq!(holder_repo.reference(&main).unwrap(), Some(b_observed));

    let fresh = root.join("fresh");
    ok(&root, &["--experimental", "clone", "holder", "fresh"]);
    let fresh_repo = Repository::open(&fresh).unwrap();
    let incoming = "incoming/main".parse().unwrap();
    let unchanged = fresh_repo.status().unwrap();
    assert!(fresh_repo.reference(&incoming).unwrap().is_none());
    assert!(ok(&fresh, &["--experimental", "pull", "../holder"]).contains("already contains"));
    let first_pull = fresh_repo.reference(&incoming).unwrap().unwrap();
    assert_eq!((first_pull.revision, first_pull.generation), (b, 1));
    assert_eq!(fresh_repo.status().unwrap(), unchanged);
    assert_eq!(fs::read(fresh.join("a")).unwrap(), b"second version");

    let d = commit(&editor, "third version");
    let d_id = d.to_string();
    ok(&editor, &["--experimental", "push", "../holder"]);
    fs::write(fresh.join("notes"), b"keep these local notes").unwrap();
    ok(
        &fresh,
        &[
            "--experimental",
            "fetch",
            "../holder",
            "--into",
            "incoming/main",
        ],
    );
    assert_eq!(fresh_repo.status().unwrap().revision, Some(b));
    let fetched = fresh_repo.reference(&incoming).unwrap().unwrap();
    assert_eq!((fetched.revision, fetched.generation), (d, 2));
    assert_eq!(fs::read(fresh.join("a")).unwrap(), b"second version");
    ok(&fresh, &["--experimental", "branch", "advance", &d_id]);
    assert_eq!(fs::read(fresh.join("a")).unwrap(), b"third version");
    assert_eq!(
        fs::read(fresh.join("notes")).unwrap(),
        b"keep these local notes"
    );
    assert_eq!(fresh_repo.branch_context().unwrap().0.revision, Some(d));
    assert_eq!(holder_repo.status().unwrap(), untouched);
    assert!(matches!(holder_repo.receipt("publish-second").unwrap(),
        Some(avc::repository::Receipt::Ref(receipt)) if receipt.operation == (RefOperation::SyncHistory { revision: b })));

    // Pull leaves an inspected incoming ref even when local history diverged.
    refuse(
        &colleague,
        &["--experimental", "pull", "../holder"],
        "not a fast-forward",
    );
    assert_eq!(peer_repo.status().unwrap().revision, Some(c));
    assert_eq!(
        fs::read(colleague.join("a")).unwrap(),
        b"independent version"
    );
    assert_eq!(peer_repo.reference(&incoming).unwrap().unwrap().revision, d);
    let unchanged = peer_repo.status().unwrap();
    let merge_key = "local-00000000000000000000000000000023";
    refuse(
        &colleague,
        &[
            "--experimental",
            "merge",
            &d_id,
            "--author",
            "Ada",
            "-m",
            "Conflict",
            "--request-key",
            merge_key,
        ],
        "merge has unresolved conflicts",
    );
    assert_eq!(peer_repo.status().unwrap(), unchanged);
    assert_eq!(
        fs::read(colleague.join("a")).unwrap(),
        b"independent version"
    );
    assert!(peer_repo.receipt(merge_key).unwrap().is_none());
    assert!(Repository::pending_switch(&colleague).unwrap().is_none());
    assert!(
        !colleague
            .join(".avc")
            .join(format!("switch-{merge_key}"))
            .exists()
    );

    let e = commit(&editor, "fourth version");
    ok(&editor, &["--experimental", "push", "../holder"]);
    assert!(
        ok(&fresh, &["--experimental", "pull", "../holder"]).contains("operation=branch-advance")
    );
    assert_eq!(fresh_repo.status().unwrap().revision, Some(e));
    assert_eq!(fs::read(fresh.join("a")).unwrap(), b"fourth version");
    assert_eq!(
        fs::read(fresh.join("notes")).unwrap(),
        b"keep these local notes"
    );
    let ahead = commit(&fresh, "local ahead");
    assert!(ok(&fresh, &["--experimental", "pull", "../holder"]).contains("already contains"));
    assert_eq!(fresh_repo.status().unwrap().revision, Some(ahead));
    assert_eq!(fs::read(fresh.join("a")).unwrap(), b"local ahead");

    ok(&fresh, &["--experimental", "worktree", "add", "../linked"]);
    refuse(
        &fresh,
        &["--experimental", "push", "../linked"],
        "requires independent stores",
    );
    refuse(
        &root,
        &["--experimental", "clone", "holder", "fresh"],
        "exists",
    );
    refuse(
        &root,
        &[
            "--experimental",
            "clone",
            "holder",
            "wrong-tip",
            "--revision",
            &a_id,
        ],
        "does not match",
    );
    assert!(!root.join("wrong-tip").exists());
}

#[test]
fn resolve_and_publish_a_conflicted_native_merge_without_git() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    let editor = root.join("editor");
    let colleague = root.join("colleague");
    for path in [&holder, &editor] {
        fs::create_dir(path).unwrap();
        ok(path, &["--experimental", "init"]);
    }
    let base = commit(&editor, "base");
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    ok(&editor, &["--experimental", "push", "../holder"]);
    ok(&root, &["--experimental", "clone", "holder", "colleague"]);
    let local = commit(&colleague, "local");
    let incoming = commit(&editor, "incoming");
    ok(&editor, &["--experimental", "push", "../holder"]);
    ok(
        &colleague,
        &[
            "--experimental",
            "fetch",
            "../holder",
            "--into",
            "incoming/main",
        ],
    );
    let revision = incoming.to_string();
    let draft = "local-00000000000000000000000000000101";
    let cancelled = "local-00000000000000000000000000000102";
    let second = "local-00000000000000000000000000000103";
    let finished = "local-00000000000000000000000000000104";
    let actor = &colleague;
    let repo = Repository::open(actor).unwrap();
    let start = repo.status().unwrap();
    let prepare = |key| {
        ok(
            actor,
            &[
                "--experimental",
                "merge",
                "--prepare",
                &revision,
                "--request-key",
                key,
            ],
        )
    };
    let finish = [
        "--experimental",
        "merge",
        "--finish",
        second,
        "--request-key",
        finished,
        "--author",
        "Ada",
        "-m",
        "Resolve both",
    ];
    assert!(prepare(draft).contains(&format!("base={base}")));
    let first_saved = repo.status().unwrap();
    assert_eq!(first_saved.revision, Some(local));
    assert_ne!(first_saved.root, start.root);
    prepare(draft);
    assert_eq!(repo.status().unwrap(), first_saved);
    assert!(ok(actor, &["status"]).contains(draft));
    assert_eq!(fs::read(actor.join("a")).unwrap(), b"local");
    refuse(
        actor,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "No",
            "--saved",
        ],
        "merge is active",
    );
    refuse(
        actor,
        &["--experimental", "branch", "detach"],
        "merge is active",
    );
    let cancel = [
        "--experimental",
        "merge",
        "--cancel",
        draft,
        "--request-key",
        cancelled,
    ];
    ok(actor, &cancel);
    ok(actor, &cancel);
    assert_eq!(repo.status().unwrap().root, start.root);
    assert!(Repository::pending_merge(actor).unwrap().is_none());
    assert_eq!(fs::read(actor.join("a")).unwrap(), b"local");

    prepare(second);
    let (selected, engine) = repo.load().unwrap();
    refuse(actor, &cancel[..4], "not the active merge preparation");
    refuse(actor, &finish, "still has unresolved conflicts");
    assert!(repo.receipt(finished).unwrap().is_none());
    assert!(Repository::pending_switch(actor).unwrap().is_none());
    let Entry::Conflict(conflict) = engine.read(selected.root, &[b"a".to_vec()]).unwrap() else {
        panic!("expected a saved conflict");
    };
    fs::write(root.join("resolution"), b"combined resolution").unwrap();
    ok(
        actor,
        &[
            "--experimental",
            "source",
            "resolve",
            "a",
            "--expect",
            &conflict.to_string(),
            "--file",
            "../resolution",
        ],
    );
    let resolved = repo.status().unwrap();
    assert_eq!(fs::read(actor.join("a")).unwrap(), b"local");
    fs::write(actor.join("a"), b"unrelated live edit on a").unwrap();
    refuse(actor, &finish, "file size differs");
    assert_eq!(repo.status().unwrap(), resolved);
    assert_eq!(
        fs::read(actor.join("a")).unwrap(),
        b"unrelated live edit on a"
    );
    assert!(Repository::pending_switch(actor).unwrap().is_none());
    fs::write(actor.join("a"), b"local").unwrap();
    fs::write(actor.join("notes"), b"keep").unwrap();
    assert!(ok(actor, &finish).contains(&format!("preparation={second}")));
    let merged = repo.status().unwrap();
    assert_eq!(merged.root, resolved.root);
    assert_eq!(
        repo.revision(merged.revision.unwrap()).unwrap().parents,
        [local, incoming]
    );
    assert_eq!(fs::read(actor.join("a")).unwrap(), b"combined resolution");
    assert_eq!(fs::read(actor.join("notes")).unwrap(), b"keep");
    assert!(Repository::pending_merge(actor).unwrap().is_none());
    ok(actor, &finish);
    assert_eq!(repo.status().unwrap(), merged);
    ok(actor, &["--experimental", "push", "../holder"]);
    let holder = Repository::open(&holder).unwrap();
    assert_eq!(
        holder
            .reference(&"main".parse().unwrap())
            .unwrap()
            .unwrap()
            .revision,
        merged.revision.unwrap()
    );
}

#[test]
fn native_tags_publish_an_exact_revision_without_advancing_with_main() {
    let temp = tempfile::tempdir().unwrap();
    let shared = temp.path().join("shared");
    let editor = temp.path().join("editor");
    for path in [&shared, &editor] {
        fs::create_dir(path).unwrap();
        ok(path, &["--experimental", "init"]);
    }
    let release = commit(&editor, "released");
    let newer = commit(&editor, "new main");
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    let repo = Repository::open(&editor).unwrap();
    let before = repo.branch_context().unwrap();
    let revision = release.to_string();
    let new_tip = newer.to_string();
    let name = "tags/v1";
    let create = [
        "--experimental",
        "ref",
        "tag",
        "v1",
        "--revision",
        &revision,
        "--request-key",
        "label-release",
    ];
    refuse(
        &editor,
        &["ref", "tag", "v1", "--revision", &revision],
        "--experimental",
    );
    let output = ok(&editor, &create);
    assert!(output.contains("tag-create"));
    assert_eq!(ok(&editor, &create), output);
    assert_eq!(ok(&editor, &["receipt", "label-release"]), output);
    let mut other = create;
    other[5] = &new_tip;
    refuse(&editor, &other, "request key");
    assert_eq!(repo.branch_context().unwrap(), before);
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"new main");

    ok(&editor, &["--experimental", "push", "../shared"]);
    refuse(
        &editor,
        &[
            "--experimental",
            "push",
            "../shared",
            "--ref",
            "tags/missing",
        ],
        "create the local tag",
    );
    let sent = ok(
        &editor,
        &["--experimental", "push", "../shared", "--ref", name],
    );
    let key = sent
        .split_ascii_whitespace()
        .find_map(|word| word.strip_prefix("request="))
        .unwrap();
    let push = [
        "--experimental",
        "push",
        "../shared",
        "--ref",
        name,
        "--revision",
        &revision,
        "--expect",
        "absent",
        "--request-key",
        key,
    ];
    assert_eq!(ok(&editor, &push), sent);
    let dst = Repository::open(&shared).unwrap();
    let view = dst.reference(&name.parse().unwrap()).unwrap().unwrap();
    assert_eq!((view.revision, view.generation), (release, 1));
    refuse(
        &editor,
        &["--experimental", "push", "../shared", "--ref", name],
        "cannot move",
    );
    refuse(
        &shared,
        &[
            "--experimental",
            "ref",
            "set",
            name,
            "--revision",
            &new_tip,
            "--expected-generation",
            "1",
            "--request-key",
            "retarget-label",
        ],
        "cannot move",
    );
    assert_eq!(dst.reference(&name.parse().unwrap()).unwrap(), Some(view));
    assert!(dst.receipt("retarget-label").unwrap().is_none());
    ok(
        temp.path(),
        &[
            "--experimental",
            "clone",
            "shared",
            "rollback",
            "--ref",
            name,
        ],
    );
    assert_eq!(
        fs::read(temp.path().join("rollback/a")).unwrap(),
        b"released"
    );
    assert_eq!(
        dst.reference(&"main".parse().unwrap())
            .unwrap()
            .unwrap()
            .revision,
        newer
    );
}

#[test]
fn explicit_pull_merge_uses_the_pinned_branch_and_keeps_the_editor_open() {
    use std::os::unix::fs::MetadataExt as _;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    let peer = root.join("peer");
    let editor = root.join("editor");
    for path in [&holder, &peer] {
        fs::create_dir(path).unwrap();
        ok(path, &["--experimental", "init"]);
    }
    commit(&peer, "base a");
    commit_file(&peer, "b", "base b");
    ok(&peer, &["--experimental", "branch", "new", "main"]);
    ok(&peer, &["--experimental", "push", "../holder"]);
    ok(&root, &["--experimental", "clone", "holder", "editor"]);
    let inode = fs::metadata(&editor).unwrap().ino();
    let left = commit_file(&editor, "a", "editor a");
    let right = commit_file(&peer, "b", "peer b");
    ok(&peer, &["--experimental", "push", "../holder"]);
    fs::write(editor.join("notes"), b"local only").unwrap();
    refuse(
        &editor,
        &["--experimental", "pull", "../holder"],
        &format!("merge {right} -m MESSAGE"),
    );
    let repo = Repository::open(&editor).unwrap();
    assert_eq!(repo.status().unwrap().revision, Some(left));
    let basis = Repository::pin_branch_advance(&editor).unwrap();
    ok(&editor, &["--experimental", "branch", "new", "other"]);
    let stale = Repository::merge_pinned_branch(
        &editor,
        right,
        "Ada",
        "clean merge",
        "local-00000000000000000000000000000026",
        &basis,
    )
    .unwrap_err();
    assert!(stale.to_string().contains("changed during fetch"));
    assert_eq!(repo.status().unwrap().revision, Some(left));
    assert_eq!(fs::read(editor.join("b")).unwrap(), b"base b");
    ok(&editor, &["--experimental", "branch", "switch", "main"]);
    let flags = [
        "--experimental",
        "pull",
        "../holder",
        "--merge",
        "--prepare",
        "--author",
        "Ada",
        "-m",
        "clean merge",
    ];
    fs::write(editor.join("b"), b"later working copy edit").unwrap();
    refuse(&editor, &flags, "file size differs");
    assert_eq!(
        fs::read(editor.join("b")).unwrap(),
        b"later working copy edit"
    );
    assert_eq!(repo.status().unwrap().revision, Some(left));
    assert!(Repository::pending_merge(&editor).unwrap().is_none());
    fs::write(editor.join("b"), b"base b").unwrap();
    let exact_basis = Repository::pin_branch_advance(&editor).unwrap();
    let output = ok(&editor, &flags);
    let key = output
        .lines()
        .find(|line| line.contains("operation=branch-merge"))
        .unwrap()
        .split_whitespace()
        .find_map(|field| field.strip_prefix("request="))
        .unwrap();
    let merged = repo.status().unwrap().revision.unwrap();
    assert_eq!(repo.revision(merged).unwrap().parents, [left, right]);
    assert_eq!(
        Repository::merge_pinned_branch(&editor, right, "Ada", "clean merge", key, &exact_basis)
            .unwrap()
            .unwrap()
            .after
            .revision,
        Some(merged)
    );
    assert!(matches!(
        Repository::merge_pinned_branch(
            &editor,
            right,
            "Ada",
            "different merge",
            key,
            &exact_basis
        ),
        Err(avc::repository::Error::RequestKeyReuse(_))
    ));
    assert_eq!(fs::metadata(&editor).unwrap().ino(), inode);
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"editor a");
    assert_eq!(fs::read(editor.join("b")).unwrap(), b"peer b");
    assert_eq!(fs::read(editor.join("notes")).unwrap(), b"local only");
    assert!(ok(&editor, &flags).contains("already contains"));
    assert_eq!(repo.status().unwrap().revision, Some(merged));
    ok(&editor, &["--experimental", "push", "../holder"]);
    assert!(ok(&peer, &flags).contains("operation=branch-advance"));
    assert_eq!(
        Repository::open(&peer).unwrap().status().unwrap().revision,
        Some(merged)
    );
}

#[test]
fn pull_can_save_the_exact_conflict_without_a_separate_merge_command() {
    use avc::repository::{Error, Operation};
    use std::os::unix::fs::MetadataExt as _;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    let peer = root.join("peer");
    let editor = root.join("editor");
    for path in [&holder, &peer] {
        fs::create_dir(path).unwrap();
        ok(path, &["--experimental", "init"]);
    }
    let base = commit(&peer, "base\n");
    ok(&peer, &["--experimental", "push", "../holder"]);
    ok(&root, &["--experimental", "clone", "holder", "editor"]);
    let inode = fs::metadata(&editor).unwrap().ino();
    let left = commit(&editor, "editor\n");
    let right = commit(&peer, "peer\n");
    ok(&peer, &["--experimental", "push", "../holder"]);
    fs::write(editor.join("notes"), b"unpublished").unwrap();
    let incoming = "incoming/main".parse().unwrap();
    let repo = Repository::open(&editor).unwrap();
    let before = repo.status().unwrap();
    refuse(
        &editor,
        &["--experimental", "pull", "../holder", "--prepare"],
        "--merge",
    );
    assert!(repo.reference(&incoming).unwrap().is_none());
    let merge = [
        "--experimental",
        "pull",
        "../holder",
        "--merge",
        "--author",
        "Ada",
        "-m",
        "Join peer",
    ];
    refuse(&editor, &merge, "merge has unresolved conflicts");
    assert_eq!(repo.reference(&incoming).unwrap().unwrap().revision, right);
    assert_eq!(repo.status().unwrap(), before);
    assert!(Repository::pending_merge(&editor).unwrap().is_none());

    // Even a same-tip branch change cannot receive a draft from a pull that
    // began on the original branch.
    let pin = Repository::pin_branch_advance(&editor).unwrap();
    ok(&editor, &["--experimental", "branch", "new", "other"]);
    let stale = Repository::merge_or_prepare_pinned_branch(
        &editor,
        right,
        "Ada",
        "Join peer",
        "local-00000000000000000000000000000074",
        &pin,
    )
    .unwrap_err();
    assert!(stale.to_string().contains("changed during fetch"));
    assert!(Repository::pending_merge(&editor).unwrap().is_none());
    ok(&editor, &["--experimental", "branch", "switch", "main"]);

    let pin = Repository::pin_branch_advance(&editor).unwrap();
    let mut args = merge.to_vec();
    args.push("--prepare");
    let output = ok(&editor, &args);
    let draft = Repository::pending_merge(&editor).unwrap().unwrap();
    assert!(
        matches!(draft.operation, Operation::MergePrepare { parent, base: common, .. }
        if parent == right && common == base)
    );
    let key = &draft.request_key;
    assert!(output.contains(&format!("merge --finish {key} -m MESSAGE")));
    assert_eq!(draft.before.revision, Some(left));
    assert_eq!(draft.after.revision, Some(left));
    assert_ne!(draft.after.root, draft.before.root);
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"editor\n");
    assert!(Repository::pending_switch(&editor).unwrap().is_none());
    assert_eq!(repo.reference(&incoming).unwrap().unwrap().revision, right);
    assert_eq!(
        Repository::merge_or_prepare_pinned_branch(&editor, right, "Ada", "Join peer", key, &pin)
            .unwrap()
            .unwrap(),
        draft,
    );
    assert!(matches!(
        Repository::merge_pinned_branch(&editor, right, "Ada", "Join peer", key, &pin),
        Err(Error::RequestKeyReuse(_)),
    ));

    let preview = ok(&editor, &["show", "a"]);
    let conflict = preview
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Conflict ")
        .unwrap();
    let edited = root.join("resolution");
    fs::write(&edited, b"both\n").unwrap();
    ok(
        &editor,
        &[
            "--experimental",
            "source",
            "resolve",
            "a",
            "--expect",
            conflict,
            "--file",
            edited.to_str().unwrap(),
        ],
    );
    ok(
        &editor,
        &[
            "--experimental",
            "merge",
            "--finish",
            key,
            "--author",
            "Ada",
            "-m",
            "Join peer",
        ],
    );
    let merged = repo.status().unwrap().revision.unwrap();
    assert_eq!(repo.revision(merged).unwrap().parents, [left, right]);
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"both\n");
    assert_eq!(fs::read(editor.join("notes")).unwrap(), b"unpublished");
    assert_eq!(fs::metadata(&editor).unwrap().ino(), inode);
    assert!(Repository::pending_merge(&editor).unwrap().is_none());
}

#[test]
fn explicit_pull_rebase_replays_the_pinned_linear_suffix_in_place() {
    use avc::repository::{Operation, Receipt};
    use std::os::unix::fs::MetadataExt as _;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    let peer = root.join("peer");
    let editor = root.join("editor");
    for path in [&holder, &peer] {
        fs::create_dir(path).unwrap();
        ok(path, &["--experimental", "init"]);
    }
    let base = commit(&peer, "base a");
    ok(&peer, &["--experimental", "branch", "new", "main"]);
    ok(&peer, &["--experimental", "push", "../holder"]);
    ok(&root, &["--experimental", "clone", "holder", "editor"]);
    let inode = fs::metadata(&editor).unwrap().ino();
    let first = commit_file(&editor, "b", "first edit");
    let last = commit_file(&editor, "b", "second edit");
    let right = commit(&peer, "peer a");
    ok(&peer, &["--experimental", "push", "../holder"]);
    let repo = Repository::open(&editor).unwrap();
    let incoming = "incoming/main".parse().unwrap();
    refuse(
        &editor,
        &[
            "--experimental",
            "pull",
            "../holder",
            "--rebase",
            "--merge",
            "-m",
            "both",
        ],
        "cannot be used with",
    );
    assert!(repo.reference(&incoming).unwrap().is_none());
    let basis = Repository::pin_branch_advance(&editor).unwrap();
    let flags = [
        "--experimental",
        "pull",
        "../holder",
        "--rebase",
        "--prepare",
    ];
    fs::write(editor.join("a"), b"overlapping edit").unwrap();
    refuse(&editor, &flags, "differs");
    assert_eq!(repo.reference(&incoming).unwrap().unwrap().revision, right);
    assert_eq!(repo.status().unwrap().revision, Some(last));
    assert!(Repository::pending_switch(&editor).unwrap().is_none());
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"overlapping edit");
    fs::write(editor.join("a"), b"base a").unwrap();
    fs::write(editor.join("b"), b"uncommitted tracked edit").unwrap();
    ok(&editor, &["--experimental", "branch", "new", "other"]);
    let wrong_key = "local-00000000000000000000000000000027";
    assert!(
        Repository::replay_or_prepare_pinned_branch(&editor, right, wrong_key, &basis)
            .unwrap_err()
            .to_string()
            .contains("changed during fetch")
    );
    assert_eq!(repo.status().unwrap().revision, Some(last));
    assert!(repo.receipt(wrong_key).unwrap().is_none());
    ok(&editor, &["--experimental", "branch", "switch", "main"]);
    let basis = Repository::pin_branch_advance(&editor).unwrap();
    let output = ok(&editor, &flags);
    let key = output
        .lines()
        .find(|line| line.contains("operation=restack-here"))
        .unwrap()
        .split_whitespace()
        .find_map(|field| field.strip_prefix("request="))
        .unwrap();
    let Receipt::Selection(receipt) = repo.receipt(key).unwrap().unwrap() else {
        panic!()
    };
    let Operation::RestackHere {
        base: old_base,
        onto,
        rewrites,
        preparation: None,
        ..
    } = &receipt.operation
    else {
        panic!()
    };
    assert_eq!((*old_base, *onto), (base, right));
    assert_eq!(
        rewrites.iter().map(|pair| pair.before).collect::<Vec<_>>(),
        [first, last]
    );
    let mut parent = right;
    for pair in rewrites {
        let old = repo.revision(pair.before).unwrap();
        let mut new = repo.revision(pair.after).unwrap();
        assert_eq!(new.parents, [parent]);
        parent = pair.after;
        new.root = old.root;
        new.parents.clone_from(&old.parents);
        assert_eq!(old, new);
    }
    assert_eq!(repo.status().unwrap().revision, Some(parent));
    assert_eq!(
        Repository::replay_pinned_branch(&editor, right, key, &basis).unwrap(),
        Some(receipt)
    );
    assert!(matches!(
        Repository::replay_pinned_branch(&editor, base, key, &basis),
        Err(avc::repository::Error::RequestKeyReuse(_))
    ));
    assert_eq!(fs::metadata(&editor).unwrap().ino(), inode);
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"peer a");
    assert_eq!(
        fs::read(editor.join("b")).unwrap(),
        b"uncommitted tracked edit"
    );
    assert!(ok(&editor, &flags).contains("already contains"));
    ok(&editor, &["--experimental", "push", "../holder"]);
    assert!(ok(&peer, &flags).contains("operation=branch-advance"));
    assert_eq!(fs::read(peer.join("b")).unwrap(), b"second edit");
    assert_eq!(
        Repository::open(&peer).unwrap().status().unwrap().revision,
        Some(parent)
    );
}

#[test]
fn pull_rebase_checkpoints_a_clean_prefix_and_the_exact_fetched_parent() {
    use avc::repository::{Error, Operation, Receipt};
    use std::os::unix::fs::MetadataExt as _;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    let peer = root.join("peer");
    let editor = root.join("editor");
    for path in [&holder, &peer] {
        fs::create_dir(path).unwrap();
        ok(path, &["--experimental", "init"]);
    }
    let base = commit(&peer, "base\n");
    ok(&peer, &["--experimental", "branch", "new", "main"]);
    ok(&peer, &["--experimental", "push", "../holder"]);
    ok(&root, &["--experimental", "clone", "holder", "editor"]);
    let inode = fs::metadata(&editor).unwrap().ino();
    let first = commit_file(&editor, "b", "first edit\n");
    let last = commit(&editor, "editor\n");
    let right = commit(&peer, "peer\n");
    ok(&peer, &["--experimental", "push", "../holder"]);
    fs::write(editor.join("notes"), b"private").unwrap();
    let repo = Repository::open(&editor).unwrap();
    let before = repo.branch_context().unwrap();
    refuse(
        &editor,
        &["--experimental", "pull", "../holder", "--rebase"],
        &format!("would conflict when replaying {last}"),
    );
    assert_eq!(repo.branch_context().unwrap(), before);
    let pin = Repository::pin_branch_advance(&editor).unwrap();
    let output = ok(
        &editor,
        &[
            "--experimental",
            "pull",
            "../holder",
            "--rebase",
            "--prepare",
        ],
    );
    let key = output
        .lines()
        .find(|line| line.contains("operation=restack-prepare"))
        .unwrap()
        .split_whitespace()
        .find_map(|field| field.strip_prefix("request="))
        .unwrap();
    assert!(output.contains(&format!("restack --here --continue {key}")));
    let Receipt::Selection(receipt) = repo.receipt(key).unwrap().unwrap() else {
        panic!("missing selection receipt")
    };
    let Operation::ReplayPrepare { name, draft } = &receipt.operation else {
        panic!("expected replay preparation")
    };
    assert_eq!(name.as_str(), "main");
    assert!(draft.git.is_none() && draft.previous.is_none());
    let checkpoint = &draft.checkpoint;
    assert_eq!(
        (checkpoint.base, checkpoint.onto, checkpoint.blocked),
        (base, right, last)
    );
    let [prefix] = checkpoint.prefix.as_slice() else {
        panic!("expected clean first commit")
    };
    assert_eq!(prefix.before, first);
    assert_eq!(repo.revision(prefix.after).unwrap().parents, [right]);
    assert_eq!(receipt.before, before.0);
    assert_eq!(receipt.after.revision, Some(last));
    assert_ne!(receipt.after.root, receipt.before.root);
    assert!(Repository::pending_switch(&editor).unwrap().is_none());
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"editor\n");
    assert_eq!(fs::read(editor.join("b")).unwrap(), b"first edit\n");

    // A fresher observation cannot change the saved replacement parent.
    let newer = commit_file(&peer, "c", "next peer change\n");
    ok(&peer, &["--experimental", "push", "../holder"]);
    ok(
        &editor,
        &[
            "--experimental",
            "fetch",
            "../holder",
            "--into",
            "incoming/main",
        ],
    );
    let incoming = "incoming/main".parse().unwrap();
    assert_eq!(repo.reference(&incoming).unwrap().unwrap().revision, newer);
    assert_eq!(
        Repository::replay_or_prepare_pinned_branch(&editor, right, key, &pin)
            .unwrap()
            .as_ref(),
        Some(&receipt),
    );
    assert!(matches!(
        Repository::replay_or_prepare_pinned_branch(&editor, newer, key, &pin),
        Err(Error::RequestKeyReuse(_))
    ));
    assert!(matches!(
        Repository::replay_pinned_branch(&editor, right, key, &pin),
        Err(Error::RequestKeyReuse(_))
    ));
    let preview = ok(&editor, &["show", "a"]);
    let conflict = preview
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Conflict ")
        .unwrap();
    let edited = root.join("resolution");
    fs::write(&edited, b"combined\n").unwrap();
    ok(
        &editor,
        &[
            "--experimental",
            "source",
            "resolve",
            "a",
            "--expect",
            conflict,
            "--file",
            edited.to_str().unwrap(),
        ],
    );
    let finish = "local-00000000000000000000000000000076";
    ok(
        &editor,
        &[
            "--experimental",
            "restack",
            "--here",
            "--continue",
            key,
            "--request-key",
            finish,
        ],
    );
    let Receipt::Selection(finished) = repo.receipt(finish).unwrap().unwrap() else {
        panic!("missing continuation receipt")
    };
    let Operation::RestackHere {
        rewrites,
        preparation,
        ..
    } = finished.operation
    else {
        panic!("expected completed replay")
    };
    assert_eq!(preparation.as_deref(), Some(key));
    let [replayed, resolved] = rewrites.as_slice() else {
        panic!("expected two rewritten commits")
    };
    assert_eq!(replayed, prefix);
    assert_eq!(resolved.before, last);
    let mut parent = right;
    for pair in &rewrites {
        let old = repo.revision(pair.before).unwrap();
        let new = repo.revision(pair.after).unwrap();
        assert_eq!(
            new,
            avc::Revision {
                root: new.root,
                parents: vec![parent],
                ..old
            }
        );
        parent = pair.after;
    }
    assert_eq!(repo.status().unwrap().revision, Some(parent));
    assert_eq!(fs::metadata(&editor).unwrap().ino(), inode);
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"combined\n");
    assert_eq!(fs::read(editor.join("b")).unwrap(), b"first edit\n");
    assert_eq!(fs::read(editor.join("notes")).unwrap(), b"private");
    assert!(!editor.join("c").exists());
}

#[test]
fn restack_unpublished_history_in_the_editor_after_a_diverged_pull() {
    use avc::repository::{Operation, Receipt, RevisionRewrite};
    use std::os::unix::fs::MetadataExt as _;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    let editor = root.join("editor");
    let colleague = root.join("colleague");
    for path in [&holder, &editor] {
        fs::create_dir(path).unwrap();
        ok(path, &["--experimental", "init"]);
    }
    commit(&editor, "base a");
    let base = commit_file(&editor, "b", "base b");
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    ok(&editor, &["--experimental", "push", "../holder"]);
    ok(&root, &["--experimental", "clone", "holder", "colleague"]);
    let inode = fs::metadata(&colleague).unwrap().ino();
    let first = commit_file(&colleague, "feature", "first unpublished");
    let last = commit_file(&colleague, "b", "last unpublished\0");
    let incoming = commit(&editor, "incoming a");
    let conflict = commit_file(&editor, "b", "conflicting b\0");
    ok(&editor, &["--experimental", "push", "../holder"]);
    refuse(
        &colleague,
        &["--experimental", "pull", "../holder"],
        "not a fast-forward",
    );

    let repo = Repository::open(&colleague).unwrap();
    let before = repo.branch_context().unwrap();
    let retained = repo
        .reference(&"incoming/main".parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(retained.revision, conflict);
    refuse(
        &colleague,
        &[
            "--experimental",
            "pull",
            "../holder",
            "--merge",
            "--author",
            "Ada",
            "-m",
            "conflicting merge",
        ],
        "merge has unresolved conflicts",
    );
    assert_eq!(repo.branch_context().unwrap(), before);
    assert_eq!(
        fs::read(colleague.join("b")).unwrap(),
        b"last unpublished\0"
    );
    assert!(Repository::pending_switch(&colleague).unwrap().is_none());
    let fetched_again = repo
        .reference(&"incoming/main".parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(fetched_again.revision, retained.revision);
    assert_eq!(fetched_again.generation, retained.generation + 1);
    refuse(
        &colleague,
        &["--experimental", "pull", "../holder", "--rebase"],
        &format!(
            "would conflict when replaying {last}; use avc --experimental restack --here --prepare --base {base} --onto {conflict}"
        ),
    );
    assert_eq!(repo.branch_context().unwrap(), before);
    assert!(Repository::pending_switch(&colleague).unwrap().is_none());
    assert_eq!(
        fs::read(colleague.join("b")).unwrap(),
        b"last unpublished\0"
    );
    let retained = repo
        .reference(&"incoming/main".parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(retained.revision, conflict);
    assert_eq!(retained.generation, fetched_again.generation + 1);
    let generation = before.0.generation.to_string();
    let key = "local-00000000000000000000000000000025";
    let base_arg = base.to_string();
    let onto = incoming.to_string();
    let changed = conflict.to_string();
    let args = [
        "--experimental",
        "restack",
        "--here",
        "--base",
        &base_arg,
        "--onto",
        &onto,
        "--expected-generation",
        &generation,
        "--request-key",
        key,
    ];
    let mut conflicting = args;
    conflicting[6] = &changed;
    refuse(
        &colleague,
        &conflicting,
        &format!("would conflict when replaying {last}"),
    );
    let stale_generation = (before.0.generation - 1).to_string();
    let mut stale = args;
    stale[8] = &stale_generation;
    refuse(&colleague, &stale, "stale");
    fs::write(colleague.join("a"), b"obstructing local bytes").unwrap();
    refuse(&colleague, &args, "file size differs");
    assert_eq!(repo.branch_context().unwrap(), before);
    assert!(repo.receipt(key).unwrap().is_none());
    assert!(Repository::pending_switch(&colleague).unwrap().is_none());
    assert_eq!(
        fs::read(colleague.join("a")).unwrap(),
        b"obstructing local bytes"
    );
    fs::write(colleague.join("a"), b"base a").unwrap();
    fs::write(colleague.join("b"), b"unrelated live edit to b").unwrap();

    let output = ok(&colleague, &args);
    assert!(output.contains("operation=restack-here") && output.contains("Replayed 2 revisions"));
    let Receipt::Selection(receipt) = repo.receipt(key).unwrap().unwrap() else {
        panic!("expected workspace receipt");
    };
    let (after, branch) = repo.branch_context().unwrap();
    assert_eq!(receipt.before, before.0);
    assert_eq!(receipt.after, after);
    assert_eq!(branch, before.1);
    let Operation::RestackHere { rewrites, .. } = &receipt.operation else {
        panic!()
    };
    let [
        RevisionRewrite {
            before: old_first,
            after: new_first,
        },
        RevisionRewrite {
            before: old_last,
            after: new_last,
        },
    ] = rewrites[..]
    else {
        panic!()
    };
    assert_eq!([old_first, old_last], [first, last]);
    assert_eq!(after.revision, Some(new_last));
    for (prior, successor, parent) in [(first, new_first, incoming), (last, new_last, new_first)] {
        let old = repo.revision(prior).unwrap();
        let new = repo.revision(successor).unwrap();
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
    }
    assert_eq!(fs::metadata(&colleague).unwrap().ino(), inode);
    assert_eq!(fs::read(colleague.join("a")).unwrap(), b"incoming a");
    assert_eq!(
        fs::read(colleague.join("b")).unwrap(),
        b"unrelated live edit to b"
    );
    assert_eq!(
        fs::read(colleague.join("feature")).unwrap(),
        b"first unpublished"
    );
    fs::write(colleague.join("a"), b"later live edit").unwrap();
    assert!(ok(&colleague, &args).contains(&new_last.to_string()));
    refuse(&colleague, &conflicting, "request key");
    refuse(&colleague, &stale, "request key");
    refuse(
        &colleague,
        &["--experimental", "history", "undo"],
        "file effects",
    );
    assert_eq!(fs::read(colleague.join("a")).unwrap(), b"later live edit");
    assert_eq!(repo.status().unwrap(), after);
    assert_eq!(
        repo.reference(&"incoming/main".parse().unwrap()).unwrap(),
        Some(retained)
    );

    // Publish only if the remote still has the exact target; discarding its
    // later conflicting commit must not be implicit in native restack.
    refuse(
        &colleague,
        &["--experimental", "push", "../holder"],
        "not a fast-forward",
    );
    let second = root.join("at-incoming");
    fs::create_dir(&second).unwrap();
    ok(&second, &["--experimental", "init"]);
    ok(
        &editor,
        &[
            "--experimental",
            "push",
            "../at-incoming",
            "--revision",
            &onto,
            "--expect",
            "absent",
            "--request-key",
            "publish-incoming-boundary",
        ],
    );
    ok(&colleague, &["--experimental", "push", "../at-incoming"]);
    let shared = Repository::open(&second).unwrap();
    assert_eq!(
        shared
            .reference(&"main".parse().unwrap())
            .unwrap()
            .unwrap()
            .revision,
        new_last
    );
    let fresh = root.join("fresh");
    ok(&root, &["--experimental", "clone", "at-incoming", "fresh"]);
    assert_eq!(fs::read(fresh.join("b")).unwrap(), b"last unpublished\0");
    assert_eq!(fs::read(fresh.join("a")).unwrap(), b"incoming a");
}

#[test]
fn merge_divergent_native_history_in_the_editor_and_push_both_parents() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    let editor = root.join("editor");
    let colleague = root.join("colleague");
    for path in [&holder, &editor] {
        fs::create_dir(path).unwrap();
        ok(path, &["--experimental", "init"]);
    }
    commit(&editor, "base a");
    let base = commit_file(&editor, "b", "base b");
    ok(&editor, &["--experimental", "branch", "new", "main"]);
    ok(&editor, &["--experimental", "push", "../holder"]);
    ok(&root, &["--experimental", "clone", "holder", "colleague"]);
    let local = commit_file(&colleague, "b", "colleague b");
    let incoming = commit(&editor, "incoming a");
    ok(&editor, &["--experimental", "push", "../holder"]);
    refuse(
        &colleague,
        &["--experimental", "pull", "../holder"],
        "not a fast-forward",
    );

    let requested = incoming.to_string();
    let key = "local-00000000000000000000000000000024";
    let merge = [
        "--experimental",
        "merge",
        &requested,
        "--author",
        "Ada",
        "-m",
        "Integrate both",
        "--request-key",
        key,
    ];
    let repo = Repository::open(&colleague).unwrap();
    let before = repo.branch_context().unwrap();
    fs::write(colleague.join("a"), b"unsaved-to-AVC a").unwrap();
    refuse(&colleague, &merge, "file size differs");
    assert_eq!(repo.branch_context().unwrap(), before);
    assert_eq!(fs::read(colleague.join("a")).unwrap(), b"unsaved-to-AVC a");
    assert!(repo.receipt(key).unwrap().is_none());
    assert!(Repository::pending_switch(&colleague).unwrap().is_none());
    fs::write(colleague.join("a"), b"base a").unwrap();
    fs::write(colleague.join("b"), b"new live edit to b").unwrap();

    let output = ok(&colleague, &merge);
    assert!(output.contains("operation=branch-merge"));
    let (after, branch) = repo.branch_context().unwrap();
    assert_eq!(branch, before.1);
    let merged = after.revision.unwrap();
    assert_eq!(repo.revision(merged).unwrap().parents, [local, incoming]);
    assert_eq!(fs::read(colleague.join("a")).unwrap(), b"incoming a");
    assert_eq!(
        fs::read(colleague.join("b")).unwrap(),
        b"new live edit to b"
    );
    assert!(ok(&colleague, &merge).contains(&merged.to_string()));
    assert_eq!(repo.status().unwrap(), after);

    let mut wrong_message = merge;
    wrong_message[6] = "different";
    refuse(&colleague, &wrong_message, "request key");
    assert!(
        ok(
            &colleague,
            &[
                "--experimental",
                "merge",
                &base.to_string(),
                "--author",
                "Ada",
                "-m",
                "No change"
            ]
        )
        .contains("already contains")
    );
    assert_eq!(repo.status().unwrap(), after);

    ok(&colleague, &["--experimental", "push", "../holder"]);
    let shared = Repository::open(&holder).unwrap();
    assert_eq!(
        shared
            .reference(&"main".parse().unwrap())
            .unwrap()
            .unwrap()
            .revision,
        merged
    );
    ok(&editor, &["--experimental", "pull", "../holder"]);
    assert_eq!(fs::read(editor.join("a")).unwrap(), b"incoming a");
    assert_eq!(fs::read(editor.join("b")).unwrap(), b"colleague b");
}
