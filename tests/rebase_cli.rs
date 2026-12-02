use avc::{
    Entry, Id, Object,
    engine::{Edit, Engine},
    repository::{MAX_CLOSURE_BYTES, MAX_OBJECT_BYTES, Operation, Receipt, Repository},
};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn cli(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_avc"))
        .env_remove("AVC_AUTHOR")
        .arg("--repository")
        .arg(project)
        .args(args)
        .output()
        .unwrap()
}
fn success(project: &Path, args: &[&str]) -> Output {
    let output = cli(project, args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    output
}
fn source(files: &[(&[u8], &[u8])]) -> (Engine, Id) {
    let mut engine = Engine::new();
    let empty = engine.empty().unwrap();
    let edits = files
        .iter()
        .map(|&(name, value)| Edit {
            path: vec![name.to_vec()],
            expected: Entry::Absent,
            value: Entry::File {
                blob: engine.blob(value.to_vec()).unwrap(),
                executable: false,
            },
        })
        .collect::<Vec<_>>();
    let root = engine.edit(empty, &edits).unwrap();
    (engine, root)
}
fn select(repo: &mut Repository, value: &[u8], key: &str) {
    let (engine, root) = source(&[(b"f", value)]);
    repo.commit_source(&engine, root, repo.status().unwrap().generation, key)
        .unwrap();
}
fn commit(repo: &mut Repository, key: &str) -> Id {
    repo.commit("Author", key, repo.status().unwrap().generation, key)
        .unwrap()
        .after
        .revision
        .unwrap()
}

#[test]
fn cli_rebases_and_reverts_small_changes_over_long_verified_history() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let live = p.join("f");
    fs::write(&live, b"editor bytes").unwrap();
    let mut repo = Repository::init(p).unwrap();
    let versions = MAX_CLOSURE_BYTES / MAX_OBJECT_BYTES + 1;
    let len = if cfg!(debug_assertions) {
        1024
    } else {
        MAX_OBJECT_BYTES - 1024
    };
    let mut oldest = None;
    for i in 0..versions {
        let bytes = vec![u8::try_from(i).unwrap(); len];
        if i == 0 {
            oldest = Some(Id::hash(avc::BLOB_KIND, &bytes).unwrap());
        }
        select(&mut repo, &bytes, &format!("source-{i}"));
        commit(&mut repo, &format!("version-{i}"));
    }
    select(&mut repo, b"base", "base-source");
    let base = commit(&mut repo, "base");
    let (engine, onto_root) = source(&[(b"f", b"base"), (b"peer", b"independent")]);
    let generation = repo.status().unwrap().generation;
    repo.commit_source(&engine, onto_root, generation, "onto-source")
        .unwrap();
    let onto = commit(&mut repo, "onto");
    let generation = repo.status().unwrap().generation;
    // Branch from the exact base, not the saved source before authoring ONTO.
    repo.select_revision(base, generation, "select-base")
        .unwrap();
    select(&mut repo, b"edited", "tip-source");
    let tip = commit(&mut repo, "tip");
    let before = repo.status().unwrap();
    assert_eq!(before.revision, Some(tip));
    let (_, wanted_root) = source(&[(b"f", b"edited"), (b"peer", b"independent")]);
    let mut wanted = repo.revision(tip).unwrap();
    wanted.parents = vec![onto];
    wanted.root = wanted_root;
    let rewritten = Object::Revision(wanted.clone()).id().unwrap();
    let onto_arg = onto.to_string();
    let before_arg = before.generation.to_string();
    let rebase_args = [
        "--experimental",
        "rebase",
        "--onto",
        &onto_arg,
        "--expected-generation",
        &before_arg,
        "--request-key",
        "large-rebase",
    ];
    let rebase = success(p, &rebase_args);
    let rebased = repo.status().unwrap();
    assert_eq!(
        (rebased.root, rebased.revision),
        (wanted_root, Some(rewritten))
    );
    assert_eq!(repo.revision(rewritten).unwrap(), wanted);
    let rewritten_arg = rewritten.to_string();
    let rebased_arg = rebased.generation.to_string();
    let revert_args = [
        "--experimental",
        "source",
        "revert",
        &rewritten_arg,
        "--expected-generation",
        &rebased_arg,
        "--request-key",
        "large-revert",
    ];
    let revert = success(p, &revert_args);
    let reverted = repo.status().unwrap();
    assert_eq!(
        (reverted.root, reverted.revision),
        (onto_root, Some(rewritten))
    );
    assert_eq!(reverted.generation, rebased.generation + 1);
    let Some(Receipt::Selection(receipt)) = repo.receipt("large-revert").unwrap() else {
        panic!("expected selection receipt");
    };
    assert_eq!(
        receipt.operation,
        Operation::RevertSource { target: rewritten }
    );
    repo.undo("large-revert", reverted.generation, "undo-revert")
        .unwrap();
    let undone = repo.status().unwrap();
    assert_eq!(
        (undone.root, undone.revision),
        (wanted_root, Some(rewritten))
    );

    // The damaged bytes are in neither merge's active sources. Fresh commands
    // still refuse without publishing anything; committed retries stay exact.
    let db = rusqlite::Connection::open(p.join(".avc/store.sqlite")).unwrap();
    let count = || {
        db.query_row("SELECT count(*) FROM objects", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let objects = count();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload = ?1 WHERE id = ?2",
            rusqlite::params![
                vec![255u8; len],
                oldest.unwrap().to_bytes().unwrap().as_slice()
            ],
        )
        .unwrap(),
        1
    );
    assert_eq!(success(p, &rebase_args).stdout, rebase.stdout);
    assert_eq!(success(p, &revert_args).stdout, revert.stdout);
    let generation_arg = undone.generation.to_string();
    for (args, key) in [
        (&rebase_args[..], "bad-rebase"),
        (&revert_args[..], "bad-revert"),
    ] {
        let mut args = args.to_vec();
        let n = args.len();
        args[n - 3] = &generation_arg;
        args[n - 1] = key;
        let output = cli(p, &args);
        assert!(!output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("object hash mismatch"));
        assert!(repo.receipt(key).unwrap().is_none());
    }
    assert_eq!(repo.status().unwrap(), undone);
    assert_eq!(count(), objects);
    assert_eq!(fs::read(live).unwrap(), b"editor bytes");
}

