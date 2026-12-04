#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{
    Id, Object,
    repository::{CaptureScope, Repository, ScopedLiveReview},
};
use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::FileTypeExt,
    path::Path,
    process::{Command, Output},
};

fn cli(project: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_avc"));
    cmd.arg("--repository").arg(project);
    cmd
}

fn diff(project: &Path, before: Id, after: Id, options: &[&str]) -> Output {
    cli(project)
        .arg("diff")
        .args([before.to_string(), after.to_string()])
        .args(options)
        .output()
        .unwrap()
}

fn capture_diff(project: &Path, key: &str, options: &[&str]) -> Output {
    cli(project)
        .args(["diff", "--capture", key])
        .args(options)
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

#[test]
fn reviews_exact_captured_lines_without_reading_later_edits_or_rendering_terminal_controls() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let mut repo = Repository::init(project).unwrap();
    let scope = CaptureScope::recursive(project, vec![vec![]]).unwrap();
    fs::write(project.join("text"), b"prefix\nold\nlast\n").unwrap();
    fs::write(project.join("binary"), b"private\0bytes").unwrap();
    repo.capture(&scope, 0, "base").unwrap();
    let before = repo
        .commit("Example <example@example.test>", "Base", 1, "authored-base")
        .unwrap()
        .after;
    fs::write(
        project.join("text"),
        b"prefix\ncaptured\t\x1b[31m\r\nlast\n",
    )
    .unwrap();
    fs::write(project.join("binary"), b"changed\0bytes").unwrap();
    fs::create_dir(project.join("sub")).unwrap();
    fs::write(project.join("sub/added"), b"no ending").unwrap();
    let after = repo
        .capture(&scope, before.generation, "captured")
        .unwrap()
        .after;
    let before = before.root;
    fs::write(project.join("text"), b"later live edit\n").unwrap();

    let typed = ok(diff(project, before, after.root, &[]));
    assert!(!typed.contains("@@") && !typed.contains("sub/added"));
    let review = ok(diff(project, before, after.root, &["--text"]));
    assert!(review.contains("binary\tfile "));
    assert!(review.contains("Text review omitted: binary or non-UTF-8 content"));
    assert!(review.contains("sub\tabsent -> directory "));
    assert!(review.contains("sub/added\tabsent -> file "));
    assert!(review.contains("@@ -0,0 +1,1 @@\n+no ending\n\\ No line ending\n"));
    let reversed = ok(diff(project, after.root, before, &["--text"]));
    assert!(
        reversed.contains("sub/added\tfile ")
            && reversed.contains("-no ending\n\\ No line ending\n")
    );
    assert!(
        review.contains("@@ -2,1 +2,1 @@\n-old\n+captured\\t\\u{1b}[31m\\r\\n\n"),
        "{review}"
    );
    assert!(!review.contains('\x1b'));
    assert!(!review.contains("later live edit") && !review.contains("private"));
    assert_eq!(ok(capture_diff(project, "captured", &["--text"])), review);
    assert_eq!(
        ok(cli(project).args(["diff", "--saved"]).output().unwrap()),
        format!("Committed source -> saved source\n{review}")
    );

    assert!(
        Command::new("mkfifo")
            .arg(project.join("private-pipe"))
            .status()
            .unwrap()
            .success()
    );
    fs::write(project.join("new-file"), b"explicit addition\n").unwrap();
    let live = ok(cli(project).arg("diff").output().unwrap());
    assert!(live.contains("+later live edit\n"), "{live}");
    assert!(!live.contains("private-pipe") && !live.contains("new-file"));
    let addition = ok(cli(project)
        .args(["diff", "--path", "new-file"])
        .output()
        .unwrap());
    assert!(addition.contains("+explicit addition\n"), "{addition}");
    assert!(!addition.contains("later live edit"));

    let leaf = ok(diff(
        project,
        before,
        after.root,
        &["--text", "--path", "sub/added"],
    ));
    assert!(leaf.starts_with("sub/added\tabsent -> file "));
    assert!(leaf.contains("@@ -0,0 +1,1 @@\n+no ending\n\\ No line ending\n"));
    assert!(!leaf.contains("binary"));
    assert_eq!(
        ok(capture_diff(
            project,
            "captured",
            &["--text", "--path", "sub/added"]
        )),
        leaf
    );
    assert_eq!(repo.status().unwrap(), after);
    assert_eq!(
        fs::read(project.join("text")).unwrap(),
        b"later live edit\n"
    );

    let db = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let damaged = Object::Blob(b"private\0bytes".to_vec())
        .id()
        .unwrap()
        .to_bytes()
        .unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload=zeroblob(length) WHERE id=?1",
            [damaged.as_slice()]
        )
        .unwrap(),
        1
    );
    for status in [
        diff(project, before, after.root, &["--text", "--path", "text"]),
        capture_diff(project, "captured", &["--text", "--path", "text"]),
        cli(project)
            .args(["diff", "--saved", "--path", "text"])
            .output()
            .unwrap(),
    ] {
        assert!(!status.status.success());
        assert!(status.stdout.is_empty());
        assert!(String::from_utf8_lossy(&status.stderr).contains("object hash mismatch"));
    }
    // Damage a right-only blob instead. Reviewing an unrelated path, or
    // comparing that same source to itself, must still qualify the full root.
    db.execute(
        "UPDATE objects SET payload=?1 WHERE id=?2",
        [b"private\0bytes".as_slice(), damaged.as_slice()],
    )
    .unwrap();
    let added = Object::Blob(b"no ending".to_vec())
        .id()
        .unwrap()
        .to_bytes()
        .unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload=zeroblob(length) WHERE id=?1",
            [added.as_slice()]
        )
        .unwrap(),
        1
    );
    for status in [
        diff(project, before, after.root, &["--text", "--path", "text"]),
        diff(
            project,
            after.root,
            after.root,
            &["--text", "--path", "text"],
        ),
        cli(project)
            .args(["diff", "--path", "text"])
            .output()
            .unwrap(),
        cli(project).arg("diff").output().unwrap(),
    ] {
        assert!(!status.status.success());
        assert!(status.stdout.is_empty());
        assert!(String::from_utf8_lossy(&status.stderr).contains("object hash mismatch"));
    }
}

