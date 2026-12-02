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
    ok(
        path,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            content,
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
    let fresh_repo = Repository::open(&fresh).unwrap();
    assert_eq!(fresh_repo.status().unwrap().revision, Some(b));
    assert_eq!(
        fresh_repo
            .reference(&"incoming/main".parse().unwrap())
            .unwrap()
            .unwrap()
            .revision,
        d
    );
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
    let incoming = "incoming/main".parse().unwrap();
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