#[test]
fn actual_cli_reports_empty_or_unresolved_replay_recovers_receipts_and_exports_checked_history() {
    for empty in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let live = p.join("live");
        fs::write(&live, b"never selected or overwritten").unwrap();
        let mut repo = Repository::init(p).unwrap();
        select(&mut repo, b"\0base", "base-source");
        let base = commit(&mut repo, "base");
        select(&mut repo, b"\0onto", "onto-source");
        let onto = commit(&mut repo, "onto");
        repo.undo("onto", 4, "back").unwrap();
        select(
            &mut repo,
            if empty { b"\0onto" } else { b"\0tip" },
            "tip-source",
        );
        let tip = commit(&mut repo, "tip");
        let original = repo.revision(tip).unwrap();
        let onto_arg = onto.to_string();
        let unguarded = cli(
            p,
            &[
                "rebase",
                "--onto",
                &onto_arg,
                "--expected-generation",
                "7",
                "--request-key",
                "rebase",
            ],
        );
        assert!(!unguarded.status.success());
        assert_eq!(repo.status().unwrap().generation, 7);
        let args = [
            "--experimental",
            "rebase",
            "--onto",
            &onto_arg,
            "--expected-generation",
            "7",
            "--request-key",
            "rebase",
        ];
        let output = success(p, &args);
        let diagnostic = String::from_utf8(output.stderr).unwrap();
        if empty {
            assert!(diagnostic.contains("Empty change"));
            assert!(!diagnostic.contains("Unresolved source conflicts"));
        } else {
            assert!(diagnostic.contains("Unresolved source conflicts preserved"));
            assert!(!diagnostic.contains("Empty change"));
        }
        let avc::repository::Receipt::Selection(receipt) = repo.receipt("rebase").unwrap().unwrap()
        else {
            panic!("expected selection receipt");
        };
        let revised = repo.revision(receipt.after.revision.unwrap()).unwrap();
        assert_eq!(revised.parents, vec![onto]);
        assert_eq!(revised.change, original.change);
        assert_eq!(
            (revised.author, revised.message, revised.time_ns),
            (original.author, original.message, original.time_ns)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains(&format!("onto={onto}")));
        success(
            p,
            &[
                "verify",
                "--root",
                &receipt.after.revision.unwrap().to_string(),
            ],
        );
        select(&mut repo, b"later dirty selected bytes", "later");
        let later = repo.status().unwrap();
        assert_eq!(success(p, &args).stdout, output.stdout);
        let changed = cli(
            p,
            &[
                "--experimental",
                "rebase",
                "--onto",
                &base.to_string(),
                "--expected-generation",
                "7",
                "--request-key",
                "rebase",
            ],
        );
        assert!(!changed.status.success());
        let dirty = cli(
            p,
            &[
                "--experimental",
                "rebase",
                "--onto",
                &onto_arg,
                "--expected-generation",
                "9",
                "--request-key",
                "new-rebase",
            ],
        );
        assert!(!dirty.status.success());
        assert!(String::from_utf8_lossy(&dirty.stderr).contains("selected-but-uncommitted"));
        assert_eq!(repo.status().unwrap(), later);
        assert_eq!(fs::read(live).unwrap(), b"never selected or overwritten");
        let bundle = p.join("history.avc");
        success(
            p,
            &["export", "--history", "--output", bundle.to_str().unwrap()],
        );
        if std::env::var_os("AVC_REFERENCE_CHECK").is_some() {
            let checked = Command::new("uv")
                .args(["run", "reference/bundle.py", "--history", "--json"])
                .arg(&bundle)
                .output()
                .unwrap();
            assert!(
                checked.status.success(),
                "independent rebase history: {checked:?}"
            );
            let corpus: serde_json::Value = serde_json::from_slice(&checked.stdout).unwrap();
            assert_eq!(
                corpus["roots"],
                serde_json::json!([later.root.to_string(), later.revision.unwrap().to_string()])
            );
        }
        if empty {
            // A previously acknowledged rewrite may outlive later damage to its
            // source. Recover the receipt, warn on optional diagnostics, never
            // turn a committed outcome into a false failed mutation.
            let blob = Object::Blob(b"\0onto".to_vec()).id().unwrap();
            let db = rusqlite::Connection::open(p.join(".avc/store.sqlite")).unwrap();
            db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
            db.execute(
                "UPDATE objects SET payload = ?1, length = ?2 WHERE id = ?3",
                rusqlite::params![b"broken".as_slice(), 6, blob.to_bytes().unwrap().as_slice()],
            )
            .unwrap();
            let retry = success(p, &args);
            assert_eq!(retry.stdout, output.stdout);
            assert!(
                String::from_utf8_lossy(&retry.stderr)
                    .contains("Rebase committed; comparison diagnostics unavailable")
            );
            assert_eq!(repo.status().unwrap(), later);
            assert!(repo.load_root(receipt.after.revision.unwrap()).is_err());
        }
    }
}
