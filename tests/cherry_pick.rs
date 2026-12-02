#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{Id, repository::Repository};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Output},
};

fn cli(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_avc"))
        .env("PATH", "")
        .current_dir(project)
        .arg("--experimental")
        .args(args)
        .output()
        .unwrap()
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn commit(project: &Path, path: &str, bytes: &[u8]) -> Id {
    fs::write(project.join(path), bytes).unwrap();
    success(cli(
        project,
        &["commit", "--author", "Contributor", "-m", "edit", path],
    ));
    Repository::open(project)
        .unwrap()
        .status()
        .unwrap()
        .revision
        .unwrap()
}

#[test]
fn cherry_pick_from_a_linked_branch_takes_only_the_requested_change() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let donor = temp.path().join("donor");
    let conflicting = temp.path().join("conflicting");
    fs::create_dir(&project).unwrap();
    Repository::init(&project).unwrap();
    let root = commit(&project, "shared", b"starting text");
    success(cli(&project, &["branch", "new", "main"]));
    Repository::add_worktree(&project, None, &donor).unwrap();
    Repository::add_worktree(&project, None, &conflicting).unwrap();
    let skipped = commit(&donor, "skipped", b"earlier unrelated work");
    let picked = commit(&donor, "shared", b"one useful fix");
    let ancestor = commit(&project, "local", b"keep my local change");
    let conflict = commit(
        &conflicting,
        "shared",
        b"different changes to the same binding",
    );
    success(cli(&conflicting, &["branch", "new", "other"]));

    let pick = |project: &Path, revision: Id, key: Option<&str>| {
        let revision = revision.to_string();
        let mut args = vec![
            "cherry-pick",
            &revision,
            "--author",
            "Integrator",
            "-m",
            "backport fix",
        ];
        if let Some(key) = key {
            args.extend(["--request-key", key]);
        }
        cli(project, &args)
    };
    let repo = Repository::open(&project).unwrap();
    let before = repo.status().unwrap();
    let folder = fs::metadata(&project).unwrap().ino();
    let denied = pick(&project, root, None);
    assert!(
        !denied.status.success()
            && String::from_utf8_lossy(&denied.stderr).contains("exactly one parent")
    );
    let unresolved = pick(&conflicting, picked, None);
    assert!(
        !unresolved.status.success()
            && String::from_utf8_lossy(&unresolved.stderr).contains("cherry-pick has conflicts")
    );
    assert_eq!(
        Repository::open(&conflicting)
            .unwrap()
            .status()
            .unwrap()
            .revision,
        Some(conflict)
    );
    assert_eq!(
        fs::read(conflicting.join("shared")).unwrap(),
        b"different changes to the same binding"
    );
    assert!(Repository::pending_switch(&conflicting).unwrap().is_none());

    fs::write(project.join("shared"), b"editor changed the destination").unwrap();
    let obstructed = pick(&project, picked, None);
    assert!(!obstructed.status.success(), "{obstructed:?}");
    assert_eq!(
        fs::read(project.join("shared")).unwrap(),
        b"editor changed the destination"
    );
    assert_eq!(repo.status().unwrap(), before);
    assert!(Repository::pending_switch(&project).unwrap().is_none());
    fs::write(project.join("shared"), b"starting text").unwrap();
    fs::write(project.join("local"), b"unrelated uncommitted editor bytes").unwrap();

    let db = rusqlite::Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let count = || {
        db.query_row("SELECT count(*) FROM objects", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let original_count = count();
    db.execute_batch("CREATE TRIGGER deny_pick BEFORE INSERT ON branch_switches WHEN NEW.picked_revision IS NOT NULL BEGIN SELECT RAISE(ABORT, 'deny pick lease'); END;").unwrap();
    let denied_key = "local-00000000000000000000000000000002";
    let denied = pick(&project, picked, Some(denied_key));
    assert!(
        !denied.status.success()
            && String::from_utf8_lossy(&denied.stderr).contains("deny pick lease")
    );
    assert_eq!(count(), original_count);
    assert_eq!(repo.status().unwrap(), before);
    assert!(repo.receipt(denied_key).unwrap().is_none());
    assert!(Repository::pending_switch(&project).unwrap().is_none());
    assert_eq!(fs::read(project.join("shared")).unwrap(), b"starting text");
    db.execute_batch("DROP TRIGGER deny_pick;").unwrap();

    let key = "local-00000000000000000000000000000001";
    let receipt = success(pick(&project, picked, Some(key)));
    assert!(receipt.contains(&format!("picked={picked}")));
    assert_eq!(fs::metadata(&project).unwrap().ino(), folder);
    assert_eq!(fs::read(project.join("shared")).unwrap(), b"one useful fix");
    assert_eq!(
        fs::read(project.join("local")).unwrap(),
        b"unrelated uncommitted editor bytes"
    );
    assert!(!project.join("skipped").exists());
    let after = repo.status().unwrap();
    let tip = repo.revision(after.revision.unwrap()).unwrap();
    assert_eq!(tip.parents, [ancestor]);
    assert_eq!(
        (tip.author.as_str(), tip.message.as_str()),
        ("Integrator", "backport fix")
    );
    assert_ne!(tip.change, repo.revision(picked).unwrap().change);
    let history = repo.log_graph(None, None, 10).unwrap();
    assert!(!history.iter().any(|(id, _)| [picked, skipped].contains(id)));
    assert_eq!(
        Repository::open(&donor).unwrap().status().unwrap().revision,
        Some(picked)
    );
    assert_eq!(success(pick(&project, picked, Some(key))), receipt);
    assert!(!pick(&project, skipped, Some(key)).status.success());
    let empty = pick(&project, picked, None);
    assert!(
        !empty.status.success() && String::from_utf8_lossy(&empty.stderr).contains("unchanged")
    );
    assert_eq!(repo.status().unwrap(), after);
    assert!(Repository::pending_switch(&project).unwrap().is_none());
}
