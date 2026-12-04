use avc::{Object, repository::Repository};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn cli(project: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_avc"));
    command
        .env_remove("AVC_AUTHOR")
        .arg("--repository")
        .arg(project)
        .args(args);
    command
}
fn success(project: &Path, args: &[&str]) -> Output {
    let output = cli(project, args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    output
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn actual_cli_authors_selected_source_and_reads_persisted_history() {
    let project = tempfile::tempdir().unwrap();
    let input = project.path().join("input");
    fs::write(&input, b"first selected bytes").unwrap();
    let live = project.path().join("live.txt");
    fs::write(&live, b"not selected and never captured").unwrap();
    success(project.path(), &["--experimental", "init"]);
    assert!(
        String::from_utf8(success(project.path(), &["status"]).stdout)
            .unwrap()
            .contains("No commits yet.")
    );
    success(
        project.path(),
        &[
            "--experimental",
            "source",
            "put",
            "file",
            "--file",
            input.to_str().unwrap(),
            "--expected-generation",
            "0",
            "--request-key",
            "select-one",
        ],
    );
    let rejected = cli(
        project.path(),
        &[
            "commit",
            "--author",
            "Ada",
            "-m",
            "one",
            "--expected-generation",
            "1",
            "--request-key",
            "author-one",
        ],
    )
    .output()
    .unwrap();
    assert!(!rejected.status.success());
    assert_eq!(
        Repository::open(project.path())
            .unwrap()
            .status()
            .unwrap()
            .revision,
        None
    );
    let first_output = success(
        project.path(),
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "one",
            "--expected-generation",
            "1",
            "--request-key",
            "author-one",
        ],
    );
    let first = Repository::open(project.path())
        .unwrap()
        .status()
        .unwrap()
        .revision
        .unwrap();
    assert!(
        String::from_utf8(first_output.stdout.clone())
            .unwrap()
            .contains(&format!("revision={first}"))
    );
    fs::write(&input, b"second selected bytes").unwrap();
    success(
        project.path(),
        &[
            "--experimental",
            "source",
            "put",
            "file",
            "--file",
            input.to_str().unwrap(),
            "--expected-generation",
            "2",
            "--request-key",
            "select-two",
        ],
    );
    let message = "second\nline\u{1b}[31m";
    let second_output = cli(
        project.path(),
        &[
            "--experimental",
            "commit",
            "-m",
            message,
            "--expected-generation",
            "3",
            "--request-key",
            "author-two",
        ],
    )
    .env("AVC_AUTHOR", "Env Author")
    .output()
    .unwrap();
    assert!(second_output.status.success(), "{second_output:?}");
    let repo = Repository::open(project.path()).unwrap();
    let selected = repo.status().unwrap();
    let second = selected.revision.unwrap();
    assert_eq!(selected.generation, 4);
    assert_eq!(repo.revision(second).unwrap().parents, vec![first]);
    assert_eq!(repo.revision(second).unwrap().author, "Env Author");
    let log = String::from_utf8(success(project.path(), &["log"]).stdout).unwrap();
    assert!(
        log.find(&format!("Revision: {second}")).unwrap()
            < log.find(&format!("Revision: {first}")).unwrap()
    );
    assert!(log.contains("Author: Env Author"));
    assert!(log.contains("Message: second\\nline\\u{1b}[31m"));
    assert!(!log.contains('\u{1b}'));
    let limited =
        String::from_utf8(success(project.path(), &["log", "--limit", "1"]).stdout).unwrap();
    assert!(limited.contains(&format!("Revision: {second}")));
    assert!(!limited.contains(&format!("Revision: {first}")));
    let retry = success(
        project.path(),
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "one",
            "--expected-generation",
            "1",
            "--request-key",
            "author-one",
        ],
    );
    assert_eq!(retry.stdout, first_output.stdout);
    assert_eq!(repo.status().unwrap(), selected);
    success(project.path(), &["verify", "--root", &second.to_string()]);
    assert_eq!(
        success(project.path(), &["show", "file"]).stdout,
        b"second selected bytes"
    );
    assert!(
        !cli(project.path(), &["show", "live.txt"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(live).unwrap(), b"not selected and never captured");

    if std::env::var_os("AVC_REFERENCE_CHECK").is_some() {
        // Validate actual CLI-authored revision bytes/parents with the independent
        // codec, not just a hand-built Revision fixture or the Rust decoder.
        let engine = repo.load_root(second).unwrap();
        let objects = engine.objects().map(|(id, object)| {
            serde_json::json!({"id": id.to_string(), "payload": hex(&object.encode().unwrap())})
        }).collect::<Vec<_>>();
        let corpus = project.path().join("history.json");
        fs::write(
            &corpus,
            serde_json::to_vec(
                &serde_json::json!({"objects": objects, "roots": [second.to_string()]}),
            )
            .unwrap(),
        )
        .unwrap();
        let output = Command::new("uv")
            .args(["run", "reference/check.py", "--verify"])
            .arg(corpus)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "independent revision verification: {output:?}"
        );
        assert!(
            engine
                .objects()
                .any(|(_, object)| matches!(object, Object::Revision(_)))
        );
    }
}

#[test]
fn commit_observes_tracked_changes_or_named_paths_without_saving_in_between() {
    let project = tempfile::tempdir().unwrap();
    let p = project.path();
    success(p, &["--experimental", "init"]);
    let files = ["a", "b", "c"];
    for path in files {
        fs::write(p.join(path), format!("initial {path}\n")).unwrap();
    }
    let base_args = ["--experimental", "commit", "--author", "Ada", "-m"];
    let commit = |args: &[&str]| {
        let args: Vec<_> = base_args
            .iter()
            .copied()
            .chain(args.iter().copied())
            .collect();
        cli(p, &args).output().unwrap()
    };
    let accepts = |args: &[&str]| {
        let output = commit(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
    };
    let rejects = |args: &[&str], reason: &str| {
        let output = commit(args);
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
    };
    rejects(&["No paths"], "nothing to commit");
    accepts(&["Initial", "a", "b", "c"]);
    let repo = Repository::open(p).unwrap();
    let first = repo.status().unwrap();
    assert_eq!(first.generation, 1);
    let first_revision = first.revision.unwrap();
    assert!(repo.revision(first_revision).unwrap().parents.is_empty());

    fs::write(p.join("a"), b"edited a\n").unwrap();
    fs::write(p.join("b"), b"edited b\n").unwrap();
    fs::remove_file(p.join("c")).unwrap();
    fs::write(p.join("new"), b"new\n").unwrap();
    #[cfg(unix)]
    assert!(
        Command::new("mkfifo")
            .arg(p.join("private"))
            .status()
            .unwrap()
            .success()
    );
    accepts(&["Only a and new", "a", "new"]);
    let second = repo.status().unwrap();
    assert_eq!(second.generation, 2);
    assert_eq!(
        repo.revision(second.revision.unwrap()).unwrap().parents,
        [first_revision]
    );
    assert_eq!(success(p, &["show", "a"]).stdout, b"edited a\n");
    assert_eq!(success(p, &["show", "b"]).stdout, b"initial b\n");
    assert_eq!(success(p, &["show", "new"]).stdout, b"new\n");

    accepts(&["Remaining tracked edits"]);
    assert_eq!(repo.status().unwrap().generation, 3);
    assert_eq!(success(p, &["show", "b"]).stdout, b"edited b\n");
    assert!(!cli(p, &["show", "c"]).output().unwrap().status.success());
    assert!(
        !cli(p, &["show", "private"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let ops = Repository::selection_operations(p, 20).unwrap();
    assert_eq!(ops.len(), 3);
    assert!(ops.iter().all(|op| op.kind == "commit-worktree"));
    assert!(
        repo.capture_observation(&ops[0].request_key)
            .unwrap()
            .is_some()
    );
    assert!(repo.captured_source(&ops[0].request_key).is_err());

    fs::write(p.join("a"), b"saved a\n").unwrap();
    success(
        p,
        &[
            "--experimental",
            "capture",
            "--request-key",
            "review",
            "--expected-generation",
            "3",
            "a",
        ],
    );
    let saved = repo.status().unwrap();
    fs::write(p.join("a"), b"later a\n").unwrap();
    let refused = commit(&["Refuse pending", "a"]);
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(message.contains("saved changes are pending; disk edits were not committed"));
    assert!(message.contains("avc diff --saved") && message.contains("commit --capture KEY"));
    assert!(!message.contains("invalid repository data") && !message.contains("history undo"));
    rejects(&["Refuse combined", "--saved", "a"], "cannot be combined");
    assert_eq!(repo.status().unwrap(), saved);
    accepts(&["Author saved", "--saved"]);
    assert_eq!(repo.status().unwrap().generation, 5);
    assert_eq!(success(p, &["show", "a"]).stdout, b"saved a\n");
    assert_eq!(fs::read(p.join("a")).unwrap(), b"later a\n");
    success(p, &["--experimental", "history", "undo"]);
    assert_eq!(repo.status().unwrap().root, saved.root);
    assert_eq!(repo.status().unwrap().revision, saved.revision);
    assert_eq!(fs::read(p.join("a")).unwrap(), b"later a\n");
}

#[cfg(unix)]
#[test]
fn operation_page_recovers_an_amended_revision_without_the_amend_response() {
    let project = tempfile::tempdir().unwrap();
    let p = project.path().canonicalize().unwrap();
    let live = p.join("file");
    success(&p, &["--experimental", "init"]);
    fs::write(&live, b"original authored bytes\n").unwrap();
    success(
        &p,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "original",
            "file",
        ],
    );
    let repo = Repository::open(&p).unwrap();
    let original = repo.status().unwrap();
    let old_head = original.revision.unwrap().to_string();

    fs::write(&live, b"saved for amendment\n").unwrap();
    success(&p, &["--experimental", "capture", "file"]);
    let saved = repo.status().unwrap();
    assert_ne!(original.root, saved.root);
    fs::write(&live, b"later editor bytes\n").unwrap();
    let output = success(&p, &["--experimental", "amend", "-m", "rewritten"]);
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Amended from saved source. Edits on disk were not included.")
    );
    assert_eq!(
        success(&p, &["show", "file"]).stdout,
        b"saved for amendment\n"
    );
    assert_eq!(fs::read(&live).unwrap(), b"later editor bytes\n");
    let amended = repo.status().unwrap();
    let new_head = amended.revision.unwrap().to_string();
    assert_ne!(old_head, new_head);
    let log = String::from_utf8(success(&p, &["log"]).stdout).unwrap();
    assert!(log.contains(&new_head) && !log.contains(&old_head));

    let operations = |args: &[&str]| {
        let mut cmd = vec!["history", "operations"];
        cmd.extend_from_slice(args);
        String::from_utf8(success(&p, &cmd).stdout).unwrap()
    };
    let first = operations(&["--limit", "1"]);
    assert_eq!(first.lines().count(), 1);
    let fields: std::collections::HashMap<_, _> = first
        .split_ascii_whitespace()
        .map(|field| field.split_once('=').unwrap())
        .collect();
    assert_eq!(fields["operation"], "amend");
    assert_eq!(fields["before-root"], saved.root.to_string());
    assert_eq!(fields["after-root"], amended.root.to_string());
    assert_eq!(fields["before-revision"], old_head);
    assert_eq!(fields["after-revision"], new_head);
    let key = fields["request"]
        .strip_prefix('"')
        .unwrap()
        .strip_suffix('"')
        .unwrap();
    let receipt = String::from_utf8(success(&p, &["receipt", key]).stdout).unwrap();
    assert!(receipt.contains(&new_head));

    // Append a newer operation before continuing the page. The generation
    // cursor still excludes the amend and any newer selections.
    fs::write(&live, b"newer saved draft\n").unwrap();
    success(&p, &["--experimental", "capture", "file"]);
    let later = repo.status().unwrap();
    fs::write(&live, b"newer live edits\n").unwrap();
    let previous = operations(&["--before", fields["generation"], "--limit", "1"]);
    assert!(
        previous.starts_with("generation=2 operation=capture "),
        "{previous}"
    );
    let first_commit = operations(&["--before", "2"]);
    assert!(first_commit.starts_with("generation=1 operation=commit-worktree "));
    assert!(first_commit.contains("before-revision=unborn"));
    assert!(operations(&["--before", "1"]).contains("No earlier local selection operations."));
    assert!(
        operations(&["--before", &u64::MAX.to_string(), "--limit", "1"])
            .starts_with("generation=4 operation=capture ")
    );

    let recovered = p.join("recovered");
    success(
        &p,
        &[
            "--experimental",
            "restore",
            "--revision",
            fields["before-revision"],
            "--to",
            recovered.to_str().unwrap(),
        ],
    );
    assert_eq!(
        fs::read(recovered.join("file")).unwrap(),
        b"original authored bytes\n"
    );
    assert_eq!(repo.status().unwrap(), later);
    assert_eq!(fs::read(live).unwrap(), b"newer live edits\n");
}

#[test]
fn operations_find_latest_selection_and_plain_undo_leaves_files_and_refs_alone() {
    let project = tempfile::tempdir().unwrap();
    let p = project.path();
    success(p, &["--experimental", "init"]);
    let journal = || String::from_utf8(success(p, &["history", "operations"]).stdout).unwrap();
    let undo_latest = ["--experimental", "history", "undo"];
    assert!(journal().contains("No local selection operations"));
    assert!(!cli(p, &undo_latest).output().unwrap().status.success());

    let live = p.join("file");
    fs::write(&live, b"captured").unwrap();
    success(
        p,
        &[
            "--experimental",
            "capture",
            "--request-key",
            "cap\t1",
            "--expected-generation",
            "0",
            "file",
        ],
    );
    success(
        p,
        &[
            "--experimental",
            "commit",
            "--author",
            "Ada",
            "-m",
            "first",
            "--capture",
            "cap\t1",
            "--request-key",
            "commit-1",
        ],
    );
    let repo = Repository::open(p).unwrap();
    let authored = repo.status().unwrap();
    let head = authored.revision.unwrap().to_string();
    success(
        p,
        &[
            "--experimental",
            "ref",
            "set",
            "saved",
            "--revision",
            &head,
            "--expected-generation",
            "0",
            "--request-key",
            "ref-1",
        ],
    );
    fs::write(&live, b"later live bytes").unwrap();

    let lines = journal();
    assert!(
        lines.starts_with("generation=2 operation=commit request=\"commit-1\""),
        "{lines}"
    );
    assert!(
        lines.contains("generation=1 operation=capture request=\"cap\\t1\""),
        "{lines}"
    );
    assert!(!lines.contains("ref-1"));
    let one = success(p, &["history", "operations", "--limit", "1"]);
    assert_eq!(String::from_utf8(one.stdout).unwrap().lines().count(), 1);
    assert!(
        !cli(p, &["history", "operations", "--limit", "101"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        !cli(p, &["--experimental", "history", "undo", "commit-1"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(repo.status().unwrap(), authored);

    let undone = success(p, &undo_latest);
    assert!(String::from_utf8_lossy(&undone.stderr).contains("filesystem and remotes unchanged"));
    let restored = repo.status().unwrap();
    assert_eq!(restored.generation, 3);
    assert_eq!(restored.root, authored.root);
    assert_eq!(restored.revision, None);
    assert_eq!(fs::read(&live).unwrap(), b"later live bytes");
    let after = journal();
    assert!(
        after.starts_with("generation=3 operation=undo request=\"local-"),
        "{after}"
    );
    let operations = Repository::selection_operations(p, 1).unwrap();
    let undo = &operations[0];
    assert_eq!(undo.after, restored);
    let repeated = cli(p, &undo_latest).output().unwrap();
    assert!(!repeated.status.success());
    assert!(String::from_utf8_lossy(&repeated.stderr).contains("already an undo"));
    assert_eq!(repo.status().unwrap(), restored);

    success(
        p,
        &[
            "--experimental",
            "history",
            "undo",
            &undo.request_key,
            "--expected-generation",
            "3",
            "--request-key",
            "redo-1",
        ],
    );
    assert_eq!(repo.status().unwrap().revision, authored.revision);
    assert!(String::from_utf8_lossy(&success(p, &["ref", "show", "saved"]).stdout).contains(&head));
    assert_eq!(fs::read(&live).unwrap(), b"later live bytes");
}

#[test]
fn actual_cli_amends_pinned_source_and_undoes_only_local_selection() {
    let project = tempfile::tempdir().unwrap();
    let p = project.path();
    let input = p.join("input");
    fs::write(&input, b"selected bytes").unwrap();
    success(p, &["--experimental", "init"]);
    success(
        p,
        &[
            "--experimental",
            "commit",
            "--author",
            "Author",
            "-m",
            "empty",
            "--expected-generation",
            "0",
            "--request-key",
            "first",
        ],
    );
    let original = Repository::open(p).unwrap().status().unwrap();
    let empty = success(
        p,
        &[
            "--experimental",
            "amend",
            "--author",
            "Author",
            "-m",
            "empty",
            "--expected-generation",
            "1",
            "--request-key",
            "empty-amend",
        ],
    );
    let diagnostic = String::from_utf8(empty.stderr).unwrap();
    assert!(diagnostic.contains("Source unchanged"));
    assert!(diagnostic.contains("Empty change"));
    success(
        p,
        &[
            "--experimental",
            "source",
            "put",
            "file",
            "--file",
            input.to_str().unwrap(),
            "--expected-generation",
            "2",
            "--request-key",
            "working",
        ],
    );
    fs::write(&input, b"later live bytes, never selected").unwrap();
    assert!(
        !cli(
            p,
            &[
                "amend",
                "--author",
                "Author",
                "-m",
                "new",
                "--expected-generation",
                "3",
                "--request-key",
                "amend"
            ]
        )
        .output()
        .unwrap()
        .status
        .success()
    );
    let output = success(
        p,
        &[
            "--experimental",
            "amend",
            "--author",
            "New Author",
            "-m",
            "new",
            "--expected-generation",
            "3",
            "--request-key",
            "amend",
        ],
    );
    let repo = Repository::open(p).unwrap();
    let amended = repo.status().unwrap();
    let revision = repo.revision(amended.revision.unwrap()).unwrap();
    assert_eq!(
        revision.change,
        repo.revision(original.revision.unwrap()).unwrap().change
    );
    assert!(revision.parents.is_empty());
    assert_eq!(revision.author, "New Author");
    assert_eq!(success(p, &["show", "file"]).stdout, b"selected bytes");
    let unchanged = success(
        p,
        &[
            "--experimental",
            "amend",
            "--author",
            "New Author",
            "-m",
            "new",
            "--expected-generation",
            "4",
            "--request-key",
            "unchanged",
        ],
    );
    assert!(
        String::from_utf8(unchanged.stderr.clone())
            .unwrap()
            .contains("Source unchanged")
    );
    let before_undo = repo.status().unwrap();
    assert_ne!(before_undo.revision, amended.revision);
    assert!(
        !cli(
            p,
            &[
                "history",
                "undo",
                "unchanged",
                "--expected-generation",
                "5",
                "--request-key",
                "undo"
            ]
        )
        .output()
        .unwrap()
        .status
        .success()
    );
    let undo = success(
        p,
        &[
            "--experimental",
            "history",
            "undo",
            "unchanged",
            "--expected-generation",
            "5",
            "--request-key",
            "undo",
        ],
    );
    assert!(
        String::from_utf8(undo.stderr)
            .unwrap()
            .contains("filesystem and remotes unchanged")
    );
    let after_undo = repo.status().unwrap();
    assert_eq!(after_undo.generation, 6);
    assert_eq!(
        (after_undo.root, after_undo.revision),
        (amended.root, amended.revision)
    );
    assert_eq!(
        fs::read(&input).unwrap(),
        b"later live bytes, never selected"
    );
    assert_eq!(
        success(
            p,
            &[
                "--experimental",
                "amend",
                "--author",
                "New Author",
                "-m",
                "new",
                "--expected-generation",
                "3",
                "--request-key",
                "amend"
            ]
        )
        .stdout,
        output.stdout
    );
    assert_eq!(
        success(
            p,
            &[
                "--experimental",
                "amend",
                "--author",
                "New Author",
                "-m",
                "new",
                "--expected-generation",
                "4",
                "--request-key",
                "unchanged"
            ]
        )
        .stdout,
        unchanged.stdout
    );
    assert_eq!(repo.status().unwrap(), after_undo);
    assert!(
        !cli(
            p,
            &[
                "--experimental",
                "history",
                "undo",
                "amend",
                "--expected-generation",
                "6",
                "--request-key",
                "old-operation"
            ]
        )
        .output()
        .unwrap()
        .status
        .success()
    );
    success(
        p,
        &["verify", "--root", &amended.revision.unwrap().to_string()],
    );
    let bundle = p.join("history.avc");
    success(
        p,
        &["export", "--history", "--output", bundle.to_str().unwrap()],
    );
    if std::env::var_os("AVC_REFERENCE_CHECK").is_some() {
        let check = Command::new("uv")
            .args(["run", "reference/bundle.py", "--history"])
            .arg(bundle)
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "independent amended-history verification: {check:?}"
        );
    }
}

#[test]
fn committed_amend_retry_is_not_failed_by_unavailable_comparison_diagnostics() {
    let project = tempfile::tempdir().unwrap();
    let p = project.path();
    let mut repo = Repository::init(p).unwrap();
    let parent = repo
        .commit("Author", "parent", 0, "parent")
        .unwrap()
        .after
        .revision
        .unwrap();
    repo.commit("Author", "tip", 1, "tip").unwrap();
    let args = [
        "--experimental",
        "amend",
        "--author",
        "Author",
        "-m",
        "amend",
        "--expected-generation",
        "2",
        "--request-key",
        "amend",
    ];
    let acknowledged = success(p, &args);
    let current = repo.status().unwrap();
    let mut damaged = Object::Revision(repo.revision(parent).unwrap())
        .encode()
        .unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    let db = rusqlite::Connection::open(p.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    db.execute(
        "UPDATE objects SET payload=?1 WHERE id=?2",
        rusqlite::params![damaged, parent.to_bytes().unwrap().as_slice()],
    )
    .unwrap();
    let retry = success(p, &args);
    assert_eq!(retry.stdout, acknowledged.stdout);
    assert!(
        String::from_utf8(retry.stderr)
            .unwrap()
            .contains("comparison diagnostics unavailable")
    );
    assert_eq!(repo.status().unwrap(), current);
}
