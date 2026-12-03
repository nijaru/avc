#![cfg(all(
    feature = "experimental-large-blobs",
    any(target_os = "linux", target_os = "macos")
))]

use avc::{BLOB_KIND, Id, REVISION_KIND, repository::MAX_BLOB_BYTES};
use rusqlite::{Connection, params};
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    process::Command,
};

fn cli(project: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_avc"))
        .current_dir(project)
        .env_remove("AVC_GIT_TOKEN")
        .env("PATH", "")
        .env("AVC_AUTHOR", "Fixture <fixture@example.test>")
        .arg("--experimental")
        .args(args)
        .output()
        .unwrap()
}

fn ok(project: &Path, args: &[&str]) {
    let result = cli(project, args);
    assert!(result.status.success(), "{args:?}: {:?}", result.stderr);
}

#[test]
fn a_large_source_can_be_edited_and_restored_without_buffering_or_moving_unchanged_files() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("editor");
    let other = temp.path().join("other");
    fs::create_dir(&project).unwrap();
    ok(&project, &["init"]);
    let names: Vec<_> = (0..9).map(|i| format!("asset-{i}")).collect();
    for (i, name) in names.iter().enumerate() {
        let mut file = fs::File::create(project.join(name)).unwrap();
        file.seek(SeekFrom::Start(MAX_BLOB_BYTES as u64 - 1))
            .unwrap();
        file.write_all(&[i as u8 + 1]).unwrap();
    }
    let note = project.join("note");
    fs::write(&note, b"before\0").unwrap();
    for (message, paths) in [("base", &names[..5]), ("grow", &names[5..])] {
        let mut args = vec!["commit", "-m", message, "note"];
        args.extend(paths.iter().map(String::as_str));
        ok(&project, &args);
    }
    ok(&project, &["branch", "new", "main"]);
    ok(&project, &["status"]);
    let first = cli(&project, &["show", "note"]);
    assert!(first.status.success());
    assert_eq!(first.stdout, b"before\0");
    ok(&project, &["worktree", "add", other.to_str().unwrap()]);
    ok(&other, &["branch", "new", "topic"]);
    fs::write(other.join("note"), b"after\0").unwrap();
    ok(&other, &["diff"]);
    ok(&other, &["commit", "-m", "edit the large source"]);
    ok(&other, &["branch", "detach"]);
    let unchanged_inode = fs::metadata(project.join("asset-8")).unwrap().ino();
    ok(&project, &["branch", "switch", "topic"]);
    assert_eq!(fs::read(&note).unwrap(), b"after\0");
    ok(&project, &["branch", "switch", "main"]);
    assert_eq!(fs::read(&note).unwrap(), b"before\0");
    assert_eq!(
        fs::metadata(project.join("asset-8")).unwrap().ino(),
        unchanged_inode
    );
    let bytes = fs::read(other.join("asset-8")).unwrap();
    assert_eq!(bytes.len(), MAX_BLOB_BYTES);
    assert_eq!(bytes[MAX_BLOB_BYTES - 1], 9);
    assert!(bytes[..MAX_BLOB_BYTES - 1].iter().all(|&byte| byte == 0));
    drop(bytes);

    ok(&project, &["branch", "switch", "topic"]);
    let selected = || {
        avc::repository::Repository::open(&project)
            .unwrap()
            .status()
            .unwrap()
    };
    let introduced = selected().revision.unwrap().to_string();
    fs::write(&note, b"overlap\0").unwrap();
    ok(&project, &["commit", "-m", "overlap", "note"]);
    let authored = selected();
    ok(&project, &["source", "revert", &introduced]);
    let conflict = cli(&project, &["show", "note"]);
    assert!(conflict.status.success());
    let listing = String::from_utf8(conflict.stdout).unwrap();
    let id = listing
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Conflict ")
        .unwrap();
    let input = temp.path().join("resolution");
    fs::write(&input, b"resolved\0").unwrap();
    let generation = selected().generation.to_string();
    let args = [
        "source",
        "resolve",
        "note",
        "--expect",
        id,
        "--file",
        input.to_str().unwrap(),
        "--expected-generation",
        &generation,
        "--request-key",
        "large-resolution",
    ];
    let first = cli(&project, &args);
    assert!(first.status.success(), "{:?}", first.stderr);
    let retry = cli(&project, &args);
    assert!(retry.status.success(), "{:?}", retry.stderr);
    assert_eq!(first.stdout, retry.stdout);
    assert_eq!(selected().revision, authored.revision);
    assert_eq!(fs::read(&note).unwrap(), b"overlap\0");
    assert_eq!(cli(&project, &["show", "note"]).stdout, b"resolved\0");
    let merge_base = selected().root;
    ok(
        &project,
        &[
            "source",
            "put",
            "saved",
            "--file",
            input.to_str().unwrap(),
            "--executable",
            "--expected-generation",
            &selected().generation.to_string(),
            "--request-key",
            "large-put",
        ],
    );
    ok(
        &project,
        &[
            "source",
            "move",
            "saved",
            "relocated",
            "--expected-generation",
            &selected().generation.to_string(),
            "--request-key",
            "large-move",
        ],
    );
    assert_eq!(cli(&project, &["show", "relocated"]).stdout, b"resolved\0");
    let tree = cli(&project, &["show"]);
    assert!(tree.status.success(), "{:?}", tree.stderr);
    assert!(
        String::from_utf8(tree.stdout)
            .unwrap()
            .lines()
            .any(|line| line.starts_with("relocated\tfile+x "))
    );
    assert_eq!(selected().revision, authored.revision);
    assert!(!project.join("saved").exists() && !project.join("relocated").exists());
    let left = selected();
    let merge = [
        "source",
        "merge",
        &merge_base.to_string(),
        &left.root.to_string(),
        &authored.root.to_string(),
        "--expected-generation",
        &left.generation.to_string(),
        "--request-key",
        "large-merge",
    ];
    let first = cli(&project, &merge);
    assert!(first.status.success(), "{:?}", first.stderr);
    let retry = cli(&project, &merge);
    assert!(retry.status.success(), "{:?}", retry.stderr);
    assert_eq!(retry.stdout, first.stdout);
    assert_eq!(cli(&project, &["show", "note"]).stdout, b"overlap\0");
    assert_eq!(cli(&project, &["show", "relocated"]).stdout, b"resolved\0");
    assert_eq!(selected().revision, authored.revision);
    assert_eq!(fs::read(&note).unwrap(), b"overlap\0");
    assert!(!project.join("relocated").exists());
    assert_eq!(
        fs::metadata(project.join("asset-8")).unwrap().ino(),
        unchanged_inode
    );
    ok(&project, &["verify", "--storage"]);
}

