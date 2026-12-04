#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{
    Object,
    repository::{CaptureScope, Repository},
};
use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Command, Output},
};

fn cli(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_avc"))
        .arg("--repository")
        .arg(project)
        .args(args)
        .output()
        .unwrap()
}

fn ok(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn refused(output: Output, reason: &str) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "{:?}", output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(reason), "{stderr}");
}

fn counts(db: &Connection) -> (i64, i64) {
    db.query_row(
        "SELECT (SELECT count(*) FROM objects), (SELECT count(*) FROM operations)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

#[test]
fn worktree_status_reads_new_wal_selection_and_reports_only_requested_changes() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("repository");
    fs::create_dir(&project).unwrap();
    let live = temp.path().join("live");
    fs::create_dir_all(live.join("src/.git")).unwrap();
    for name in ["src/kept", "src/removed", "src/exe", "outside"] {
        fs::write(live.join(name), name).unwrap();
    }
    let mut repo = Repository::init(&project).unwrap();
    repo.capture(
        &CaptureScope::recursive(&live, vec![vec![]]).unwrap(),
        0,
        "first",
    )
    .unwrap();
    let authored = repo.commit("Example", "Base", 1, "commit").unwrap().after;
    assert!(ok(cli(&project, &["status", "--no-worktree"])).contains("Disk not checked"));
    refused(cli(&project, &["status", "src"]), "--worktree");

    let db = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let reader = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let generation = || {
        reader
            .query_row("SELECT generation FROM selection", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(generation(), 2);
    fs::write(live.join("src/kept"), "selected but uncommitted").unwrap();
    let leaf = CaptureScope::new(&live, vec![vec![b"src".to_vec(), b"kept".to_vec()]]).unwrap();
    let dirty = repo.capture(&leaf, 2, "dirty").unwrap().after;
    assert_ne!(dirty.root, authored.root);
    let before = counts(&db);

    fs::set_permissions(live.join("src/exe"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(live.join("src/removed")).unwrap();
    fs::write(live.join("src/new\t\x1b"), b"new bytes").unwrap();
    symlink("/not-followed", live.join("src/link")).unwrap();
    fs::write(live.join("outside"), "modified outside selected scope").unwrap();
    let from = live.to_str().unwrap();
    let preview = ok(cli(
        &project,
        &["status", "--verbose", "--worktree", "--from", from, "src"],
    ));
    assert!(
        preview.contains(&format!("Root: {}", dirty.root)),
        "{preview}"
    );
    assert!(preview.contains(&format!("Revision: {}", authored.revision.unwrap())));
    assert!(preview.contains("Generation: 3"));
    assert!(preview.contains("Scope: src\n"));
    assert!(preview.contains("Unobserved: src/.git"));
    assert!(preview.contains("Removed: src/removed\tfile ") && preview.contains(" -> absent"));
    assert!(preview.contains("Modified: src/exe\tfile ") && preview.contains(" -> file+x "));
    assert!(preview.contains("Added: src/link\tabsent -> symlink "));
    assert!(preview.contains("Added: src/new\\t\\x1b\tabsent -> file "));
    assert!(!preview.contains('\x1b'));
    assert!(!preview.contains("outside"));
    assert!(preview.contains("Saved changes (last commit -> saved):\nModified: src/kept\n"));
    assert!(
        !preview
            .split_once("Changes on disk (saved -> disk):")
            .unwrap()
            .1
            .contains("src/kept")
    );
    assert_eq!(generation(), 2);
    assert_eq!(repo.status().unwrap(), dirty);
    assert_eq!(counts(&db), before);
    assert_eq!(fs::read(live.join("src/new\t\x1b")).unwrap(), b"new bytes");
    assert!(!live.join("src/removed").exists());

    let leaf = ok(cli(
        &project,
        &["status", "--worktree", "--from", from, "src/kept"],
    ));
    assert!(leaf.contains("No differences in observed scopes."));
    assert!(!leaf.contains("Removed:"));
    let deletion = ok(cli(
        &project,
        &["status", "--worktree", "--from", from, "src/removed"],
    ));
    assert!(deletion.contains("Removed: src/removed"));
    assert!(!deletion.contains("Added:"));
}

#[test]
fn tracked_status_and_capture_share_scope_without_opening_untracked_content() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let live = tempfile::tempdir().unwrap();
    let live = live.path();
    fs::create_dir_all(live.join("src/deleted-dir")).unwrap();
    for name in [
        "src/deleted",
        "src/deleted-dir/child",
        "src/spelling",
        "src/changed",
    ] {
        fs::write(live.join(name), name).unwrap();
    }
    let mut repo = Repository::init(project).unwrap();
    let scope = CaptureScope::recursive(live, vec![vec![]]).unwrap();
    repo.capture(&scope, 0, "base").unwrap();
    let authored = repo.commit("Example", "Base", 1, "commit").unwrap().after;
    fs::write(live.join("selected-only"), "first edit").unwrap();
    let scope = CaptureScope::new(live, vec![vec![b"selected-only".to_vec()]]).unwrap();
    let selected = repo.capture(&scope, 2, "dirty").unwrap().after;

    fs::write(live.join("selected-only"), "second edit").unwrap();
    fs::remove_file(live.join("src/deleted")).unwrap();
    fs::remove_dir_all(live.join("src/deleted-dir")).unwrap();
    fs::rename(live.join("src/spelling"), live.join("src/SPELLING")).unwrap();
    fs::write(live.join("src/changed"), "tracked edit").unwrap();
    fs::write(live.join("src/new"), "private edit").unwrap();
    fs::create_dir(live.join("src/.git")).unwrap();
    fs::create_dir(live.join("build")).unwrap();
    for path in ["src/ignored-fifo", "build/ignored-fifo"] {
        assert!(
            Command::new("mkfifo")
                .arg(live.join(path))
                .status()
                .unwrap()
                .success()
        );
    }
    let from = live.to_str().unwrap();
    let tracked = [
        "status",
        "--verbose",
        "--worktree",
        "--tracked",
        "--from",
        from,
    ];
    let db = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let before = counts(&db);
    let report = ok(cli(project, &tracked));
    assert!(report.contains(&format!("Root: {}", selected.root)));
    assert!(report.contains(&format!("Revision: {}", authored.revision.unwrap())));
    assert!(report.contains("untracked paths omitted"));
    assert!(report.contains("Observed: files=2 symlinks=0 directories=2"));
    assert!(report.contains("Unobserved: src/.git"));
    assert!(report.contains("Removed: src/deleted\tfile "));
    assert!(report.contains("Removed: src/deleted-dir\tdirectory "));
    assert!(report.contains("Removed: src/spelling\tfile "));
    assert!(report.contains("Modified: src/changed\tfile "));
    assert!(report.contains("Modified: selected-only\tfile "));
    assert!(report.contains("Saved changes (last commit -> saved):\nAdded: selected-only\n"));
    let unsaved = report
        .split_once("Changes on disk (saved -> disk):")
        .unwrap()
        .1;
    for omitted in ["Added:", "SPELLING", "ignored-fifo", "src/new", "build"] {
        assert!(!unsaved.contains(omitted), "{report}");
    }
    refused(
        cli(project, &["status", "--no-worktree", "--tracked"]),
        "--no-worktree",
    );
    let with_path = [tracked.as_slice(), &["src"]].concat();
    refused(cli(project, &with_path), "--tracked");
    refused(
        cli(project, &["status", "--worktree", "--from", from]),
        "regular file or symlink leaf",
    );

    fs::remove_file(live.join("src/changed")).unwrap();
    fs::create_dir(live.join("src/changed")).unwrap();
    refused(
        cli(project, &tracked),
        "tracked leaf replaced by a directory",
    );
    let capture = [
        "--experimental",
        "capture",
        "--tracked",
        "--from",
        from,
        "--expected-generation",
        "3",
        "--request-key",
        "tracked",
    ];
    refused(
        cli(project, &capture),
        "tracked leaf replaced by a directory",
    );
    refused(
        cli(project, &[capture.as_slice(), &["src"]].concat()),
        "--tracked",
    );
    refused(
        cli(project, &[capture.as_slice(), &["--recursive"]].concat()),
        "--tracked",
    );
    refused(
        cli(
            project,
            &[capture.as_slice(), &["--remove-missing"]].concat(),
        ),
        "--tracked",
    );
    refused(
        cli(
            project,
            &[
                "--experimental",
                "capture",
                "--expected-generation",
                "3",
                "--request-key",
                "unspecified",
            ],
        ),
        "PATHS",
    );
    assert_eq!(counts(&db), before);
    assert_eq!(repo.status().unwrap(), selected);

    fs::remove_dir(live.join("src/changed")).unwrap();
    fs::write(live.join("src/changed"), "tracked edit").unwrap();
    let saved = ok(cli(project, &capture));
    assert!(
        saved
            .contains("Capture mode: tracked (untracked paths omitted; includes proven deletions)")
    );
    for path in ["src/deleted", "src/deleted-dir", "src/spelling"] {
        assert!(
            saved.contains(&format!("Removed from selected source: {path} (")),
            "{saved}"
        );
    }
    for omitted in ["SPELLING", "ignored-fifo", "src/new", "build"] {
        assert!(!saved.contains(omitted), "{saved}");
    }
    let after = repo.status().unwrap();
    assert_eq!(after.generation, 4);
    assert_eq!(after.revision, selected.revision);
    assert_ne!(after.root, selected.root);
    assert!(
        repo.capture_observation("tracked")
            .unwrap()
            .unwrap()
            .starts_with(b"AVCOBS03\x03")
    );
    assert!(ok(cli(project, &tracked)).contains("No differences in observed scopes."));
    assert_eq!(fs::read(live.join("src/new")).unwrap(), b"private edit");

    // Replay without touching even the source directory, and do not allow the
    // same request key to stand for "include and read all descendants".
    fs::write(live.join("src/changed"), b"later unsaved edit").unwrap();
    let parked = live.with_extension("parked");
    fs::rename(live, &parked).unwrap();
    let replay = cli(project, &capture);
    fs::rename(parked, live).unwrap();
    assert_eq!(ok(replay), saved);
    let other_mode = [
        "--experimental",
        "capture",
        "--recursive",
        "--remove-missing",
        "--from",
        from,
        "--expected-generation",
        "3",
        "--request-key",
        "tracked",
        ".",
    ];
    refused(cli(project, &other_mode), "request key reused");
    let restored = project.canonicalize().unwrap().join("restored");
    ok(cli(
        project,
        &[
            "--experimental",
            "recover",
            "capture",
            "tracked",
            "--to",
            restored.to_str().unwrap(),
        ],
    ));
    assert_eq!(
        fs::read(restored.join("src/changed")).unwrap(),
        b"tracked edit"
    );
    assert_eq!(
        fs::read(restored.join("selected-only")).unwrap(),
        b"second edit"
    );
    for omitted in [
        "src/new",
        "src/SPELLING",
        "src/ignored-fifo",
        "build",
        "src/deleted-dir",
        "src/deleted",
    ] {
        assert!(!restored.join(omitted).exists());
    }
    assert_eq!(
        fs::read(live.join("src/changed")).unwrap(),
        b"later unsaved edit"
    );
    assert_eq!(repo.status().unwrap(), after);
}

#[test]
fn plain_status_distinguishes_saved_and_live_edits_to_one_path() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    let mut repo = Repository::init(project).unwrap();
    let file = project.join("parser");
    fs::write(&file, b"original\n").unwrap();
    let scope = CaptureScope::new(project, vec![vec![b"parser".to_vec()]]).unwrap();
    let initial = ok(cli(project, &["status"]));
    assert!(initial.starts_with("No commits yet.\n"));
    assert!(initial.contains("Saved changes (empty source -> saved):\nNone."));
    assert!(initial.contains("Untracked (name only; include explicitly to commit):\nparser\n"));
    repo.capture(&scope, 0, "base").unwrap();
    repo.commit("Example", "Base", 1, "commit").unwrap();
    fs::write(&file, b"saved\n").unwrap();
    let draft = repo.capture(&scope, 2, "save").unwrap().after;
    // Restoring the original bytes on disk doesn't un-save the captured edit.
    fs::write(&file, b"original\n").unwrap();
    fs::write(project.join("private"), b"do not read").unwrap();

    let db = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let before = counts(&db);
    let report = ok(cli(project, &["status"]));
    assert!(report.starts_with("No branch attached (detached).\n"));
    for detail in ["Root:", "Revision:", "Generation:", "Unobserved:"] {
        assert!(!report.contains(detail), "{report}");
    }
    let saved_section = "Saved changes (last commit -> saved):\nModified: parser\n";
    assert!(report.contains(saved_section), "{report}");
    let (_, live) = report
        .split_once("Changes on disk (saved -> disk):\n")
        .unwrap();
    assert!(live.contains("Modified: parser\n"), "{report}");
    assert!(report.contains("Untracked (name only; include explicitly to commit):\nprivate\n"));
    let saved_diff = ok(cli(project, &["diff", "--saved"]));
    assert!(saved_diff.starts_with("Committed source -> saved source\n"));
    assert!(saved_diff.contains("-original\n+saved\n"));
    let live_diff = ok(cli(project, &["diff"]));
    assert!(live_diff.starts_with("Saved source -> disk (tracked paths only)\n"));
    assert!(live_diff.contains("-saved\n+original\n"));
    let saved_only = ok(cli(project, &["status", "--no-worktree"]));
    assert!(saved_only.contains("Disk not checked (--no-worktree)."));
    assert!(saved_only.contains(saved_section));
    assert!(!saved_only.contains("Changes on disk ("));
    let verbose = ok(cli(project, &["status", "--verbose"]));
    assert!(verbose.contains("Generation: 3\n") && verbose.contains("Unobserved: .avc"));
    assert_eq!(repo.status().unwrap(), draft);
    assert_eq!(counts(&db), before);
    assert_eq!(fs::read(&file).unwrap(), b"original\n");

    let id = Object::Blob(b"original\n".to_vec())
        .id()
        .unwrap()
        .to_bytes()
        .unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload=zeroblob(length) WHERE id=?1",
            [id.as_slice()]
        )
        .unwrap(),
        1
    );
    refused(cli(project, &["status"]), "object hash mismatch");
    refused(
        cli(project, &["status", "--no-worktree"]),
        "object hash mismatch",
    );
    assert_eq!(counts(&db), before);
}

#[test]
fn commit_includes_untracked_paths_without_reading_ignored_outputs_or_using_git() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut repo = Repository::init(root).unwrap();
    fs::create_dir(root.join("generated")).unwrap();
    fs::write(root.join("generated/kept.tmp"), b"base").unwrap();
    fs::write(root.join("removed"), b"base").unwrap();
    repo.capture(
        &CaptureScope::recursive(root, vec![vec![]]).unwrap(),
        0,
        "base-files",
    )
    .unwrap();
    repo.commit("Example", "Base", 1, "base-commit").unwrap();
    fs::remove_file(root.join("removed")).unwrap();
    fs::write(
        root.join("generated/kept.tmp"),
        b"edited even though ignored",
    )
    .unwrap();
    fs::write(root.join("generated/noisy.tmp"), b"ignored output").unwrap();
    fs::create_dir_all(root.join("fresh/sub")).unwrap();
    fs::write(root.join("fresh/.gitignore"), b"!allow.tmp\n/sub/private\n").unwrap();
    fs::write(root.join("fresh/allow.tmp"), b"yes").unwrap();
    fs::write(root.join("fresh/hide.tmp"), b"no").unwrap();
    fs::write(root.join("fresh/sub/private"), b"no").unwrap();
    fs::write(root.join("fresh/sub/visible"), b"yes").unwrap();
    let external = tempfile::NamedTempFile::new().unwrap();
    fs::write(external.path(), b"visible\n").unwrap();
    symlink(external.path(), root.join("fresh/sub/.gitignore")).unwrap();
    fs::create_dir(root.join("build")).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(root.join("build/would-block"))
            .status()
            .unwrap()
            .success()
    );

    let db = Connection::open(root.join(".avc/store.sqlite")).unwrap();
    let before = repo.status().unwrap();
    let totals = counts(&db);
    let git_free = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .env("PATH", root.join("no-git-here"))
            .arg("--repository")
            .arg(root)
            .args(args)
            .output()
            .unwrap()
    };
    let commit = |extra: &[&str]| {
        git_free(
            &[
                &[
                    "--experimental",
                    "commit",
                    "--include-untracked",
                    "--author",
                    "Example",
                    "-m",
                    "All intended paths",
                ][..],
                extra,
            ]
            .concat(),
        )
    };
    fs::write(root.join(".gitignore"), b"\xff").unwrap();
    refused(commit(&[]), "UTF-8 ignore rules");
    refused(commit(&["fresh"]), "omit named paths");
    assert_eq!(counts(&db), totals);
    assert_eq!(repo.status().unwrap(), before);
    fs::write(root.join(".gitignore"), b"/generated/\nbuild/\n*.tmp\n").unwrap();

    let output = ok(commit(&[]));
    let key = output
        .split_ascii_whitespace()
        .find_map(|part| part.strip_prefix("request="))
        .unwrap();
    let Some(avc::repository::Receipt::Selection(receipt)) = repo.receipt(key).unwrap() else {
        panic!("missing worktree commit receipt");
    };
    assert_eq!(receipt.before, before);
    let (selected, engine) = repo.load().unwrap();
    assert_eq!(selected, receipt.after);
    let lookup = |path: &str| {
        engine
            .read(
                selected.root,
                &path
                    .split('/')
                    .map(|name| name.as_bytes().to_vec())
                    .collect::<Vec<_>>(),
            )
            .unwrap()
    };
    for path in [
        ".gitignore",
        "fresh/allow.tmp",
        "fresh/sub/visible",
        "generated/kept.tmp",
    ] {
        assert!(matches!(lookup(path), avc::Entry::File { .. }), "{path}");
    }
    for path in [
        "fresh/hide.tmp",
        "fresh/sub/private",
        "generated/noisy.tmp",
        "build",
        "removed",
        ".avc",
    ] {
        assert_eq!(lookup(path), avc::Entry::Absent, "{path}");
    }
    assert!(matches!(
        lookup("fresh/sub/.gitignore"),
        avc::Entry::Symlink(_)
    ));
    let avc::Entry::File { blob, .. } = lookup("generated/kept.tmp") else {
        unreachable!()
    };
    assert_eq!(
        engine.object(blob).unwrap(),
        &Object::Blob(b"edited even though ignored".to_vec())
    );
    assert!(root.join("build/would-block").exists());
    assert_eq!(
        repo.revision(selected.revision.unwrap()).unwrap().parents,
        [before.revision.unwrap()]
    );
    let witnesses = repo.capture_observation(key).unwrap().unwrap();
    assert!(witnesses.starts_with(b"AVCOBS03\x04"));
    assert_eq!(
        avc::capture::report(&witnesses).unwrap().removed,
        [vec![b"removed".to_vec()]]
    );

    fs::remove_file(root.join("fresh/sub/visible")).unwrap();
    let replay = repo
        .commit_worktree(
            &CaptureScope::including_untracked(root).unwrap(),
            "Example",
            "All intended paths",
            before.generation,
            key,
        )
        .unwrap();
    assert_eq!(replay, receipt);
    assert!(
        repo.commit_worktree(
            &CaptureScope::tracked(root).unwrap(),
            "Example",
            "All intended paths",
            before.generation,
            key
        )
        .is_err()
    );

    fs::write(root.join("fresh/sub/visible"), b"review this version\n").unwrap();
    let saved = ok(git_free(&[
        "--experimental",
        "capture",
        "--include-untracked",
    ]));
    assert!(
        saved.contains("Capture mode: tracked and non-ignored new paths"),
        "{saved}"
    );
    let capture = saved
        .split_ascii_whitespace()
        .find_map(|part| part.strip_prefix("request="))
        .unwrap();
    assert_eq!(repo.status().unwrap().revision, selected.revision);
    fs::write(root.join("fresh/sub/visible"), b"later editor change\n").unwrap();
    let diff = ok(git_free(&["diff", "--text", "--capture", capture]));
    assert!(diff.contains("+review this version"), "{diff}");
    assert!(!diff.contains("later editor change"), "{diff}");
    ok(git_free(&[
        "--experimental",
        "commit",
        "--capture",
        capture,
        "--author",
        "Example",
        "-m",
        "Reviewed capture",
    ]));
    assert_eq!(
        ok(git_free(&["show", "fresh/sub/visible"])),
        "review this version\n"
    );
    assert_eq!(
        fs::read(root.join("fresh/sub/visible")).unwrap(),
        b"later editor change\n"
    );
}