#[test]
fn commit_review_pins_authored_bytes_without_reading_saved_or_live_edits() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let mut repo = Repository::init(project).unwrap();
    let review = |flags: &[&str]| {
        cli(project)
            .args(["diff", "--commit"])
            .args(flags)
            .output()
            .unwrap()
    };
    let unborn = review(&[]);
    assert!(!unborn.status.success() && unborn.stdout.is_empty());
    assert!(String::from_utf8_lossy(&unborn.stderr).contains("no commits yet"));
    let conflicting = review(&["--saved"]);
    assert!(!conflicting.status.success() && conflicting.stdout.is_empty());

    let author = "Reviewer <reviewer@example.test>";
    let scope = CaptureScope::recursive(project, vec![vec![]]).unwrap();
    let text = project.join("text");
    fs::write(&text, b"original\n").unwrap();
    fs::write(project.join("unchanged"), b"outside review path\n").unwrap();
    let saved = repo.capture(&scope, 0, "save-first").unwrap().after;
    let first = repo
        .commit(author, "first", saved.generation, "first")
        .unwrap()
        .after;
    let first_id = first.revision.unwrap();
    let initial = ok(review(&["--path", "text"]));
    assert!(initial.starts_with(&format!("Empty source -> initial commit {first_id}\n")));
    assert!(initial.contains("+original\n"));

    fs::write(&text, b"authored\n").unwrap();
    let saved = repo
        .capture(&scope, first.generation, "save-second")
        .unwrap()
        .after;
    assert_eq!(ok(review(&["--path", "text"])), initial);
    let second = repo
        .commit(author, "second", saved.generation, "second")
        .unwrap()
        .after;
    let second_id = second.revision.unwrap();
    fs::write(&text, b"saved but not authored\n").unwrap();
    let selected = repo
        .capture(&scope, second.generation, "save-later")
        .unwrap()
        .after;
    fs::remove_file(&text).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&text)
            .status()
            .unwrap()
            .success()
    );

    let explicit = ok(diff(
        project,
        first.root,
        second.root,
        &["--path", "text", "--text"],
    ));
    assert!(explicit.contains("-original\n+authored\n"));
    assert_eq!(
        ok(review(&["--path", "text"])),
        format!("First parent {first_id} -> commit {second_id}\n{explicit}")
    );
    assert_eq!(
        ok(review(&[&first_id.to_string(), "--path", "text"])),
        initial
    );
    assert_eq!(repo.status().unwrap(), selected);
    assert!(fs::symlink_metadata(&text).unwrap().file_type().is_fifo());

    let db = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let damaged = Object::Blob(b"outside review path\n".to_vec())
        .id()
        .unwrap()
        .to_bytes()
        .unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE objects SET payload=zeroblob(length) WHERE id=?1",
            [damaged.as_slice()]
        )
        .unwrap(),
        1
    );
    let corrupt = review(&["--path", "text"]);
    assert!(!corrupt.status.success() && corrupt.stdout.is_empty());
    assert!(String::from_utf8_lossy(&corrupt.stderr).contains("object hash mismatch"));
}

