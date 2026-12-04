#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{Id, repository::Repository};
use std::{fs, os::unix::fs::MetadataExt, path::Path, process::Command};

fn run(path: &Path, args: &[&str]) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_avc"))
        .env("PATH", "")
        .current_dir(path)
        .arg("--experimental")
        .args(args)
        .output()
        .unwrap();
    let text = if output.status.success() {
        output.stdout
    } else {
        output.stderr
    };
    (output.status.success(), String::from_utf8(text).unwrap())
}

fn ok(path: &Path, args: &[&str]) -> String {
    let (success, text) = run(path, args);
    assert!(success, "{args:?}: {text}");
    text
}

fn refuse(path: &Path, args: &[&str], reason: &str) {
    let (success, text) = run(path, args);
    assert!(!success && text.contains(reason), "{args:?}: {text}");
}

fn commit(path: &Path, file: &str, bytes: &[u8]) -> Id {
    fs::write(path.join(file), bytes).unwrap();
    ok(path, &["commit", "--author", "Ada", "-m", "edit", file]);
    Repository::open(path)
        .unwrap()
        .status()
        .unwrap()
        .revision
        .unwrap()
}

#[test]
fn revert_accepts_second_parent_ancestry_and_publishes_a_new_commit_without_git() {
    let temp = tempfile::tempdir().unwrap();
    let editor = temp.path().join("editor");
    let donor = temp.path().join("donor");
    let holder = temp.path().join("holder");
    let peer = temp.path().join("peer");
    for path in [&editor, &holder] {
        fs::create_dir(path).unwrap();
        ok(path, &["init"]);
    }
    let root = commit(&editor, "flag", b"original\0");
    ok(&editor, &["branch", "new", "main"]);
    Repository::add_worktree(&editor, None, &donor).unwrap();
    let target = commit(&donor, "flag", b"flag enabled\0");
    let side = commit(&donor, "extra", b"later side edit");
    let left = commit(&editor, "local", b"authored local");
    let repo = Repository::open(&editor).unwrap();
    let run_revert = |target: Id, key: &str, message: &str| {
        run(
            &editor,
            &[
                "revert",
                &target.to_string(),
                "--author",
                "Ada",
                "-m",
                message,
                "--request-key",
                key,
            ],
        )
    };
    let key = "local-00000000000000000000000000000009";
    let (success, text) = run_revert(target, key, "disable flag");
    assert!(!success && text.contains("native ancestry"), "{text}");
    assert!(repo.receipt(key).unwrap().is_none());
    assert_eq!(repo.status().unwrap().revision, Some(left));
    ok(
        &editor,
        &[
            "merge",
            &side.to_string(),
            "--author",
            "Ada",
            "-m",
            "merge side",
        ],
    );
    let before = repo.status().unwrap();
    let head = before.revision.unwrap();
    assert_eq!(repo.revision(head).unwrap().parents, [left, side]);
    ok(&editor, &["push", "../holder"]);
    ok(temp.path(), &["clone", "holder", "peer"]);
    assert_eq!(fs::read(peer.join("flag")).unwrap(), b"flag enabled\0");
    let (success, text) = run_revert(root, key, "not one parent");
    assert!(!success && text.contains("exactly one parent"), "{text}");
    let (success, text) = run_revert(head, key, "not one parent");
    assert!(!success && text.contains("exactly one parent"), "{text}");

    let folder = fs::metadata(&editor).unwrap().ino();
    fs::write(editor.join("flag"), b"editor overlap").unwrap();
    let (success, text) = run_revert(target, key, "disable flag");
    assert!(!success, "{text}");
    assert_eq!(repo.status().unwrap(), before);
    assert!(repo.receipt(key).unwrap().is_none());
    assert!(Repository::pending_switch(&editor).unwrap().is_none());
    assert_eq!(fs::read(editor.join("flag")).unwrap(), b"editor overlap");
    fs::write(editor.join("flag"), b"flag enabled\0").unwrap();
    fs::write(editor.join("local"), b"unrelated dirty local").unwrap();

    let (success, receipt) = run_revert(target, key, "disable flag");
    assert!(
        success
            && receipt.contains(&format!(
                "operation=branch-revert branch=main reverted={target}"
            )),
        "{receipt}"
    );
    assert_eq!(run_revert(target, key, "disable flag"), (true, receipt));
    let (success, text) = run_revert(target, key, "different intent");
    assert!(!success && text.contains("request key"), "{text}");
    let (selection, attachment) = repo.branch_context().unwrap();
    let tip = selection.revision.unwrap();
    let authored = repo.revision(tip).unwrap();
    assert_eq!(attachment.unwrap().as_str(), "main");
    assert_eq!(authored.parents, [head]);
    assert_ne!(authored.change, repo.revision(target).unwrap().change);
    assert_eq!(fs::metadata(&editor).unwrap().ino(), folder);
    assert_eq!(fs::read(editor.join("flag")).unwrap(), b"original\0");
    assert_eq!(fs::read(editor.join("extra")).unwrap(), b"later side edit");
    assert_eq!(
        fs::read(editor.join("local")).unwrap(),
        b"unrelated dirty local"
    );
    refuse(
        &editor,
        &["history", "undo"],
        "undo does not reverse a workspace revert",
    );
    ok(&editor, &["push", "../holder"]);
    ok(&peer, &["pull", "../holder"]);
    assert_eq!(fs::read(peer.join("flag")).unwrap(), b"original\0");
    assert_eq!(fs::read(peer.join("local")).unwrap(), b"authored local");
    assert_eq!(
        Repository::open(&peer).unwrap().status().unwrap().revision,
        Some(tip)
    );

    // This ancestor overlaps a later authored edit rather than just a live save.
    commit(&editor, "flag", b"different authored value\0");
    let before_conflict = repo.status().unwrap();
    let (success, text) = run_revert(
        tip,
        "local-00000000000000000000000000000010",
        "turn flag back on",
    );
    assert!(!success && text.contains("revert has conflicts"), "{text}");
    assert_eq!(repo.status().unwrap(), before_conflict);
    assert!(Repository::pending_switch(&editor).unwrap().is_none());
    assert_eq!(
        fs::read(editor.join("flag")).unwrap(),
        b"different authored value\0"
    );

    let inverse = tip.to_string();
    let prep = "local-00000000000000000000000000000011";
    let cancel_key = "local-00000000000000000000000000000012";
    let prepare = |key| ["revert", "--prepare", &inverse, "--request-key", key];
    let first = ok(&editor, &prepare(prep));
    let saved = repo.status().unwrap();
    assert_eq!(saved.revision, before_conflict.revision);
    assert_ne!(saved.root, before_conflict.root);
    assert_eq!(ok(&editor, &prepare(prep)), first);
    assert_eq!(repo.status().unwrap(), saved);
    assert!(first.contains("operation=revert-prepare"));
    assert!(ok(&editor, &["status"]).contains(&format!("revert --finish {prep}")));
    refuse(
        &editor,
        &["cherry-pick", "--cancel", prep],
        "not the active cherry-pick preparation",
    );
    refuse(&editor, &["history", "undo"], "use revert --cancel");
    let cancel = ["revert", "--cancel", prep, "--request-key", cancel_key];
    let cancelled = ok(&editor, &cancel);
    assert_eq!(ok(&editor, &cancel), cancelled);
    assert!(cancelled.contains("operation=revert-cancel"));
    assert_eq!(repo.status().unwrap().root, before_conflict.root);
    assert_eq!(
        fs::read(editor.join("flag")).unwrap(),
        b"different authored value\0"
    );

    let prep = "local-00000000000000000000000000000013";
    let applied_key = "local-00000000000000000000000000000014";
    ok(&editor, &prepare(prep));
    let finish = [
        "revert",
        "--finish",
        prep,
        "--author",
        "Ada",
        "-m",
        "resolve inverse",
        "--request-key",
        applied_key,
    ];
    refuse(&editor, &finish, "still has unresolved conflicts");
    assert!(Repository::pending_switch(&editor).unwrap().is_none());
    let (draft, engine) = repo.load().unwrap();
    let avc::Entry::Conflict(conflict) = engine.read(draft.root, &[b"flag".to_vec()]).unwrap()
    else {
        panic!("expected a saved conflict");
    };
    fs::write(temp.path().join("resolved"), b"reconciled value\0").unwrap();
    ok(
        &editor,
        &[
            "source",
            "resolve",
            "flag",
            "--expect",
            &conflict.to_string(),
            "--file",
            "../resolved",
        ],
    );
    let applied = ok(&editor, &finish);
    assert!(applied.contains(&format!("reverted={inverse} preparation={prep}")));
    assert_eq!(ok(&editor, &finish), applied);
    let (success, text) = run_revert(tip, applied_key, "resolve inverse");
    assert!(!success && text.contains("request key"), "{text}");
    assert!(!ok(&editor, &["status"]).contains("Revert prepared"));
    let after = repo.status().unwrap();
    assert_eq!(
        repo.revision(after.revision.unwrap()).unwrap().parents,
        [before_conflict.revision.unwrap()]
    );
    assert_eq!(
        fs::read(editor.join("flag")).unwrap(),
        b"reconciled value\0"
    );
    assert_eq!(
        fs::read(editor.join("local")).unwrap(),
        b"unrelated dirty local"
    );
}