#[test]
fn plain_status_lists_new_names_and_applies_project_ignore_rules_only_to_discovery() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut repo = Repository::init(root).unwrap();
    for path in ["src", "generated"] {
        fs::create_dir(root.join(path)).unwrap();
        fs::write(root.join(path).join("tracked.tmp"), b"base").unwrap();
    }
    let scope = CaptureScope::recursive(root, vec![vec![]]).unwrap();
    repo.capture(&scope, 0, "base").unwrap();
    repo.commit("Example", "Base", 1, "commit").unwrap();

    fs::write(
        root.join(".gitignore"),
        b"build/\n/generated/\n*.tmp\n/root-only\n",
    )
    .unwrap();
    fs::write(root.join("src/.gitignore"), b"!keep.tmp\n/inner\n").unwrap();
    // Rules under an ignored parent cannot make an untracked child visible.
    fs::write(root.join("generated/.gitignore"), b"!show.tmp\n").unwrap();
    for path in ["src/tracked.tmp", "generated/tracked.tmp"] {
        fs::write(root.join(path), b"edited").unwrap();
    }
    for path in [
        "src/keep.tmp",
        "src/hide.tmp",
        "src/root-only",
        "root-only",
        "src/inner",
        "generated/show.tmp",
    ] {
        fs::write(root.join(path), b"new").unwrap();
    }
    for path in ["build", "new-dir"] {
        fs::create_dir(root.join(path)).unwrap();
        assert!(
            Command::new("mkfifo")
                .arg(root.join(path).join("not-inspected"))
                .status()
                .unwrap()
                .success()
        );
    }
    assert!(
        Command::new("mkfifo")
            .arg(root.join("src/new\t\x1b"))
            .status()
            .unwrap()
            .success()
    );
    symlink("build", root.join("src/build")).unwrap(); // directory-only rules do not hide links
    let db = Connection::open(root.join(".avc/store.sqlite")).unwrap();
    let before = counts(&db);
    let state = repo.status().unwrap();
    let report = ok(cli(root, &["status"]));
    assert!(
        report.contains("Modified: generated/tracked.tmp\n"),
        "{report}"
    );
    assert!(report.contains("Modified: src/tracked.tmp\n"), "{report}");
    let (_, new_names) = report
        .split_once("Untracked (name only; include explicitly to commit):\n")
        .unwrap();
    assert_eq!(
        new_names,
        ".gitignore\nnew-dir/\nsrc/.gitignore\nsrc/build\nsrc/keep.tmp\nsrc/new\\t\\x1b\nsrc/root-only\n"
    );
    assert_eq!(counts(&db), before);
    assert_eq!(repo.status().unwrap(), state);

    // A symlinked rule file is not loaded. Tracked-only also avoids loading a
    // malformed rule file and still reports tracked changes.
    fs::remove_file(root.join("src/.gitignore")).unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    fs::write(outside.path(), b"root-only\n").unwrap();
    symlink(outside.path(), root.join("src/.gitignore")).unwrap();
    let report = ok(cli(root, &["status"]));
    assert!(report.contains("src/root-only\n"), "{report}");
    assert!(!report.contains("src/keep.tmp"), "{report}");
    fs::write(root.join(".gitignore"), b"\xff").unwrap();
    refused(cli(root, &["status"]), "UTF-8 ignore rules");
    let tracked = ok(cli(root, &["status", "--tracked"]));
    assert!(tracked.contains("Modified: src/tracked.tmp"), "{tracked}");
    assert!(!tracked.contains("Untracked ("), "{tracked}");
    assert_eq!(counts(&db), before);
    assert_eq!(repo.status().unwrap(), state);

    ok(cli(
        root,
        &[
            "--experimental",
            "commit",
            "--author",
            "Example",
            "-m",
            "Explicit",
            "src/hide.tmp",
        ],
    ));
    assert_eq!(ok(cli(root, &["show", "src/hide.tmp"])), "new");
    assert!(!cli(root, &["show", "src/keep.tmp"]).status.success());
}

