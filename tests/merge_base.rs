#![cfg(unix)]

use avc::{
    Id,
    repository::{Error, Repository},
};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn avc(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_avc"))
        .arg("--repository")
        .arg(dir)
        .args(args)
        .output()
        .unwrap()
}

fn stdout(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn refused(output: Output, reason: &str) -> String {
    assert!(
        !output.status.success() && output.stdout.is_empty(),
        "{output:?}"
    );
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(err.contains(reason), "{err}");
    err
}

fn field<'a>(line: &'a str, key: &str) -> &'a str {
    line.lines()
        .next()
        .unwrap()
        .split_ascii_whitespace()
        .filter_map(|field| field.split_once('='))
        .find_map(|(k, value)| (k == key).then_some(value))
        .unwrap()
}

#[test]
fn cli_resolves_pinned_roots_then_composes_reviews_and_authors_native_merge() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let run = |args: &[&str]| stdout(avc(dir, args));
    let capture = |path: &str, generation: &str, key: &str| {
        run(&[
            "--experimental",
            "capture",
            path,
            "--expected-generation",
            generation,
            "--request-key",
            key,
        ])
    };
    let commit = |generation: &str, key: &str| {
        run(&[
            "--experimental",
            "commit",
            "--author",
            "Example <example@test.invalid>",
            "-m",
            key,
            "--expected-generation",
            generation,
            "--request-key",
            key,
        ])
    };
    let select = |revision: &str, generation: &str, key: &str| {
        run(&[
            "--experimental",
            "history",
            "select",
            "--revision",
            revision,
            "--expected-generation",
            generation,
            "--request-key",
            key,
        ]);
    };
    run(&["--experimental", "init"]);
    fs::write(dir.join("shared"), b"shared\n").unwrap();
    capture("shared", "0", "shared");
    let base = commit("1", "base");
    fs::write(dir.join("left"), b"left\x00\xff").unwrap();
    capture("left", "2", "left-file");
    let left = commit("3", "left");
    select(field(&base, "revision"), "4", "from-base");
    fs::write(dir.join("right"), b"right\r\n").unwrap();
    capture("right", "5", "right-file");
    let right = commit("6", "right");
    let left_id = field(&left, "revision");
    let right_id = field(&right, "revision");
    select(left_id, "7", "onto-left");

    let before = run(&["status"]);
    let roots = run(&["history", "merge-base", left_id, right_id]);
    assert_eq!(
        roots,
        format!(
            "base-revision={} base-root={} left-root={} right-root={}\n",
            field(&base, "revision"),
            field(&base, "root"),
            field(&left, "root"),
            field(&right, "root")
        )
    );
    assert_eq!(run(&["status"]), before);
    refused(
        avc(
            dir,
            &["history", "merge-base", field(&base, "root"), right_id],
        ),
        "two exact revision IDs",
    );

    // The existing mutating command retains its exact generation and full
    // source validation; ancestry lookup did not compose or select anything.
    let merge_with = |generation: &str| {
        avc(
            dir,
            &[
                "--experimental",
                "source",
                "merge",
                field(&roots, "base-root"),
                field(&roots, "left-root"),
                field(&roots, "right-root"),
                "--expected-generation",
                generation,
                "--request-key",
                "compose",
            ],
        )
    };
    refused(merge_with("7"), "stale selection");
    assert_eq!(run(&["status"]), before);
    fs::write(dir.join("left"), b"newer live edit").unwrap();
    let candidate = stdout(merge_with("8"));
    assert_eq!(field(&candidate, "revision"), left_id);
    assert_eq!(field(&candidate, "generation"), "9");
    assert!(run(&["diff", field(&left, "root"), field(&candidate, "root")]).contains("right"));
    let merged = run(&[
        "--experimental",
        "commit",
        "--merge-parent",
        right_id,
        "--author",
        "Example <example@test.invalid>",
        "-m",
        "Explicit native merge",
        "--expected-generation",
        "9",
        "--request-key",
        "merge",
    ]);
    let repo = Repository::open(dir).unwrap();
    let revision = repo
        .revision(field(&merged, "revision").parse().unwrap())
        .unwrap();
    assert_eq!(
        revision.parents,
        [left_id.parse::<Id>().unwrap(), right_id.parse().unwrap()]
    );
    assert_eq!(revision.root.to_string(), field(&candidate, "root"));
    let show = |path: &str| {
        let out = avc(dir, &["show", path]);
        assert!(out.status.success(), "{out:?}");
        out.stdout
    };
    assert_eq!(show("shared"), b"shared\n");
    assert_eq!(show("left"), b"left\x00\xff");
    assert_eq!(show("right"), b"right\r\n");
    assert_eq!(fs::read(dir.join("left")).unwrap(), b"newer live edit");
}

fn author(repo: &mut Repository, key: &str) -> Id {
    let generation = repo.status().unwrap().generation;
    repo.commit("Example <example@test.invalid>", key, generation, key)
        .unwrap()
        .after
        .revision
        .unwrap()
}

