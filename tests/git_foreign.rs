//! Stock Git fixtures exercise foreign reads, edits and publication without an AVC store.
use avc::{
    git::{ForeignView, GitObjectKind, GitUnavailable},
    repository::Error,
};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

fn git(dir: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .current_dir(dir)
        .args([
            "-c",
            "protocol.file.allow=always",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    successful(child.wait_with_output().unwrap())
}

fn successful(out: Output) -> Vec<u8> {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap()
}
fn oid(bytes: Vec<u8>) -> String {
    text(bytes).trim_end().to_owned()
}

fn blob(dir: &Path, bytes: &[u8]) -> String {
    oid(git(dir, &["hash-object", "-w", "--stdin"], bytes))
}

fn objects(dir: &Path) -> Vec<u8> {
    git(
        dir,
        &[
            "--no-lazy-fetch",
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
        b"",
    )
}

fn foreign(dir: &Path, repo: &Path, commit: &str, op: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_avc"));
    cmd.current_dir(dir)
        .arg("--repository")
        .arg(dir.join("no-native-store"))
        .args(["git", "foreign", op, "--git-dir"])
        .arg(repo)
        .args(["--commit", commit]);
    cmd
}

fn tree(dir: &Path, listing: &str) -> String {
    oid(git(dir, &["mktree"], listing.as_bytes()))
}

fn thin_clone(root: &Path, origin: &Path, commit: &str) -> PathBuf {
    git(origin, &["config", "uploadpack.allowFilter", "true"], b"");
    git(origin, &["update-ref", "refs/heads/main", commit], b"");
    git(origin, &["symbolic-ref", "HEAD", "refs/heads/main"], b"");
    let thin = root.join("thin");
    git(
        root,
        &[
            "clone",
            "--filter=blob:none",
            "--no-checkout",
            &format!("file://{}", origin.display()),
            thin.to_str().unwrap(),
        ],
        b"",
    );
    thin
}

#[test]
fn blobless_foreign_cli_lists_without_hydration_and_classifies_missing_objects() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let origin = root.join("origin.git");
    git(root, &["init", "--bare", origin.to_str().unwrap()], b"");
    let known = blob(&origin, b"known\0raw\r\n");
    let unseen = blob(&origin, b"must not be downloaded");
    let link = blob(&origin, b"src/[known]");
    let sub = oid(git(
        &origin,
        &["mktree"],
        format!("100755 blob {known}\t[known]\n100644 blob {unseen}\tuntouched\n").as_bytes(),
    ));
    let tree = oid(git(
        &origin,
        &["mktree"],
        format!("040000 tree {sub}\tsrc\n120000 blob {link}\tlink\n").as_bytes(),
    ));
    let commit = oid(git(&origin, &["commit-tree", &tree], b"pinned source\n"));
    let thin = thin_clone(root, &origin, &commit);
    let admin = thin.join(".git");
    let before = objects(&thin);
    for missing in [&known, &unseen, &link] {
        assert!(!text(before.clone()).contains(missing));
    }
    let status = text(successful(
        foreign(root, &admin, &commit, "status").output().unwrap(),
    ));
    assert_eq!(
        status,
        format!(
            "mode=foreign-git commit=sha1:{commit} tree=sha1:{tree} closure=unchecked hydration=disabled\n"
        )
    );
    let listing = text(successful(
        foreign(root, &admin, &commit, "list")
            .arg("src")
            .output()
            .unwrap(),
    ));
    assert_eq!(
        listing,
        format!(
            "mode=foreign-git commit=sha1:{commit} tree=sha1:{sub} child-availability=unchecked\n100755\tsha1:{known}\t[known]\n100644\tsha1:{unseen}\tuntouched\n"
        )
    );
    let missing_blob = foreign(root, &admin, &commit, "show")
        .arg("src/[known]")
        .output()
        .unwrap();
    assert!(!missing_blob.status.success());
    assert!(missing_blob.stdout.is_empty());
    let diagnostic = text(missing_blob.stderr);
    assert!(
        diagnostic.contains(&format!(
            "foreign Git blob sha1:{known} is promised but unavailable offline"
        )),
        "{diagnostic}"
    );
    let absent = foreign(root, &admin, &commit, "show")
        .arg("src/no-such-path")
        .output()
        .unwrap();
    assert!(!absent.status.success());
    assert!(text(absent.stderr).contains("path component not found"));
    assert_eq!(objects(&thin), before, "query changed the object database");
    assert!(!thin.join("src").exists());
    assert!(!root.join("no-native-store").exists());

    // Root descriptors and names are not evidence that all their children are
    // promised. Manufacture an unexpected missing binding in an actual clone.
    let unknown = "1111111111111111111111111111111111111111";
    let bad = oid(git(
        &thin,
        &["--no-lazy-fetch", "mktree", "--missing"],
        format!("100644 blob {unknown}\tbad\n100644 blob {unseen}\tuntouched\n").as_bytes(),
    ));
    let bad_tip = oid(git(&thin, &["commit-tree", &bad], b"unpromised\n"));
    let view = ForeignView::open(&admin, bad_tip.parse().unwrap()).unwrap();
    assert!(
        matches!(view.show(&[b"bad"]), Err(Error::GitObjectUnavailable { oid, kind: GitObjectKind::Blob, availability: GitUnavailable::Unclassified }) if oid == unknown.parse().unwrap())
    );
    assert!(matches!(
        view.show(&[b"untouched"]),
        Err(Error::GitObjectUnavailable {
            availability: GitUnavailable::Promised,
            ..
        })
    ));
    assert!(matches!(
        ForeignView::open(&admin, unknown.parse().unwrap()),
        Err(Error::GitObjectUnavailable {
            kind: GitObjectKind::Commit,
            availability: GitUnavailable::Unclassified,
            ..
        })
    ));

    let incomplete_tree = oid(git(
        &thin,
        &["--no-lazy-fetch", "mktree", "--missing"],
        format!("040000 tree {unknown}\tunloaded\n").as_bytes(),
    ));
    let incomplete_tip = oid(git(
        &thin,
        &["commit-tree", &incomplete_tree],
        b"missing subtree\n",
    ));
    let view = ForeignView::open(&admin, incomplete_tip.parse().unwrap()).unwrap();
    assert!(matches!(
        view.list(&[b"unloaded"]),
        Err(Error::GitObjectUnavailable {
            kind: GitObjectKind::Tree,
            availability: GitUnavailable::Unclassified,
            ..
        })
    ));
    assert_eq!(
        view.list::<&[u8]>(&[]).unwrap().entries[0].oid,
        unknown.parse().unwrap()
    );

    // Only these explicit Git reads hydrate anything. AVC then checks exact
    // bytes without following the symlink or downloading a sibling payload.
    assert_eq!(
        git(&thin, &["cat-file", "blob", &known], b""),
        b"known\0raw\r\n"
    );
    assert_eq!(
        git(&thin, &["cat-file", "blob", &link], b""),
        b"src/[known]"
    );
    let before = objects(&thin);
    assert!(!text(before.clone()).contains(&unseen));
    assert_eq!(
        successful(
            foreign(root, &admin, &commit, "show")
                .arg("src/[known]")
                .output()
                .unwrap()
        ),
        b"known\0raw\r\n"
    );
    assert_eq!(
        successful(
            foreign(root, &admin, &commit, "show")
                .arg("link")
                .output()
                .unwrap()
        ),
        b"src/[known]"
    );
    assert_eq!(objects(&thin), before);
    for malformed in ["link/child", "../src", "/src", "src//[known]"] {
        assert!(
            !foreign(root, &admin, &commit, "show")
                .arg(malformed)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    assert!(
        !foreign(root, &admin, "HEAD", "status")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        !foreign(root, &admin, &commit, "status")
            .arg("--https-auth")
            .output()
            .unwrap()
            .status
            .success()
    );
}

fn edit(root: &Path, admin: &Path, parent: &str, path: &str) -> Command {
    let mut cmd = foreign(root, admin, parent, "edit");
    cmd.args([
        "--author",
        "Fixture <fixture@example.test>",
        "--time-seconds",
        "1700000000",
        "-m",
        "A foreign candidate\n",
        path,
    ]);
    cmd
}

fn candidate(output: Output) -> (String, String) {
    let raw = text(successful(output));
    assert!(raw.starts_with("mode=foreign-git "));
    assert!(raw.trim_end().ends_with("publication=objects-only"));
    let field = |prefix| {
        raw.split_whitespace()
            .find_map(|word| word.strip_prefix(prefix))
            .unwrap()
            .to_owned()
    };
    (field("commit=sha1:"), field("tree=sha1:"))
}

#[test]
fn foreign_edit_reuses_blobless_sibling_oids_and_never_moves_refs() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let origin = root.join("origin.git");
    git(root, &["init", "--bare", origin.to_str().unwrap()], b"");
    let before_bytes = blob(&origin, b"original unavailable bytes");
    let unchanged = blob(&origin, b"untouched unavailable bytes");
    let raw_link = blob(&origin, b"../edit");
    let nested = tree(&origin, &format!("120000 blob {raw_link}\tlink\n"));
    let source = tree(
        &origin,
        &format!(
            "100644 blob {before_bytes}\tedit\n040000 tree {nested}\tsub\n100644 blob {unchanged}\tuntouched\n"
        ),
    );
    let original = tree(
        &origin,
        &format!("040000 tree {source}\tsrc\n100644 blob {unchanged}\tuntouched\n"),
    );
    let parent = oid(git(&origin, &["commit-tree", &original], b"base\n"));
    let thin = thin_clone(root, &origin, &parent);
    let admin = thin.join(".git");
    let before = objects(&thin);
    let ref_before = git(&thin, &["for-each-ref"], b"");
    let payload = b"new foreign bytes\0\xff\r\n";
    let supplier = root.join("provided");
    fs::write(&supplier, payload).unwrap();
    let file = supplier.to_str().unwrap();
    let run_put = |commit: &str, path: &str, expected: &str, experimental| {
        let mut cmd = edit(root, &admin, commit, path);
        if experimental {
            cmd.arg("--experimental");
        }
        cmd.args(["--expect", expected, "--file", file, "--mode", "100755"])
            .output()
            .unwrap()
    };
    let expected = format!("100644:sha1:{before_bytes}");
    assert!(
        !run_put(&parent, "src/edit", &expected, false)
            .status
            .success()
    );
    let stale = run_put(&parent, "src/edit", &format!("100755:{before_bytes}"), true);
    assert!(!stale.status.success());
    assert!(text(stale.stderr).contains("stale Git path binding"));
    assert!(
        !run_put(&parent, "src/edit", "absent", true)
            .status
            .success()
    );
    assert!(
        !run_put(&parent, "new-parent/leaf", "absent", true)
            .status
            .success()
    );
    // Git's admission check rejects .git even with a correct absence witness.
    assert!(
        !run_put(&parent, "src/.git", "absent", true)
            .status
            .success()
    );
    assert_eq!(objects(&thin), before);

    let (edited, root_tree) = candidate(run_put(&parent, "src/edit", &expected, true));
    // Have Git independently compute both affected tree OIDs; oracle writes
    // to the fixture origin, never the partial store being checked.
    let changed_blob = blob(&origin, payload);
    let expected_src = tree(
        &origin,
        &format!(
            "100755 blob {changed_blob}\tedit\n040000 tree {nested}\tsub\n100644 blob {unchanged}\tuntouched\n"
        ),
    );
    let expected_root = tree(
        &origin,
        &format!("040000 tree {expected_src}\tsrc\n100644 blob {unchanged}\tuntouched\n"),
    );
    assert_eq!(root_tree, expected_root);
    assert_eq!(
        oid(git(
            &thin,
            &["--no-lazy-fetch", "show", "-s", "--format=%P", &edited],
            b""
        )),
        parent
    );
    assert_eq!(
        git(
            &thin,
            &["--no-lazy-fetch", "cat-file", "blob", &changed_blob],
            b""
        ),
        payload
    );
    let scanned = text(objects(&thin));
    let before = text(before);
    let before: BTreeSet<_> = before.lines().collect();
    let added: BTreeSet<_> = scanned
        .lines()
        .filter(|oid| !before.contains(oid))
        .collect();
    assert_eq!(
        added,
        BTreeSet::from([
            edited.as_str(),
            root_tree.as_str(),
            changed_blob.as_str(),
            expected_src.as_str()
        ])
    );
    assert_eq!(
        candidate(run_put(&parent, "src/edit", &expected, true)),
        (edited.clone(), root_tree)
    );
    assert!(
        !run_put(&edited, "src/edit", &format!("100755:{changed_blob}"), true)
            .status
            .success()
    );
    assert_eq!(text(objects(&thin)), scanned);

    let (added, _) = candidate(run_put(&edited, "src/sub.c", "absent", true));
    let git_listing = text(git(
        &thin,
        &["--no-lazy-fetch", "ls-tree", &format!("{added}:src")],
        b"",
    ));
    let names: Vec<_> = git_listing
        .lines()
        .map(|line| line.split_once('\t').unwrap().1)
        .collect();
    assert_eq!(names, ["edit", "sub.c", "sub", "untouched"]);
    let remove = |path: &str, mode: &str| {
        edit(root, &admin, &added, path)
            .args(["--experimental", "--expect", mode, "--remove"])
            .output()
            .unwrap()
    };
    assert!(
        !remove("src/sub", &format!("40000:{nested}"))
            .status
            .success()
    );
    let (removed, _) = candidate(remove("src/sub/link", &format!("120000:{raw_link}")));
    let empty = oid(git(&origin, &["mktree"], b""));
    let listing = text(git(
        &thin,
        &["--no-lazy-fetch", "ls-tree", &format!("{removed}:src")],
        b"",
    ));
    assert!(listing.contains(&format!("040000 tree {empty}\tsub\n")));
    let final_objects = text(objects(&thin));
    for missing in [&before_bytes, &unchanged, &raw_link] {
        assert!(!final_objects.lines().any(|oid| oid == missing));
    }
    assert_eq!(git(&thin, &["for-each-ref"], b""), ref_before);
    assert!(!admin.join("index").exists());
    assert!(!thin.join("src").exists());
    assert!(!root.join("no-native-store").exists());
}

fn push(root: &Path, source: &Path, commit: &str, target: &Path, old: &str) -> Command {
    let mut cmd = foreign(root, source, commit, "push");
    cmd.arg("--to")
        .arg(target)
        .args(["--branch", "refs/heads/main", "--expected-commit", old]);
    cmd
}

fn refused(out: Output, reason: &str) {
    assert!(!out.status.success(), "{}", text(out.stdout));
    let stderr = text(out.stderr);
    assert!(stderr.contains(reason), "{stderr}");
}

#[test]
fn foreign_push_transfers_exact_candidate_from_blobless_clone() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let origin = root.join("origin.git");
    git(root, &["init", "--bare", origin.to_str().unwrap()], b"");
    let old_blob = blob(&origin, b"old file");
    let sibling_bytes = b"opaque sibling\0\xff\r\n";
    let sibling = blob(&origin, sibling_bytes);
    let link = blob(&origin, b"../note");
    let sub = tree(&origin, &format!("120000 blob {link}\tlink\n"));
    let nested = tree(
        &origin,
        &format!("100644 blob {old_blob}\tnote\n040000 tree {sub}\tsub\n"),
    );
    let gitlink = "1111111111111111111111111111111111111111";
    let base_tree = tree(
        &origin,
        &format!(
            "160000 commit {gitlink}\tmodule\n040000 tree {nested}\tsrc\n100644 blob {sibling}\tuntouched\n"
        ),
    );
    let old = oid(git(&origin, &["commit-tree", &base_tree], b"base\n"));
    let thin = thin_clone(root, &origin, &old);
    let admin = thin.join(".git");
    // The clone's promisor is no longer reachable. The receiver already has
    // these bytes independently of anything in the clone.
    let receiver = root.join("receiver.git");
    fs::rename(&origin, &receiver).unwrap();
    git(&receiver, &["update-ref", "refs/heads/other", &old], b"");

    let payload = b"exact new file\0\xff\n";
    let file = root.join("input");
    fs::write(&file, payload).unwrap();
    let (commit, new_tree) = candidate(
        edit(root, &admin, &old, "src/note")
            .args([
                "--experimental",
                "--expect",
                &format!("100644:{old_blob}"),
                "--file",
                file.to_str().unwrap(),
                "--mode",
                "100755",
            ])
            .output()
            .unwrap(),
    );
    let sender_objects = objects(&thin);
    let sender_refs = git(&thin, &["for-each-ref"], b"");
    for absent in [&old_blob, &sibling, &link] {
        assert!(
            !text(sender_objects.clone())
                .lines()
                .any(|oid| oid == absent)
        );
    }
    let receiver_objects = objects(&receiver);
    let run = |candidate: &str, old: &str| {
        push(root, &admin, candidate, &receiver, old)
            .arg("--experimental")
            .output()
            .unwrap()
    };
    refused(
        push(root, &admin, &commit, &receiver, &old)
            .output()
            .unwrap(),
        "require --experimental",
    );
    refused(run(&commit, &commit), "stale Git push target");
    assert_eq!(objects(&receiver), receiver_objects);

    // Losing an unrelated object in the receiver must fail connectivity,
    // without copying from the sender or installing anything in the receiver.
    let loose = receiver
        .join("objects")
        .join(&sibling[..2])
        .join(&sibling[2..]);
    let moved = root.join("saved-sibling");
    fs::rename(&loose, &moved).unwrap();
    let incomplete_objects = objects(&receiver);
    refused(
        run(&commit, &old),
        "requires a complete candidate object graph",
    );
    assert_eq!(objects(&receiver), incomplete_objects);
    assert_eq!(
        oid(git(&receiver, &["rev-parse", "refs/heads/main"], b"")),
        old
    );
    fs::rename(moved, loose).unwrap();

    assert_eq!(
        text(successful(run(&commit, &old))),
        format!(
            "mode=foreign-git commit=sha1:{commit} parent=sha1:{old} branch=refs/heads/main publication=acknowledged\n"
        )
    );
    assert_eq!(
        oid(git(&receiver, &["rev-parse", "refs/heads/main"], b"")),
        commit
    );
    assert_eq!(
        oid(git(&receiver, &["rev-parse", "refs/heads/other"], b"")),
        old
    );
    assert_eq!(
        git(&receiver, &["cat-file", "commit", &commit], b""),
        git(
            &thin,
            &["--no-lazy-fetch", "cat-file", "commit", &commit],
            b""
        )
    );
    let new_nested = oid(git(
        &receiver,
        &["rev-parse", &format!("{commit}:src")],
        b"",
    ));
    let new_blob = oid(git(
        &receiver,
        &["rev-parse", &format!("{commit}:src/note")],
        b"",
    ));
    let before = text(receiver_objects);
    let after = text(objects(&receiver));
    let before: BTreeSet<_> = before.lines().collect();
    let added: BTreeSet<_> = after.lines().filter(|oid| !before.contains(oid)).collect();
    assert_eq!(
        added,
        BTreeSet::from([
            commit.as_str(),
            new_tree.as_str(),
            new_nested.as_str(),
            new_blob.as_str()
        ])
    );
    assert_eq!(
        git(&receiver, &["cat-file", "blob", &new_blob], b""),
        payload
    );
    assert_eq!(
        git(
            &receiver,
            &["cat-file", "blob", &format!("{commit}:untouched")],
            b""
        ),
        sibling_bytes
    );
    let entries = git(
        &receiver,
        &[
            "ls-tree",
            "-r",
            &commit,
            "--",
            "module",
            "src/sub",
            "untouched",
        ],
        b"",
    );
    assert_eq!(
        entries,
        git(
            &receiver,
            &[
                "ls-tree",
                "-r",
                &old,
                "--",
                "module",
                "src/sub",
                "untouched"
            ],
            b""
        )
    );
    assert_eq!(objects(&thin), sender_objects);
    assert_eq!(git(&thin, &["for-each-ref"], b""), sender_refs);
    assert!(!admin.join("index").exists());
    assert!(!thin.join("src").exists());
    assert!(!root.join("no-native-store").exists());

    refused(run(&commit, &old), "stale Git push target");
    assert_eq!(text(objects(&receiver)), after);

    // Mode-only changes may reuse a blob not present in the sender. Also
    // verify that commit metadata is not rewritten into a native projection.
    let mode_tree = oid(git(&thin, &["--no-lazy-fetch", "mktree", "--missing"], format!(
        "160000 commit {gitlink}\tmodule\n040000 tree {new_nested}\tsrc\n100755 blob {sibling}\tuntouched\n"
    ).as_bytes()));
    let mut raw = format!("tree {mode_tree}\nparent {commit}\nauthor A <a@example.test> 1700000000 +0000\ncommitter A <a@example.test> 1700000000 +0000\nencoding ISO-8859-1\n\n").into_bytes();
    raw.extend_from_slice(b"\xff\n");
    let mode_commit = oid(git(
        &thin,
        &["hash-object", "-w", "-t", "commit", "--stdin"],
        &raw,
    ));
    let before_mode = objects(&thin);
    successful(run(&mode_commit, &commit));
    assert_eq!(
        git(&receiver, &["cat-file", "commit", "refs/heads/main"], b""),
        raw
    );
    assert_eq!(
        git(
            &receiver,
            &["ls-tree", &mode_commit, "--", "untouched"],
            b""
        ),
        format!("100755 blob {sibling}\tuntouched\n").as_bytes()
    );
    assert_eq!(objects(&thin), before_mode);

    // Deleting an opaque symlink can leave a real empty directory.
    let (deleted, _) = candidate(
        edit(root, &admin, &mode_commit, "src/sub/link")
            .args([
                "--experimental",
                "--expect",
                &format!("120000:{link}"),
                "--remove",
            ])
            .output()
            .unwrap(),
    );
    let before_delete = objects(&thin);
    successful(run(&deleted, &mode_commit));
    assert_eq!(
        oid(git(&receiver, &["rev-parse", "refs/heads/main"], b"")),
        deleted
    );
    assert!(git(&receiver, &["ls-tree", &format!("{deleted}:src/sub")], b"").is_empty());
    assert_eq!(objects(&thin), before_delete);
    assert_eq!(git(&thin, &["for-each-ref"], b""), sender_refs);
}

#[test]
fn foreign_push_refuses_candidates_outside_one_leaf_scope() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let receiver = root.join("receiver.git");
    git(root, &["init", "--bare", receiver.to_str().unwrap()], b"");
    let original = blob(&receiver, b"old content");
    let base_tree = tree(&receiver, &format!("100644 blob {original}\told\n"));
    let old = oid(git(&receiver, &["commit-tree", &base_tree], b"base\n"));
    let thin = thin_clone(root, &receiver, &old);
    let source = thin.join(".git");
    let fresh = blob(&thin, b"candidate content");
    let new_tree = tree(&thin, &format!("100644 blob {fresh}\told\n"));
    let multi = tree(
        &thin,
        &format!("100644 blob {fresh}\told\n100644 blob {fresh}\tnew\n"),
    );
    let directory = tree(&thin, &format!("040000 tree {new_tree}\told\n"));
    let other = oid(git(&thin, &["commit-tree", &new_tree], b"other root\n"));
    let commit = |args: &[&str]| oid(git(&thin, args, b"candidate\n"));
    let valid = commit(&["commit-tree", &new_tree, "-p", &old]);
    let incomplete = oid(git(
        &thin,
        &["--no-lazy-fetch", "mktree", "--missing"],
        b"100644 blob 2222222222222222222222222222222222222222\told\n",
    ));
    let cases = [
        (other.clone(), "exactly one parent"),
        (
            commit(&["commit-tree", &new_tree, "-p", &other]),
            "exactly one parent",
        ),
        (
            commit(&["commit-tree", &new_tree, "-p", &old, "-p", &other]),
            "exactly one parent",
        ),
        (
            commit(&["commit-tree", &multi, "-p", &old]),
            "exactly one changed leaf path",
        ),
        (
            commit(&["commit-tree", &base_tree, "-p", &old]),
            "requires a changed leaf",
        ),
        (
            commit(&["commit-tree", &directory, "-p", &old]),
            "directory or gitlink",
        ),
        (
            commit(&["commit-tree", &incomplete, "-p", &old]),
            "unavailable",
        ),
    ];
    let before = objects(&receiver);
    let sender = objects(&thin);
    for (candidate, reason) in cases {
        refused(
            push(root, &source, &candidate, &receiver, &old)
                .arg("--experimental")
                .output()
                .unwrap(),
            reason,
        );
    }
    for (from, to, reason) in [
        (
            receiver.as_path(),
            receiver.as_path(),
            "separate source and receiver",
        ),
        (
            source.as_path(),
            Path::new("https://example.test/never-contact"),
            "trusted local bare endpoint",
        ),
        (
            source.as_path(),
            source.as_path(),
            "requires a bare repository",
        ),
    ] {
        refused(
            push(root, from, &valid, to, &old)
                .arg("--experimental")
                .output()
                .unwrap(),
            reason,
        );
    }
    fs::write(
        source.join("objects/info/alternates"),
        format!("{}\n", receiver.join("objects").display()),
    )
    .unwrap();
    refused(
        push(root, &source, &valid, &receiver, &old)
            .arg("--experimental")
            .output()
            .unwrap(),
        "without alternates",
    );
    fs::remove_file(source.join("objects/info/alternates")).unwrap();
    assert_eq!(objects(&receiver), before);
    assert_eq!(objects(&thin), sender);
    assert_eq!(
        oid(git(&receiver, &["rev-parse", "refs/heads/main"], b"")),
        old
    );
}

#[test]
fn foreign_reads_keep_gitlinks_and_non_native_commit_metadata_outside_native_projection() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "--bare"], b"");
    let content = blob(root, b"valid payload");
    let missing_gitlink = "1111111111111111111111111111111111111111";
    let mut record = format!("160000 commit {missing_gitlink}\tmodule\0").into_bytes();
    record.extend_from_slice(format!("100644 blob {content}\t").as_bytes());
    record.extend_from_slice(b"raw-\xff\0");
    let tree = oid(git(root, &["mktree", "-z"], &record));
    let mut bytes = format!("tree {tree}\nauthor Fixture <fixture@example.test> 1700000000 +0000\ncommitter Fixture <fixture@example.test> 1700000000 +0000\nencoding ISO-8859-1\n\n").into_bytes();
    bytes.extend_from_slice(b"\xff\n");
    let commit = oid(git(
        root,
        &["hash-object", "-w", "-t", "commit", "--stdin"],
        &bytes,
    ));
    let listed = text(successful(
        foreign(root, root, &commit, "list").output().unwrap(),
    ));
    assert!(listed.contains(&format!("160000\tsha1:{missing_gitlink}\tmodule\n")));
    assert!(listed.contains("raw-\\xff"));
    let link = foreign(root, root, &commit, "show")
        .arg("module")
        .output()
        .unwrap();
    assert!(!link.status.success());
    assert!(text(link.stderr).contains("does not follow gitlinks"));
    let raw: &[u8] = b"raw-\xff";
    let view = ForeignView::open(root, commit.parse().unwrap()).unwrap();
    assert_eq!(view.show(&[raw]).unwrap(), b"valid payload");
    #[cfg(unix)]
    {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let shown = foreign(root, root, &commit, "show")
            .arg(OsStr::from_bytes(raw))
            .output()
            .unwrap();
        assert_eq!(successful(shown), b"valid payload");
    }

    let loose = root.join("objects").join(&content[..2]).join(&content[2..]);
    fs::remove_file(&loose).unwrap();
    fs::write(loose, b"invalid compressed Git payload").unwrap();
    assert_eq!(view.list::<&[u8]>(&[]).unwrap().entries.len(), 2);
    assert!(matches!(view.show(&[raw]), Err(Error::Invalid(_))));
}