#[test]
fn worktree_status_refuses_partial_or_corrupt_observation_instead_of_reporting_clean() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let mut repo = Repository::init(project).unwrap();
    for name in ["chosen", "off-path"] {
        fs::write(project.join(name), name).unwrap();
    }
    let scope = CaptureScope::recursive(project, vec![vec![]]).unwrap();
    let saved = repo.capture(&scope, 0, "base").unwrap().after;
    let whole = ok(cli(project, &["status", "--worktree"]));
    assert!(whole.contains("Scope: .\n"));
    assert!(whole.contains("Unobserved: .avc"));
    assert!(whole.contains("No differences in observed scopes."));
    refused(cli(project, &["status", "--worktree", "typo"]), "untracked");
    refused(
        cli(project, &["status", "--worktree", ".avc"]),
        "administrative basename",
    );
    fs::hard_link(project.join("chosen"), project.join("alias")).unwrap();
    refused(
        cli(project, &["status", "--worktree", "chosen"]),
        "hardlink",
    );
    fs::remove_file(project.join("alias")).unwrap();
    assert_eq!(saved, repo.status().unwrap());

    let db = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let before = counts(&db);
    let id = Object::Blob(b"off-path".to_vec())
        .id()
        .unwrap()
        .to_bytes()
        .unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload=zeroblob(length) WHERE id=?1",
            [id.as_slice()]
        )
        .unwrap(),
        1
    );
    refused(
        cli(project, &["status", "--worktree", "chosen"]),
        "object hash mismatch",
    );
    refused(
        cli(project, &["status", "--worktree", "--tracked"]),
        "object hash mismatch",
    );
    assert_eq!(counts(&db), before);
    refused(
        cli(
            project,
            &[
                "--experimental",
                "capture",
                "--tracked",
                "--expected-generation",
                "1",
                "--request-key",
                "damaged",
            ],
        ),
        "object hash mismatch",
    );
    assert_eq!(counts(&db), before);
    assert_eq!(saved, repo.status().unwrap());
    assert_eq!(fs::read(project.join("chosen")).unwrap(), b"chosen");
}