#[test]
fn named_live_review_matches_the_same_retained_comparison() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let mut repo = Repository::init(&root).unwrap();
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("removed"), b"removed line\n").unwrap();
    fs::write(dir.join("replaced"), b"old leaf\n").unwrap();
    fs::write(root.join("copy-from"), b"retained line\n").unwrap();
    let base = repo
        .capture(
            &CaptureScope::recursive(&root, vec![vec![]]).unwrap(),
            0,
            "base",
        )
        .unwrap()
        .after;
    fs::remove_file(dir.join("removed")).unwrap();
    let replaced = dir.join("replaced");
    fs::remove_file(&replaced).unwrap();
    fs::create_dir(&replaced).unwrap();
    fs::write(replaced.join("fresh"), b"new line\n").unwrap();
    fs::write(dir.join("copy"), b"retained line\n").unwrap();
    let modified = fs::metadata(&dir).unwrap().modified().unwrap();
    let live = ok(cli(&root)
        .env("TMPDIR", &dir)
        .args(["diff", "--path", "src"])
        .output()
        .unwrap());
    assert_eq!(repo.status().unwrap(), base);
    assert_eq!(fs::metadata(&dir).unwrap().modified().unwrap(), modified);
    for fragment in [
        "-removed line\n",
        "-old leaf\n",
        "+retained line\n",
        "+new line\n",
    ] {
        assert!(live.contains(fragment), "{live}");
    }
    let path = [b"src".to_vec()];
    let (review, _) = ScopedLiveReview::open(&root, &path).unwrap();
    let fresh = Object::Blob(b"new line\n".to_vec()).id().unwrap();
    fs::write(replaced.join("fresh"), b"unseen later save\n").unwrap();
    assert_eq!(review.file_bytes(fresh).unwrap().as_ref(), b"new line\n");
    fs::write(replaced.join("fresh"), b"new line\n").unwrap();
    let scope = CaptureScope::recursive_removing_missing(&root, vec![path.to_vec()]).unwrap();
    let captured = repo.capture(&scope, base.generation, "capture").unwrap();
    assert_eq!(
        live.strip_prefix("Saved source -> disk\n").unwrap(),
        ok(diff(
            &root,
            base.root,
            captured.after.root,
            &["--text", "--path", "src"]
        ))
    );
}