#[test]
fn reaches_second_parents_and_refuses_criss_cross_without_collapsing_equal_source() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path();
    let mut repo = Repository::init(path).unwrap();
    let base = author(&mut repo, "base");
    let left = author(&mut repo, "left");
    repo.select_revision(base, 2, "fork").unwrap();
    let right = author(&mut repo, "right");
    let merge_right = repo
        .commit_merge(
            left,
            "Example <example@test.invalid>",
            "right first",
            4,
            "merge-right",
        )
        .unwrap()
        .after
        .revision
        .unwrap();
    repo.select_revision(left, 5, "select-left").unwrap();
    let merge_left = repo
        .commit_merge(
            right,
            "Example <example@test.invalid>",
            "left first",
            6,
            "merge-left",
        )
        .unwrap()
        .after
        .revision
        .unwrap();
    assert_eq!(repo.merge_base(merge_right, left).unwrap().revision, left);
    assert_eq!(repo.merge_base(left, left).unwrap().revision, left);
    assert_eq!(repo.merge_base(left, right).unwrap().revision, base);
    let mut expected = vec![left, right];
    expected.sort_unstable();
    assert!(
        matches!(repo.merge_base(merge_left, merge_right), Err(Error::AmbiguousMergeBase(ids)) if ids == expected)
    );
    let (a, b) = (merge_left.to_string(), merge_right.to_string());
    let args = ["history", "merge-base", &a, &b];
    let err = refused(
        avc(path, &args),
        "ambiguous merge base (2 best common revisions)",
    );
    assert!(expected.iter().all(|id| err.contains(&id.to_string())));

    // With this pair, right is reachable only through a second parent.
    let db = rusqlite::Connection::open(path.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("DROP TRIGGER objects_no_update").unwrap();
    db.execute(
        "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
        [right.to_bytes().unwrap().as_slice()],
    )
    .unwrap();
    refused(
        avc(path, &["history", "merge-base", &a, &left.to_string()]),
        "object hash mismatch",
    );
}

#[test]
fn unrelated_roots_do_not_infer_an_empty_source_base() {
    let tmp = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(tmp.path()).unwrap();
    let left = author(&mut repo, "first");
    repo.undo("first", 1, "undo").unwrap();
    let right = author(&mut repo, "independent");
    assert_eq!(
        repo.revision(left).unwrap().root,
        repo.revision(right).unwrap().root
    );
    assert!(matches!(
        repo.merge_base(left, right),
        Err(Error::NoMergeBase)
    ));
    refused(
        avc(
            tmp.path(),
            &[
                "history",
                "merge-base",
                &left.to_string(),
                &right.to_string(),
            ],
        ),
        "no common revision",
    );
}

#[test]
fn a_git_anchor_with_opaque_parents_is_not_a_native_history_root() {
    let tmp = tempfile::tempdir().unwrap();
    let git_dir = tmp.path().join("local.git");
    let git = |args: &[&str]| {
        stdout(
            Command::new("git")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("GIT_ALLOW_PROTOCOL", "")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Example")
                .env("GIT_AUTHOR_EMAIL", "example@test.invalid")
                .env("GIT_COMMITTER_NAME", "Example")
                .env("GIT_COMMITTER_EMAIL", "example@test.invalid")
                .current_dir(tmp.path())
                .args(["-c", "core.hooksPath=/dev/null", "--git-dir"])
                .arg(&git_dir)
                .args(args)
                .output()
                .unwrap(),
        )
        .trim_end()
        .to_owned()
    };
    git(&["init", "--bare", "--object-format=sha1"]);
    let tree = git(&["mktree"]);
    let first = git(&["commit-tree", &tree, "-m", "earlier"]);
    let tip = git(&["commit-tree", &tree, "-p", &first, "-m", "imported"]);
    let mut repo = Repository::init(tmp.path()).unwrap();
    let anchor = repo
        .import_git(&git_dir, tip.parse().unwrap(), "import")
        .unwrap()
        .after
        .revision
        .unwrap();
    let child = author(&mut repo, "child");
    assert!(
        matches!(repo.merge_base(anchor, child), Err(Error::IncompleteMergeAncestry(id)) if id == anchor)
    );
    let a = anchor.to_string();
    let b = child.to_string();
    let query = ["history", "merge-base", &a, &b];
    refused(
        avc(tmp.path(), &query),
        "merge ancestry incomplete at Git import anchor",
    );

    let db = rusqlite::Connection::open(tmp.path().join(".avc/store.sqlite")).unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys = OFF; DROP TRIGGER git_origins_no_delete; DELETE FROM git_origins",
    )
    .unwrap();
    refused(avc(tmp.path(), &query), "missing retained Git origin");

    let complete = tmp.path().join("complete");
    fs::create_dir(&complete).unwrap();
    let mut repo = Repository::init(&complete).unwrap();
    let root_anchor = repo
        .import_git(&git_dir, first.parse().unwrap(), "root")
        .unwrap()
        .after
        .revision
        .unwrap();
    let child = author(&mut repo, "child");
    assert_eq!(
        repo.merge_base(root_anchor, child).unwrap().revision,
        root_anchor
    );
}