#[test]
fn large_local_blob_has_exact_identity_and_does_not_enter_legacy_streams() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    fs::create_dir(&project).unwrap();
    ok(&project, &["init"]);
    let blob = vec![0xa5; MAX_BLOB_BYTES];
    let asset = project.join("asset");
    fs::write(&asset, &blob).unwrap();
    ok(&project, &["commit", "asset", "-m", "exact boundary"]);

    let db = Connection::open(project.join(".avc/store.sqlite")).unwrap();
    let version: i64 = db
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, 73);
    let id: Id = "avc1-k01-6b0cb74e70eb8068cf09126ed4d9fb91294c9483bb9f4a7c873d776c3fb2bf79"
        .parse()
        .unwrap();
    // Independent BLAKE3 over the literal v1 domain, kind, length and bytes.
    assert_eq!(id, Id::hash(BLOB_KIND, &blob).unwrap());
    let id = id.to_bytes().unwrap();
    let length: i64 = db
        .query_row("SELECT length FROM objects WHERE id = ?1", [&id[..]], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(length, MAX_BLOB_BYTES as i64);

    let shown = cli(&project, &["show", "asset"]);
    assert!(shown.status.success(), "{:?}", shown.stderr);
    assert!(shown.stdout == blob, "show altered the blob");
    ok(&project, &["verify", "--storage"]);
    let before = cli(&project, &["status", "--no-worktree"]);
    assert!(before.status.success());
    let revision: Vec<u8> = db
        .query_row("SELECT revision FROM selection", [], |row| row.get(0))
        .unwrap();
    let fork = temp.path().join("fork");
    ok(
        &project,
        &[
            "history",
            "fork",
            "--revision",
            &Id::from_bytes(&revision).unwrap().to_string(),
            "--to",
            fork.to_str().unwrap(),
        ],
    );
    assert!(fs::read(fork.join("asset")).unwrap() == blob);
    ok(&fork, &["verify", "--storage"]);
    for args in [
        vec!["export", "--output", "source.avc"],
        vec!["export", "--history", "--output", "history.avc"],
    ] {
        let out = cli(&project, &args);
        assert!(!out.status.success() && out.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("payload bytes")
                || String::from_utf8_lossy(&out.stderr).contains("object bytes"),
            "{:?}",
            out.stderr
        );
        assert!(!project.join(args.last().unwrap()).exists());
    }
    let archive = temp.path().join("large.avc");
    let archive_path = archive.to_str().unwrap();
    ok(
        &project,
        &[
            "export",
            "--history",
            "--large-blobs",
            "--output",
            archive_path,
        ],
    );
    let mut header = [0; 9];
    fs::File::open(&archive)
        .unwrap()
        .read_exact(&mut header)
        .unwrap();
    assert_eq!(&header, b"AVCHIS04\0");
    if std::env::var_os("AVC_REFERENCE_CHECK").is_some() {
        let checked = Command::new("uv")
            .args(["run", "--offline"])
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/reference/bundle.py"))
            .args(["--history", "--large-blobs", archive_path])
            .output()
            .unwrap();
        assert!(checked.status.success(), "{:?}", checked.stderr);
    }
    let target = temp.path().join("receiver");
    fs::create_dir(&target).unwrap();
    ok(&target, &["init"]);
    let initial = cli(&target, &["status", "--no-worktree"]).stdout;
    let wrong_profile = cli(
        &target,
        &[
            "import",
            "--history",
            "--input",
            archive_path,
            "--request-key",
            "restore",
        ],
    );
    assert!(!wrong_profile.status.success() && wrong_profile.stdout.is_empty());
    assert!(String::from_utf8_lossy(&wrong_profile.stderr).contains("export version/magic"));
    assert_eq!(cli(&target, &["status", "--no-worktree"]).stdout, initial);
    let transfer = [
        "import",
        "--history",
        "--large-blobs",
        "--input",
        archive_path,
        "--request-key",
        "restore",
    ];
    let first = cli(&target, &transfer);
    assert!(first.status.success(), "{:?}", first.stderr);
    let retry = cli(&target, &transfer);
    assert!(retry.status.success());
    assert_eq!(first.stdout, retry.stdout);
    let replicated = cli(&target, &["show", "asset"]);
    assert!(replicated.status.success() && replicated.stdout == blob);
    let copied_revision: Vec<u8> = Connection::open(target.join(".avc/store.sqlite"))
        .unwrap()
        .query_row("SELECT revision FROM selection", [], |row| row.get(0))
        .unwrap();
    assert_eq!(copied_revision, revision);
    ok(&target, &["verify", "--storage"]);

    let file = fs::OpenOptions::new().write(true).open(&asset).unwrap();
    file.set_len(MAX_BLOB_BYTES as u64 + 1).unwrap();
    let out = cli(&project, &["commit", "-m", "must refuse"]);
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("captured-byte limit"));
    assert_eq!(
        cli(&project, &["status", "--no-worktree"]).stdout,
        before.stdout
    );

    // The independent SQLite constraint still refuses a large non-blob,
    // even without the repository's runtime type and graph checks.
    let mut other = id;
    other[0] = REVISION_KIND;
    let refused = db
        .execute(
            "INSERT INTO objects VALUES (?1, ?2, zeroblob(?2))",
            params![&other[..], MAX_BLOB_BYTES as i64],
        )
        .unwrap_err();
    assert_eq!(
        refused.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
}