#[test]
fn live_review_spills_large_edits_without_changing_workspace_or_observed_bytes() {
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    let scratch = fixture.path().join("scratch");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&scratch).unwrap();
    let mut repo = Repository::init(&project).unwrap();
    for name in ["asset", "alias", "text"] {
        fs::write(project.join(name), b"old\n").unwrap();
    }
    let scope = CaptureScope::recursive(&project, vec![vec![]]).unwrap();
    let base = repo.capture(&scope, 0, "base").unwrap().after;
    let bytes = vec![0; 9 * 1024 * 1024];
    let id = Object::Blob(bytes.clone()).id().unwrap();
    for name in ["asset", "alias"] {
        fs::write(project.join(name), &bytes).unwrap();
    }
    fs::write(project.join("text"), b"new\n").unwrap();
    let directory_mtime = fs::metadata(&project).unwrap().modified().unwrap();
    let output = ok(cli(&project)
        .env("TMPDIR", &scratch)
        .arg("diff")
        .output()
        .unwrap());
    assert_eq!(
        output.matches("exceeds the text review size limit").count(),
        2
    );
    assert!(output.contains("-old\n+new\n"));
    assert_eq!(fs::read_dir(scratch).unwrap().count(), 0);

    let inside = cli(&project)
        .env("TMPDIR", &project)
        .arg("diff")
        .output()
        .unwrap();
    assert!(!inside.status.success());
    assert!(inside.stdout.is_empty());
    assert!(String::from_utf8_lossy(&inside.stderr).contains("TMPDIR outside the workspace"));
    assert_eq!(
        fs::metadata(&project).unwrap().modified().unwrap(),
        directory_mtime
    );
    assert_eq!(repo.status().unwrap(), base);

    let (review, changes) = ScopedLiveReview::tracked(&project).unwrap();
    assert_eq!(changes.len(), 3);
    fs::write(project.join("asset"), b"later edit\n").unwrap();
    assert_eq!(review.file_len(id).unwrap(), bytes.len());
    assert_eq!(review.file_bytes(id).unwrap(), bytes);
    fs::write(project.join("asset"), &bytes).unwrap();
    let after = repo
        .capture(&scope, base.generation, "changed")
        .unwrap()
        .after;
    assert_eq!(
        output
            .strip_prefix("Saved source -> disk (tracked paths only)\n")
            .unwrap(),
        ok(diff(&project, base.root, after.root, &["--text"]))
    );
}

#[test]
fn whole_live_review_preserves_tracked_and_explicit_root_scopes() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let mut repo = Repository::init(project).unwrap();
    fs::write(project.join("changed"), b"old line\n").unwrap();
    fs::write(project.join("alias"), b"old line\n").unwrap();
    fs::write(project.join("removed"), b"removed line\n").unwrap();
    let initial = CaptureScope::recursive(project, vec![vec![]]).unwrap();
    let base = repo.capture(&initial, 0, "base").unwrap().after;
    fs::write(project.join("changed"), b"new line\n").unwrap();
    fs::remove_file(project.join("removed")).unwrap();
    fs::write(project.join("new"), b"untracked line\n").unwrap();

    let tracked = ok(cli(project).arg("diff").output().unwrap());
    assert!(tracked.contains("-old line\n+new line\n"), "{tracked}");
    assert!(tracked.contains("-removed line\n"), "{tracked}");
    assert!(!tracked.contains("untracked line") && !tracked.contains("alias\t"));
    let whole = ok(cli(project).args(["diff", "--path", "."]).output().unwrap());
    assert!(whole.contains("+untracked line\n"), "{whole}");
    assert_eq!(repo.status().unwrap(), base);

    let removal = CaptureScope::recursive_removing_missing(project, vec![vec![]]).unwrap();
    let after = repo
        .capture(&removal, base.generation, "whole")
        .unwrap()
        .after;
    assert_eq!(
        whole.strip_prefix("Saved source -> disk\n").unwrap(),
        ok(diff(project, base.root, after.root, &["--text"]))
    );
}

#[test]
fn directory_type_replacements_show_both_sides_and_bound_expansion_across_roots() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let mut repo = Repository::init(project).unwrap();
    let scope = CaptureScope::recursive_removing_missing(project, vec![vec![]]).unwrap();
    let path = project.join("replaced");
    fs::write(&path, b"old leaf\n").unwrap();
    let before = repo.capture(&scope, 0, "before").unwrap().after;
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    fs::write(path.join("inside"), b"new descendant\n").unwrap();
    let replaced = repo.capture(&scope, 1, "replaced").unwrap().after;
    let new_dir = ok(diff(project, before.root, replaced.root, &["--text"]));
    assert!(
        new_dir.contains("-old leaf\n") && new_dir.contains("+new descendant\n"),
        "{new_dir}"
    );
    let back = ok(diff(project, replaced.root, before.root, &["--text"]));
    assert!(
        back.contains("+old leaf\n") && back.contains("-new descendant\n"),
        "{back}"
    );

    let wide = project.join("wide");
    fs::create_dir(&wide).unwrap();
    for index in 0..=4096 {
        fs::write(
            wide.join(format!("file-{index:04}")),
            b"visible if scoped\n",
        )
        .unwrap();
    }
    let complete = repo.capture(&scope, 2, "wide").unwrap().after;
    let bounded = ok(diff(project, replaced.root, complete.root, &["--text"]));
    assert!(bounded.contains("wide\tabsent -> directory "), "{bounded}");
    assert!(
        bounded.contains("Directory review omitted: 4096-binding expansion limit"),
        "{bounded}"
    );
    assert!(!bounded.contains("wide/file-0000"), "{bounded}");
    let narrowed = ok(diff(
        project,
        replaced.root,
        complete.root,
        &["--text", "--path", "wide/file-0000"],
    ));
    assert!(
        narrowed.contains("wide/file-0000\tabsent -> file ")
            && narrowed.contains("+visible if scoped\n"),
        "{narrowed}"
    );
}

