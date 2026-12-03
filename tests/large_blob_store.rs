#![cfg(all(
    feature = "experimental-large-blobs",
    any(target_os = "linux", target_os = "macos")
))]

use avc::{BLOB_KIND, Id, REVISION_KIND, repository::MAX_BLOB_BYTES};
use rusqlite::{Connection, params};
use std::{fs, path::Path, process::Command};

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
    assert_eq!(version, 69);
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
