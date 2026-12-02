#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{
    Id,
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
    fs::write(path.join("a"), content).unwrap();
    ok(
        path,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            content,
            "a",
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
