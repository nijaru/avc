//! Stock Git fixtures exercise checked foreign reads without an AVC store.
use avc::{
    git::{ForeignView, GitObjectKind, GitUnavailable},
    repository::Error,
};
use std::{
    fs,
    io::Write,
    path::Path,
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

#[test]
fn blobless_foreign_cli_lists_without_hydration_and_classifies_missing_objects() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let origin = root.join("origin.git");
    git(root, &["init", "--bare", origin.to_str().unwrap()], b"");
    git(&origin, &["config", "uploadpack.allowFilter", "true"], b"");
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
    git(&origin, &["update-ref", "refs/heads/main", &commit], b"");
    git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"], b"");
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