#[test]
fn capture_key_reviews_and_authors_the_exact_selection_without_copying_roots_or_generation() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let mut repo = Repository::init(project).unwrap();
    let scope = CaptureScope::recursive(project, vec![vec![]]).unwrap();
    let file = project.join("draft");
    fs::write(&file, b"original\n").unwrap();
    fs::write(project.join("other"), b"earlier captured work\n").unwrap();
    let base = repo.capture(&scope, 0, "base").unwrap().after;
    fs::write(&file, b"reviewed\n").unwrap();
    let saved = repo.capture(&scope, 1, "saved").unwrap().after;
    let review = ok(capture_diff(project, "saved", &["--text"]));
    assert!(review.contains("+reviewed\n"), "{review}");
    assert!(review.contains("+earlier captured work\n"), "{review}");
    assert!(!review.contains("original"));
    assert_ne!(
        ok(diff(project, base.root, saved.root, &["--text"])),
        review
    );
    fs::write(&file, b"later live edit\n").unwrap();

    assert!(
        !diff(project, base.root, saved.root, &["--capture", "saved"])
            .status
            .success()
    );
    assert!(
        !cli(project)
            .arg("diff")
            .arg(base.root.to_string())
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        !diff(project, base.root, saved.root, &["--saved"])
            .status
            .success()
    );
    assert!(
        !capture_diff(project, "saved", &["--saved"])
            .status
            .success()
    );
    let commit = |key: &str, selector: &[&str]| {
        cli(project)
            .arg("--experimental")
            .args([
                "commit",
                "--request-key",
                key,
                "--author",
                "Example <example@example.test>",
                "-m",
                "Exact draft",
            ])
            .args(selector)
            .output()
            .unwrap()
    };
    for selector in [
        &[][..],
        &["--capture", "saved", "--expected-generation", "2"][..],
    ] {
        assert!(!commit("invalid", selector).status.success());
    }
    let missing = commit("unknown", &["--capture", "no-such-capture"]);
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("requires a committed capture receipt")
    );
    assert_eq!(repo.status().unwrap(), saved);
    assert!(
        repo.receipt("invalid").unwrap().is_none() && repo.receipt("unknown").unwrap().is_none()
    );

    let authored = ok(commit("authored", &["--capture", "saved"]));
    let head = repo.status().unwrap();
    assert_eq!(head.root, saved.root);
    assert_eq!(
        repo.revision(head.revision.unwrap()).unwrap().root,
        saved.root
    );
    assert_eq!(fs::read(&file).unwrap(), b"later live edit\n");

    // Even if the same bytes are selected again, the reviewed generation is stale.
    fs::write(&file, b"reviewed\n").unwrap();
    let current = repo
        .capture(&scope, head.generation, "again")
        .unwrap()
        .after;
    assert_eq!(current.root, saved.root);
    let stale = commit("stale", &["--capture", "saved"]);
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("stale"));
    assert!(repo.receipt("stale").unwrap().is_none());
    assert_eq!(repo.status().unwrap(), current);
    assert_eq!(ok(commit("authored", &["--capture", "saved"])), authored);
    assert_eq!(
        ok(commit("authored", &["--expected-generation", "2"])),
        authored
    );
    assert_eq!(ok(capture_diff(project, "saved", &["--text"])), review);

    for key in ["no-such-capture", "authored"] {
        let invalid = capture_diff(project, key, &["--text"]);
        assert!(!invalid.status.success());
        assert!(invalid.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&invalid.stderr)
                .contains("requires a committed capture receipt")
        );
    }
}
