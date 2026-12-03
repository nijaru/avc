#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{
    Id,
    repository::{NativeFetchTarget, NativePublication, Repository, TlsPeer},
};
use std::{
    fs,
    io::{BufRead, BufReader},
    path::Path,
    pin::Pin,
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    task::{Context, Poll},
    time::Duration,
};

fn cli(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_avc"));
    command
        .current_dir(root)
        .env("PATH", "")
        .arg("--experimental");
    command
}

fn success(result: Output) -> String {
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

fn generate_ca(root: &Path, name: &str) {
    let key = format!("{name}.key");
    let cert = format!("{name}.pem");
    let config = format!("{name}.cnf");
    fs::write(root.join(&config), format!("[req]\ndistinguished_name=dn\nx509_extensions=ca\nprompt=no\n[dn]\nCN={name}\n[ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n")).unwrap();
    openssl(
        root,
        &[
            "ecparam",
            "-name",
            "prime256v1",
            "-genkey",
            "-noout",
            "-out",
            &key,
        ],
    );
    openssl(
        root,
        &[
            "req", "-new", "-x509", "-config", &config, "-key", &key, "-out", &cert, "-days", "1",
        ],
    );
}

fn generate_leaf(root: &Path, name: &str, eku: &str, serial: &str) {
    let key = format!("{name}.key");
    let csr = format!("{name}.csr");
    let cert = format!("{name}.pem");
    let config = format!("{name}.cnf");
    let san = if eku == "serverAuth" {
        "subjectAltName=IP:127.0.0.1\n"
    } else {
        ""
    };
    fs::write(root.join(&config), format!("basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage={eku}\n{san}")).unwrap();
    openssl(
        root,
        &[
            "ecparam",
            "-name",
            "prime256v1",
            "-genkey",
            "-noout",
            "-out",
            &key,
        ],
    );
    openssl(
        root,
        &[
            "req",
            "-new",
            "-subj",
            &format!("/CN={name}"),
            "-key",
            &key,
            "-out",
            &csr,
        ],
    );
    openssl(
        root,
        &[
            "x509",
            "-req",
            "-in",
            &csr,
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-set_serial",
            serial,
            "-extfile",
            &config,
            "-out",
            &cert,
            "-days",
            "1",
        ],
    );
}

fn openssl(root: &Path, args: &[&str]) {
    let output = Command::new("openssl")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "openssl {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Server(Child);

impl Server {
    fn start(project: &Path, config: &Path) -> (Self, String) {
        let mut server = Self(
            cli(project)
                .args(["serve", "--tls-config"])
                .arg(config)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let pipe = server.0.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut line = String::new();
            BufReader::new(pipe).read_line(&mut line).unwrap();
            let _ = send.send(line);
        });
        let line = receive
            .recv_timeout(Duration::from_secs(20))
            .expect("native service readiness");
        reader.join().unwrap();
        let address = line
            .strip_prefix("Serving native history on ")
            .unwrap()
            .trim();
        assert!(address.starts_with("127.0.0.1:"));
        (server, format!("avc+https://{address}"))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A loopback transport whose response becomes unreadable, while the client
/// can still flush its request. Nothing in the service implements this fault.
struct WithheldReads<T>(T, Arc<AtomicBool>);

impl<T: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for WithheldReads<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.1.load(Ordering::Relaxed) {
            Poll::Pending
        } else {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }
}

impl<T: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for WithheldReads<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

fn commit(path: &Path, data: &[u8], message: &str) -> Id {
    fs::write(path.join("tracked"), data).unwrap();
    success(
        cli(path)
            .args(["commit", "--author", "Ada", "-m", message, "tracked"])
            .output()
            .unwrap(),
    );
    Repository::open(path)
        .unwrap()
        .status()
        .unwrap()
        .revision
        .unwrap()
}

#[cfg(feature = "experimental-large-blobs")]
#[test]
fn explicit_large_archives_keep_native_tls_pins_roles_and_publication_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    let work = root.join("author");
    fs::create_dir(&holder).unwrap();
    fs::create_dir(&work).unwrap();
    let repo = Repository::init(&holder).unwrap();
    let initial = repo.status().unwrap();
    drop(Repository::init(&work).unwrap());
    let bytes = vec![0xa4; avc::repository::MAX_BLOB_BYTES];
    let tip = commit(&work, &bytes, "max blob");
    Repository::open(&work)
        .unwrap()
        .set_reference(&"repro".parse().unwrap(), tip, 0, "local-pin")
        .unwrap();

    generate_ca(&root, "ca");
    generate_leaf(&root, "holder", "serverAuth", "2");
    generate_leaf(&root, "reader", "clientAuth", "3");
    generate_leaf(&root, "writer", "clientAuth", "4");
    let identity = |name: &str, large: bool| {
        serde_json::json!({"ca":"ca.pem", "certificate":format!("{name}.pem"),
                           "key":format!("{name}.key"), "large_blob_history":large})
    };
    let write_config = |name: &str, cfg: serde_json::Value| {
        let path = root.join(name);
        fs::write(&path, cfg.to_string()).unwrap();
        path
    };
    let writer_config = write_config("writer.json", identity("writer", true));
    let reader_config = write_config("reader.json", identity("reader", true));
    let legacy_config = write_config("legacy-reader.json", identity("reader", false));
    let tls = serde_json::json!({"ca":"ca.pem", "certificate":"holder.pem", "key":"holder.key"});
    let service = |enabled: bool| {
        write_config(
            "service.json",
            serde_json::json!({
                "listen":"127.0.0.1:0", "tls":tls, "large_blob_history":enabled,
                "readers":["reader.pem"], "writers":["writer.pem"]
            }),
        )
    };
    let name = "main".parse().unwrap();
    let (disabled, endpoint) = Server::start(&holder, &service(false));
    let writer = TlsPeer::new(&endpoint, &writer_config).unwrap();
    assert!(
        writer
            .observe_for_push(&name)
            .err()
            .unwrap()
            .to_string()
            .contains("does not enable large-blob history")
    );
    let bypass = root.join("refused-clone");
    assert!(
        TlsPeer::new(&endpoint, &reader_config)
            .unwrap()
            .clone_history(&name, Some(tip), &bypass)
            .is_err()
    );
    assert!(!bypass.exists());
    assert!(repo.reference(&name).unwrap().is_none());
    drop(disabled);

    let (_enabled, endpoint) = Server::start(&holder, &service(true));
    let writer = TlsPeer::new(&endpoint, &writer_config).unwrap();
    let (store, absent, delta) = writer.observe_for_push(&name).unwrap();
    assert_eq!(absent, None);
    assert!(delta);
    let writer = writer.bind_store(&store).unwrap();
    let reader = TlsPeer::new(&endpoint, &reader_config)
        .unwrap()
        .bind_store(&store)
        .unwrap();
    assert!(
        reader
            .push_history(&work, &store, &name, tip, None, "reader-denied")
            .is_err()
    );
    assert!(repo.reference(&name).unwrap().is_none());
    let key = "large-publication";
    let published = match writer
        .push_history(&work, &store, &name, tip, None, key)
        .unwrap()
    {
        NativePublication::Published(receipt) => receipt,
        _ => panic!("expected large publication"),
    };
    assert_eq!(published.after.revision, tip);
    for outcome in [
        writer.publication(&store, key).unwrap(),
        writer
            .push_history(&work, &store, &name, tip, None, key)
            .unwrap(),
    ] {
        assert!(matches!(outcome, NativePublication::Published(r) if r == published));
    }
    assert_eq!(repo.status().unwrap(), initial);
    assert_eq!(repo.reference(&name).unwrap(), Some(published.after));
    let legacy = TlsPeer::new(&endpoint, &legacy_config).unwrap();
    assert!(legacy.clone_history(&name, Some(tip), &bypass).is_err());
    assert!(!bypass.exists());
    let destination = root.join("fresh");
    let checked = reader
        .clone_history(&name, Some(tip), &destination)
        .unwrap();
    assert_eq!(checked.revision, Some(tip));
    assert!(fs::read(destination.join("tracked")).unwrap() == bytes);
    let incoming = "incoming/current".parse().unwrap();
    let received = NativeFetchTarget::pin(&destination)
        .unwrap()
        .receive_pull(
            reader.download_for_pull(&name, tip).unwrap(),
            &incoming,
            None,
            "equal-tip",
        )
        .unwrap();
    let db = rusqlite::Connection::open(destination.join(".avc/store.sqlite")).unwrap();
    db.execute_batch("DROP TRIGGER objects_no_delete").unwrap();
    let blob = Id::hash(avc::BLOB_KIND, &bytes)
        .unwrap()
        .to_bytes()
        .unwrap();
    assert_eq!(
        db.execute("DELETE FROM objects WHERE id=?1", [&blob[..]])
            .unwrap(),
        1
    );
    drop(db);
    assert!(matches!(
        NativeFetchTarget::pin(&destination).unwrap().receive_pull(
            reader.download_for_pull(&name, tip).unwrap(),
            &incoming,
            Some(received.after),
            "damaged-tip"
        ),
        Err(avc::repository::Error::MissingObject(_))
    ));
    let repo = Repository::open(&destination).unwrap();
    assert_eq!(repo.status().unwrap(), checked);
    assert_eq!(repo.reference(&incoming).unwrap(), Some(received.after));
    assert!(repo.receipt("damaged-tip").unwrap().is_none());

    let next_tip = commit(&work, b"changed after large authored base", "successor");
    let pinned = NativeFetchTarget::pin(&work).unwrap();
    let publish_delta = || {
        writer.push_delta_from(
            &pinned,
            &store,
            &name,
            next_tip,
            published.after,
            "delta-publication",
        )
    };
    let next = match publish_delta().unwrap() {
        NativePublication::Published(receipt) => receipt,
        _ => panic!("expected large delta publication"),
    };
    assert_eq!(next.before, Some(published.after));
    assert_eq!(next.after.revision, next_tip);
    assert!(matches!(publish_delta().unwrap(), NativePublication::Published(r) if r == next));
    assert!(
        writer
            .push_history(
                &work,
                &store,
                &name,
                next_tip,
                Some(published.after),
                "delta-publication"
            )
            .is_err()
    );
    assert!(
        matches!(writer.publication(&store, "delta-publication").unwrap(), NativePublication::Published(r) if r == next)
    );
    let ancestor_dest = root.join("ancestor-clone");
    let refs_before = repo.references(None, 32).unwrap();
    assert_eq!(refs_before.len(), 1);
    let ancestor_ready = reader
        .clone_history_from_ancestor(&name, Some(next_tip), tip, &ancestor_dest)
        .unwrap();
    assert_eq!(ancestor_ready.revision, Some(next_tip));
    assert_eq!(repo.references(None, 32).unwrap(), refs_before);
    assert_eq!(
        fs::read(ancestor_dest.join("tracked")).unwrap(),
        b"changed after large authored base"
    );
    assert!(Repository::verify_storage(&ancestor_dest).is_ok());

    let checkpoint = "checkpoint".parse().unwrap();
    let mut holder_repo = Repository::open(&holder).unwrap();
    holder_repo
        .set_reference(&checkpoint, tip, 0, "checkpoint-pin")
        .unwrap();
    let dest = root.join("checkpoint-clone");
    assert!(
        reader
            .clone_history_from_checkpoint(
                &name,
                Some(next_tip),
                &checkpoint,
                Some(next_tip),
                &dest
            )
            .is_err()
    );
    assert!(!dest.exists());
    let not_ancestor = reader
        .clone_history_from_checkpoint(&checkpoint, Some(tip), &name, Some(next_tip), &dest)
        .unwrap_err();
    assert!(not_ancestor.to_string().contains("did not supply a delta"));
    assert!(!dest.exists());
    let ready = reader
        .clone_history_from_checkpoint(&name, Some(next_tip), &checkpoint, Some(tip), &dest)
        .unwrap();
    assert_eq!(ready.revision, Some(next_tip));
    assert_eq!(
        fs::read(dest.join("tracked")).unwrap(),
        b"changed after large authored base"
    );
    let cloned = Repository::open(&dest).unwrap();
    assert_eq!(cloned.revision(next_tip).unwrap().parents, [tip]);
    assert!(cloned.reference(&checkpoint).unwrap().is_none());
    assert_eq!(cloned.status().unwrap(), ready);
}

#[test]
fn discover_published_refs_before_cloning_without_git() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    fs::create_dir(&holder).unwrap();
    let mut repo = Repository::init(&holder).unwrap();
    let previous = commit(&holder, b"previous", "previous");
    let revision = commit(&holder, b"released", "release");
    let unrelated = commit(&holder, b"not part of the release", "unpublished successor");
    repo.set_reference(&"main".parse().unwrap(), revision, 0, "publish-main")
        .unwrap();
    for i in 0..8 {
        // Each valid name is 1024 bytes but needs 2046 bytes in a JSON string.
        let name = format!("a{i}{}", "\\".repeat(1022)).parse().unwrap();
        repo.set_reference(&name, revision, 0, &format!("publish-{i}"))
            .unwrap();
    }
    let tag = "tags/v1".parse().unwrap();
    repo.create_tag(&tag, revision, "publish-tag").unwrap();
    repo.set_reference(&"topic/é".parse().unwrap(), revision, 0, "publish-topic")
        .unwrap();
    let expected = repo.references(None, 32).unwrap();
    let before = repo.status().unwrap();
    fs::write(holder.join("tracked"), b"unpublished").unwrap();

    generate_ca(&root, "ca");
    generate_leaf(&root, "holder", "serverAuth", "2");
    generate_leaf(&root, "reader", "clientAuth", "3");
    generate_leaf(&root, "writer", "clientAuth", "4");
    generate_leaf(&root, "excluded", "clientAuth", "5");
    for name in ["reader", "writer", "excluded"] {
        fs::write(
            root.join(format!("{name}.json")),
            format!(r#"{{"ca":"ca.pem","certificate":"{name}.pem","key":"{name}.key"}}"#),
        )
        .unwrap();
    }
    let config = root.join("service.json");
    fs::write(&config, r#"{"listen":"127.0.0.1:0","tls":{"ca":"ca.pem","certificate":"holder.pem","key":"holder.key"},"readers":["reader.pem"],"writers":["writer.pem"]}"#).unwrap();
    let (_server, endpoint) = Server::start(&holder, &config);
    let reader = TlsPeer::new(&endpoint, &root.join("reader.json")).unwrap();
    let first = reader.references(None, 32).unwrap();
    assert!(first.more && !first.refs.is_empty() && first.refs.len() < 8);
    let reader = reader.bind_store(&first.store).unwrap();
    let mut all = first.refs;
    while all.len() < expected.len() {
        let page = reader
            .references(all.last().map(|entry| &entry.name), 32)
            .unwrap();
        assert_eq!(page.store, first.store);
        assert!(!page.refs.is_empty());
        all.extend(page.refs);
        assert_eq!(page.more, all.len() < expected.len());
    }
    assert_eq!(all, expected);
    let end = reader
        .references(Some(&all.last().unwrap().name), 32)
        .unwrap();
    assert!(end.refs.is_empty() && !end.more);
    let writer = TlsPeer::new(&endpoint, &root.join("writer.json")).unwrap();
    assert_eq!(
        writer.observe(&tag).unwrap().1,
        repo.reference(&tag).unwrap()
    );
    for name in ["writer", "excluded"] {
        let peer = TlsPeer::new(&endpoint, &root.join(format!("{name}.json"))).unwrap();
        assert!(
            peer.references(None, 20)
                .err()
                .unwrap()
                .to_string()
                .contains("access denied")
        );
    }
    assert!(
        reader
            .references(None, 33)
            .err()
            .unwrap()
            .to_string()
            .contains("1..=32")
    );

    // Read-only onboarding does not require an AVC project or --experimental.
    let page = success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&root)
            .env("PATH", "")
            .args([
                "ref",
                "list",
                "--peer",
                &endpoint,
                "--tls-config",
                "reader.json",
                "--store",
                &first.store,
                "--after",
                "main",
                "--limit",
                "1",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(
        page,
        format!(
            "store={} more=yes\nref=tags/v1 revision={revision} generation=1\n",
            first.store
        )
    );
    let clone = |store: &str, base: Id| {
        cli(&root)
            .args([
                "clone",
                &endpoint,
                "release-check",
                "--tls-config",
                "reader.json",
                "--store",
                store,
                "--ref",
                tag.as_str(),
                "--revision",
                &revision.to_string(),
                "--base-revision",
                &base.to_string(),
            ])
            .output()
            .unwrap()
    };
    let wrong = if first.store == "0".repeat(32) {
        "1".repeat(32)
    } else {
        "0".repeat(32)
    };
    let rejected = clone(&wrong, previous);
    assert!(
        !rejected.status.success()
            && String::from_utf8_lossy(&rejected.stderr).contains("store does not match")
    );
    assert!(!root.join("release-check").exists());
    let non_ancestor = clone(&first.store, unrelated);
    assert!(!non_ancestor.status.success() && non_ancestor.stdout.is_empty());
    assert!(String::from_utf8_lossy(&non_ancestor.stderr).contains("not an owning ancestor"));
    let dest = root.join("release-check");
    assert!(!dest.exists());
    success(clone(&first.store, previous));
    assert_eq!(fs::read(dest.join("tracked")).unwrap(), b"released");
    let cloned = Repository::open(&dest).unwrap();
    assert_eq!(cloned.status().unwrap().revision, Some(revision));
    assert_eq!(cloned.revision(revision).unwrap().parents, [previous]);
    assert!(cloned.revision(unrelated).is_err());
    let auto = root.join("auto-checkpoint");
    let automatic = || {
        let mut command = cli(&root);
        command.args([
            "clone",
            &endpoint,
            auto.to_str().unwrap(),
            "--tls-config",
            "reader.json",
            "--ref",
            tag.as_str(),
            "--auto-checkpoint",
        ]);
        command
    };
    let conflict = automatic()
        .args(["--base-revision", &previous.to_string()])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
    assert!(!auto.exists());
    success(automatic().output().unwrap());
    let automatic = Repository::open(&auto).unwrap();
    assert_eq!(automatic.status().unwrap().revision, Some(revision));
    assert_eq!(
        automatic.status().unwrap().root,
        cloned.status().unwrap().root
    );
    assert_eq!(repo.status().unwrap(), before);
    assert_eq!(repo.references(None, 32).unwrap(), expected);
    assert_eq!(fs::read(holder.join("tracked")).unwrap(), b"unpublished");
}

#[test]
fn real_mtls_clone_fetch_pull_and_publish_without_git() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    let colleague = root.join("colleague");
    let main = "main".parse().unwrap();
    fs::create_dir(&holder).unwrap();
    success(cli(&holder).arg("init").output().unwrap());
    // Larger than the HTTP/2 default receive window; exercise flow control.
    let first = vec![0x6e; 512 * 1024];
    let a = commit(&holder, &first, "first");
    let mut store = Repository::open(&holder).unwrap();
    let tip = store.set_reference(&main, a, 0, "publish-a").unwrap().after;
    generate_ca(&root, "ca");
    generate_ca(&root, "wrong");
    generate_leaf(&root, "holder", "serverAuth", "2");
    generate_leaf(&root, "reader", "clientAuth", "3");
    generate_leaf(&root, "excluded", "clientAuth", "4");
    generate_leaf(&root, "publisher", "clientAuth", "5");
    generate_leaf(&root, "second", "clientAuth", "6");
    fs::write(root.join("service.json"), r#"{"listen":"127.0.0.1:0","tls":{"ca":"ca.pem","certificate":"holder.pem","key":"holder.key"},"readers":["reader.pem"],"writers":["publisher.pem","second.pem"]}"#).unwrap();
    for (config, cert, ca) in [
        ("reader.json", "reader", "ca"),
        ("excluded.json", "excluded", "ca"),
        ("bad-ca.json", "reader", "wrong"),
        ("publisher.json", "publisher", "ca"),
        ("second.json", "second", "ca"),
    ] {
        fs::write(
            root.join(config),
            format!(r#"{{"ca":"{ca}.pem","certificate":"{cert}.pem","key":"{cert}.key"}}"#),
        )
        .unwrap();
    }
    let (service, endpoint) = Server::start(&holder, &root.join("service.json"));
    let wrong_host = endpoint.replace("127.0.0.1", "localhost");
    for (endpoint, config, pin, detail) in [
        (&endpoint, "excluded.json", None, "access denied"),
        (&endpoint, "bad-ca.json", None, "certificate"),
        (&wrong_host, "reader.json", None, "certificate"),
        (
            &endpoint,
            "reader.json",
            Some(Id {
                digest: [0; 32],
                ..a
            }),
            "requested pin",
        ),
    ] {
        let mut command = cli(&root);
        command.args(["clone", endpoint, "colleague", "--tls-config", config]);
        if let Some(pin) = pin {
            command.args(["--revision", &pin.to_string()]);
        }
        let result = command.output().unwrap();
        assert!(
            !result.status.success() && String::from_utf8_lossy(&result.stderr).contains(detail),
            "{result:?}"
        );
        assert!(!colleague.exists());
        assert_eq!(store.reference(&main).unwrap(), Some(tip));
    }
    success(
        cli(&root)
            .args([
                "clone",
                &endpoint,
                "colleague",
                "--tls-config",
                "reader.json",
                "--revision",
                &a.to_string(),
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read(colleague.join("tracked")).unwrap(), first);
    let tls = root.join("reader.json");
    let incoming = "incoming/main".parse().unwrap();
    let pull = || {
        cli(&colleague)
            .args(["pull", &endpoint, "--tls-config"])
            .arg(&tls)
            .output()
            .unwrap()
    };
    let mut clone = Repository::open(&colleague).unwrap();
    assert!(clone.reference(&incoming).unwrap().is_none());
    let unchanged = clone.status().unwrap();
    assert!(success(pull()).contains("already contains"));
    assert_eq!(clone.status().unwrap(), unchanged);
    let first_incoming = clone.reference(&incoming).unwrap().unwrap();
    assert_eq!((first_incoming.revision, first_incoming.generation), (a, 1));
    // An already-staged answer cannot publish over a same-tip generation race.
    let reader = TlsPeer::new(&endpoint, &tls).unwrap();
    let target = NativeFetchTarget::pin(&colleague).unwrap();
    let same = reader.download_for_pull(&main, a).unwrap();
    assert_eq!(same.pin(), tip);
    let advanced = clone
        .set_reference(&incoming, a, first_incoming.generation, "same-tip-race")
        .unwrap()
        .after;
    assert!(
        target
            .receive_pull(same, &incoming, Some(first_incoming), "stale-pull")
            .is_err()
    );
    assert_eq!(clone.reference(&incoming).unwrap(), Some(advanced));
    assert!(clone.receipt("stale-pull").unwrap().is_none());
    let b = commit(&holder, b"small immediate follow-up", "second");
    store
        .set_reference(&main, b, tip.generation, "publish-b")
        .unwrap();
    success(
        cli(&colleague)
            .args([
                "fetch",
                &endpoint,
                "--into",
                "review/unselected",
                "--tls-config",
            ])
            .arg(&tls)
            .output()
            .unwrap(),
    );
    assert_eq!(clone.status().unwrap().revision, Some(a));
    assert_eq!(fs::read(colleague.join("tracked")).unwrap(), first);
    fs::write(colleague.join("notes"), b"not in the repo").unwrap();
    fs::write(
        colleague.join("tracked"),
        b"unrelated edit at the affected path",
    )
    .unwrap();
    let observed = clone.reference(&incoming).unwrap().unwrap();
    let obstructed = pull();
    assert!(!obstructed.status.success(), "{obstructed:?}");
    assert!(
        String::from_utf8_lossy(&obstructed.stderr).contains("Fetch is recorded"),
        "{obstructed:?}"
    );
    let retained = clone.reference(&incoming).unwrap().unwrap();
    assert_eq!(
        (retained.revision, retained.generation),
        (b, observed.generation + 1)
    );
    assert_eq!(clone.status().unwrap(), unchanged);
    assert_eq!(
        fs::read(colleague.join("tracked")).unwrap(),
        b"unrelated edit at the affected path"
    );
    fs::write(colleague.join("tracked"), &first).unwrap();
    success(pull());
    assert_eq!(clone.status().unwrap().revision, Some(b));
    assert_eq!(
        fs::read(colleague.join("tracked")).unwrap(),
        b"small immediate follow-up"
    );
    assert_eq!(
        fs::read(colleague.join("notes")).unwrap(),
        b"not in the repo"
    );
    assert_eq!(store.status().unwrap().revision, Some(b));

    let c = commit(
        &colleague,
        b"published from the colleague's editor",
        "third",
    );
    fs::write(colleague.join("tracked"), b"not authored").unwrap();
    let reader = TlsPeer::new(&endpoint, &tls).unwrap();
    let (id, lease) = reader.observe(&main).unwrap();
    assert_eq!(lease.unwrap().revision, b);
    let refusal = reader
        .push_history(&colleague, &id, &main, c, lease, "shared-key")
        .unwrap_err();
    assert!(refusal.to_string().contains("access denied"), "{refusal}");
    assert!(store.revision(c).is_err());
    let publisher_config = root.join("publisher.json");
    let publisher = TlsPeer::new(&endpoint, &publisher_config).unwrap();
    let other_config = root.join("second.json");
    let other = TlsPeer::new(&endpoint, &other_config).unwrap();
    let wrong = publisher
        .push_history(&colleague, &"0".repeat(32), &main, c, lease, "shared-key")
        .unwrap_err();
    assert!(
        wrong.to_string().contains("store does not match"),
        "{wrong}"
    );
    assert!(store.revision(c).is_err());

    let target = NativeFetchTarget::pin(&colleague).unwrap();
    let lease = lease.unwrap();
    let lease_arg = format!("{}:{b}", lease.generation);
    let first_push = cli(&colleague)
        .args([
            "push",
            &endpoint,
            "--revision",
            &c.to_string(),
            "--expect",
            &lease_arg,
            "--request-key",
            "shared-key",
            "--delta",
            "--store",
            &id,
            "--tls-config",
        ])
        .arg(&publisher_config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let second = other
        .push_delta_from(&target, &id, &main, c, lease, "shared-key")
        .unwrap();
    let first_result = first_push.wait_with_output().unwrap();
    let current = store.reference(&main).unwrap().unwrap();
    assert_eq!(
        (current.generation, current.revision),
        (lease.generation + 1, c)
    );
    assert_eq!(store.status().unwrap().revision, Some(b));
    assert_eq!(
        fs::read(holder.join("tracked")).unwrap(),
        b"small immediate follow-up"
    );
    assert!(store.receipt("shared-key").unwrap().is_none());
    match second {
        NativePublication::Published(_) => assert!(
            !first_result.status.success()
                && String::from_utf8_lossy(&first_result.stderr).contains("stale reference lease"),
            "{first_result:?}"
        ),
        NativePublication::Stale { observed, .. } => {
            assert_eq!(observed, Some(current));
            assert!(first_result.status.success(), "{first_result:?}");
        }
        NativePublication::Retired { .. } | NativePublication::NotRecorded => {
            panic!("main is live and has a durable result")
        }
    }
    let first_is_winner = first_result.status.success();
    assert!(matches!(
        other.publication(&id, "unregistered").unwrap(),
        NativePublication::NotRecorded
    ));
    let d = commit(&colleague, b"next authored change", "fourth");
    let publish_next = cli(&colleague)
        .args(["push", &endpoint, "--tls-config"])
        .arg(&publisher_config)
        .output()
        .unwrap();
    let printed = String::from_utf8_lossy(&publish_next.stderr);
    assert!(
        printed.contains(&id) && printed.contains("--request-key") && printed.contains("--delta")
    );
    success(publish_next);
    assert_eq!(store.reference(&main).unwrap().unwrap().revision, d);
    let key = "publish-once";
    let alt: avc::repository::RefName = "team/review".parse().unwrap();
    // Drop the CLI acknowledgement pipe. The user never sees a successful
    // response, but the authenticated result must be recoverable after restart.
    let mut unacknowledged = cli(&colleague)
        .args([
            "push",
            &endpoint,
            "--ref",
            alt.as_str(),
            "--revision",
            &d.to_string(),
            "--expect",
            "absent",
            "--request-key",
            key,
            "--store",
            &id,
            "--tls-config",
        ])
        .arg(&publisher_config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(unacknowledged.stdout.take());
    let failed_ack = unacknowledged.wait_with_output().unwrap();
    assert!(
        !failed_ack.status.success()
            && String::from_utf8_lossy(&failed_ack.stderr).contains("Broken pipe"),
        "{failed_ack:?}"
    );
    assert_eq!(store.reference(&alt).unwrap().unwrap().revision, d);
    // No status result exists for a different grant with the same key.
    assert!(matches!(
        other.publication(&id, key).unwrap(),
        NativePublication::NotRecorded
    ));
    let published = store.reference(&alt).unwrap().unwrap();
    let change_lifecycle = |action: &str, value: avc::repository::RefValue| {
        success(
            cli(&holder)
                .args([
                    "ref",
                    action,
                    alt.as_str(),
                    "--expect",
                    &format!("{}:{}", value.generation, value.revision),
                    "--request-key",
                    action,
                ])
                .output()
                .unwrap(),
        )
    };
    let retired_output = change_lifecycle("retire", published);
    let avc::repository::RefState::Retired(retired) = store.reference_state(&alt).unwrap() else {
        panic!("expected retained retirement");
    };
    assert!(retired_output.contains("state=retired"));
    assert!(
        success(
            cli(&holder)
                .args(["ref", "show", alt.as_str()])
                .output()
                .unwrap()
        )
        .contains("state=retired")
    );
    assert!(!success(cli(&holder).args(["ref", "list"]).output().unwrap()).contains(alt.as_str()));
    assert!(
        publisher
            .observe(&alt)
            .unwrap_err()
            .to_string()
            .contains("retired")
    );
    assert!(
        reader
            .download(&alt, Some(d))
            .unwrap_err()
            .to_string()
            .contains("retired")
    );
    for (expected, request_key) in [
        (None, "absent-while-retired"),
        (Some(published), "live-while-retired"),
    ] {
        assert!(matches!(
            publisher.push_history(&colleague, &id, &alt, d, expected, request_key).unwrap(),
            NativePublication::Retired { name, observed } if name == alt && observed == retired
        ));
    }
    assert_eq!(
        store.reference_state(&alt).unwrap(),
        avc::repository::RefState::Retired(retired)
    );
    drop(service);

    let (_service, endpoint) = Server::start(&holder, &root.join("service.json"));
    let publisher = TlsPeer::new(&endpoint, &publisher_config).unwrap();
    let reopened = change_lifecycle("reopen", retired);
    assert!(reopened.contains("state=live"));
    assert_eq!(
        store.reference(&alt).unwrap().unwrap().generation,
        retired.generation + 1
    );
    assert_eq!(change_lifecycle("retire", published), retired_output);
    for (expected, request_key) in [
        (None, "absent-while-retired"),
        (Some(published), "live-while-retired"),
    ] {
        assert!(matches!(
            publisher.publication(&id, request_key).unwrap(),
            NativePublication::Retired { name, observed } if name == alt && observed == retired
        ));
        assert!(matches!(
            publisher.push_history(&colleague, &id, &alt, d, expected, request_key).unwrap(),
            NativePublication::Retired { name, observed } if name == alt && observed == retired
        ));
    }
    let other = TlsPeer::new(&endpoint, &other_config).unwrap();
    assert!(
        matches!(publisher.publication(&id, key).unwrap(), NativePublication::Published(r) if r.name == alt && r.after.revision == d)
    );
    let status = cli(&root)
        .args([
            "push-status",
            &endpoint,
            "--store",
            &id,
            "--request-key",
            "shared-key",
            "--tls-config",
        ])
        .arg(&publisher_config)
        .output()
        .unwrap();
    assert_eq!(status.status.success(), first_is_winner);
    assert!(String::from_utf8_lossy(&status.stdout).contains(&c.to_string()));
    let winner = if first_is_winner { &publisher } else { &other };
    let loser = if first_is_winner { &other } else { &publisher };
    assert!(
        matches!(winner.push_delta_from(&target, &id, &main, c, lease, "shared-key").unwrap(), NativePublication::Published(r) if r.after == current)
    );
    assert!(
        matches!(loser.push_delta_from(&target, &id, &main, c, lease, "shared-key").unwrap(), NativePublication::Stale { observed: Some(v), .. } if v == current)
    );
    assert!(
        winner
            .push_history(&colleague, &id, &main, c, Some(lease), "shared-key")
            .unwrap_err()
            .to_string()
            .contains("key was reused")
    );
    let now = store.reference(&main).unwrap().unwrap();
    assert_eq!((now.generation, now.revision), (current.generation + 1, d));

    // A release tag uses the same authenticated, pinned object custody as
    // ordinary publication, but neither same-tip nor fast-forward can move it.
    let tag = "tags/v1".parse().unwrap();
    for _ in 0..2 {
        assert!(
            matches!(publisher.push_history(&colleague, &id, &tag, b, None, "tag-v1").unwrap(),
                NativePublication::Published(r) if r.after.revision == b && r.after.generation == 1)
        );
    }
    let locked_tag = store.reference(&tag).unwrap().unwrap();
    assert!(
        publisher
            .push_delta_from(&target, &id, &tag, d, locked_tag, "move-tag")
            .is_err()
    );
    assert!(
        matches!(publisher.push_history(&colleague, &id, &tag, d, None, "race-tag").unwrap(),
            NativePublication::Stale { observed: Some(v), .. } if v == locked_tag)
    );
    assert_eq!(store.reference(&tag).unwrap(), Some(locked_tag));

    // Neither a matching revision ID nor intact live bytes establish custody.
    // Delete a retained historical blob from the disposable receiver only.
    let reader = TlsPeer::new(&endpoint, &tls).unwrap();
    let target = NativeFetchTarget::pin(&colleague).unwrap();
    let same = reader.download_for_pull(&main, d).unwrap();
    let delta_target = NativeFetchTarget::pin(&colleague).unwrap();
    let delta = reader.download_for_pull(&main, b).unwrap();
    assert_eq!(delta.pin(), now);
    let missing = Id::hash(avc::BLOB_KIND, &first).unwrap();
    let db = rusqlite::Connection::open_with_flags(
        colleague.join(".avc/store.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .unwrap();
    db.execute_batch("DROP TRIGGER objects_no_delete").unwrap();
    assert_eq!(
        db.execute(
            "DELETE FROM objects WHERE id = ?1",
            [missing.to_bytes().unwrap().as_slice()]
        )
        .unwrap(),
        1
    );
    drop(db);
    let put = "retained-check".parse().unwrap();
    assert!(
        matches!(target.receive_pull(same, &put, None, "bad-custody"), Err(avc::repository::Error::MissingObject(id)) if id == missing)
    );
    assert!(clone.reference(&put).unwrap().is_none());
    assert!(clone.receipt("bad-custody").unwrap().is_none());
    assert!(
        matches!(delta_target.receive_pull(delta, &incoming, Some(clone.reference(&incoming).unwrap().unwrap()), "bad-delta-base"), Err(avc::repository::Error::MissingObject(id)) if id == missing)
    );
    assert!(clone.receipt("bad-delta-base").unwrap().is_none());

    // An authenticated, verified response is still not permission to write
    // into a different destination that has appeared at the same path.
    let original = root.join("receiver-to-replace");
    fs::create_dir(&original).unwrap();
    Repository::init(&original).unwrap();
    let target = NativeFetchTarget::pin(&original).unwrap();
    let delta = reader.download_for_pull(&main, b).unwrap();
    fs::rename(&original, root.join("replaced-receiver")).unwrap();
    fs::create_dir(&original).unwrap();
    let replacement = Repository::init(&original).unwrap();
    let error = target
        .receive_pull(delta, &put, None, "wrong-instance")
        .unwrap_err();
    assert!(error.to_string().contains("project changed"), "{error}");
    assert!(replacement.reference(&put).unwrap().is_none());
}

#[test]
fn recover_a_publication_when_the_authenticated_connection_loses_its_reply() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    let work = root.join("work");
    fs::create_dir(&holder).unwrap();
    fs::create_dir(&work).unwrap();
    let server_repo = Repository::init(&holder).unwrap();
    let client_repo = Repository::init(&work).unwrap();
    let tip = commit(&work, b"author once", "candidate");
    let mut body = Vec::new();
    client_repo.export_history(&mut body).unwrap();
    generate_ca(&root, "ca");
    generate_leaf(&root, "holder", "serverAuth", "2");
    generate_leaf(&root, "client", "clientAuth", "3");
    let identity = root.join("client.json");
    fs::write(
        &identity,
        r#"{"ca":"ca.pem","certificate":"client.pem","key":"client.key"}"#,
    )
    .unwrap();
    let service = root.join("service.json");
    fs::write(&service, r#"{"listen":"127.0.0.1:0","tls":{"ca":"ca.pem","certificate":"holder.pem","key":"holder.key"},"writers":["client.pem"]}"#).unwrap();
    let (server, endpoint) = Server::start(&holder, &service);
    let peer = TlsPeer::new(&endpoint, &identity).unwrap();
    let name = "release".parse().unwrap();
    let key = "lost-wire-reply";
    let (store, lease) = peer.observe(&name).unwrap();
    assert_eq!(lease, None);

    let address = endpoint.strip_prefix("avc+https://").unwrap();
    let headers = serde_json::json!({"store": store, "name": name.as_str(), "revision": tip.to_string(), "key": key, "expected": null});
    let req = http::Request::post(format!("https://{address}/v1/publish"))
        .header("content-type", "application/octet-stream")
        .header("content-length", body.len())
        .header("avc-intent", URL_SAFE_NO_PAD.encode(headers.to_string()))
        .body(())
        .unwrap();
    let published = lose_tls_reply(&root, address, req, body, || {
        server_repo.reference(&name).unwrap()
    });
    assert_eq!((published.generation, published.revision), (1, tip));
    drop(server);
    let (_server, endpoint) = Server::start(&holder, &service);
    let recovered = TlsPeer::new(&endpoint, &identity).unwrap();
    assert!(
        matches!(recovered.publication(&store, key).unwrap(), NativePublication::Published(r) if r.after == published)
    );
    assert!(
        matches!(recovered.push_history(&work, &store, &name, tip, None, key).unwrap(), NativePublication::Published(r) if r.after == published)
    );
    assert_eq!(server_repo.reference(&name).unwrap(), Some(published));
}

fn lose_tls_reply<T>(
    root: &Path,
    address: &str,
    request: http::Request<()>,
    body: Vec<u8>,
    observed: impl Fn() -> Option<T>,
) -> T {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject as _};
    assert!(
        body.len() < 16 * 1024,
        "request needs no flow-control reads"
    );
    let mut trust = rustls::RootCertStore::empty();
    trust
        .add(CertificateDer::from_pem_file(root.join("ca.pem")).unwrap())
        .unwrap();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(trust)
    .with_client_auth_cert(
        vec![CertificateDer::from_pem_file(root.join("client.pem")).unwrap()],
        PrivateKeyDer::from_pem_file(root.join("client.key")).unwrap(),
    )
    .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
            let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
                .connect(ServerName::try_from("127.0.0.1").unwrap(), tcp)
                .await
                .unwrap();
            let blocked = Arc::new(AtomicBool::new(false));
            let (sender, connection) = h2::client::handshake(WithheldReads(tls, blocked.clone()))
                .await
                .unwrap();
            let client = tokio::spawn(connection);
            let mut sender = sender.ready().await.unwrap();
            blocked.store(true, Ordering::Relaxed);
            let (answer, mut send) = sender.send_request(request, false).unwrap();
            send.send_data(bytes::Bytes::from(body), true).unwrap();
            let result = loop {
                assert!(!client.is_finished(), "client closed before admission");
                if let Some(value) = observed() {
                    break value;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            // The reference committed, but the response could not reach the
            // h2 client. Close the socket before it can read again.
            client.abort();
            assert!(client.await.unwrap_err().is_cancelled());
            assert!(answer.await.is_err(), "got a reply after transport loss");
            result
        })
        .await
        .expect("request should commit while response reads are withheld")
    })
}

#[test]
fn maintain_published_refs_with_an_explicit_grant_and_exact_replay() {
    use avc::repository::{RefName, RefState, RefValue};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    fs::create_dir(&holder).unwrap();
    let mut repo = Repository::init(&holder).unwrap();
    let revision = commit(&holder, b"reviewed", "topic");
    let topic: RefName = "topic".parse().unwrap();
    let race: RefName = "race".parse().unwrap();
    let tag: RefName = "tags/keep".parse().unwrap();
    let live = repo
        .set_reference(&topic, revision, 0, "publish-topic")
        .unwrap()
        .after;
    assert_eq!(
        repo.set_reference(&race, revision, 0, "publish-race")
            .unwrap()
            .after,
        live
    );
    let tagged = repo.create_tag(&tag, revision, "tag").unwrap().after;
    let selection = repo.status().unwrap();
    let sender = root.join("colleague");
    Repository::clone_native(&holder, &race, Some(revision), &sender).unwrap();
    let candidate = commit(&sender, b"authored by colleague", "follow-up");
    fs::write(holder.join("tracked"), b"uncommitted editor data").unwrap();

    generate_ca(&root, "ca");
    generate_leaf(&root, "holder", "serverAuth", "2");
    for (name, serial) in [
        ("client", "3"),
        ("alternate", "4"),
        ("writer", "5"),
        ("reader", "6"),
        ("both", "7"),
    ] {
        generate_leaf(&root, name, "clientAuth", serial);
        fs::write(
            root.join(format!("{name}.json")),
            format!(r#"{{"ca":"ca.pem","certificate":"{name}.pem","key":"{name}.key"}}"#),
        )
        .unwrap();
    }
    let config = root.join("service.json");
    fs::write(&config, r#"{"listen":"127.0.0.1:0","tls":{"ca":"ca.pem","certificate":"holder.pem","key":"holder.key"},"readers":["reader.pem","both.pem"],"writers":["writer.pem","both.pem"],"maintainers":["client.pem","alternate.pem"]}"#).unwrap();
    let connect = |endpoint: &str, who: &str| {
        TlsPeer::new(endpoint, &root.join(format!("{who}.json"))).unwrap()
    };
    let (server, endpoint) = Server::start(&holder, &config);
    let chief = connect(&endpoint, "client");
    let (store, state) = chief.reference_state(&topic).unwrap();
    assert_eq!(state, RefState::Live(live));
    assert_eq!(
        chief
            .reference_state(&"unknown".parse().unwrap())
            .unwrap()
            .1,
        RefState::Absent
    );
    let chief = chief.bind_store(&store).unwrap();
    for who in ["reader", "writer", "both"] {
        let other = connect(&endpoint, who).bind_store(&store).unwrap();
        assert!(
            other
                .reference_state(&topic)
                .unwrap_err()
                .to_string()
                .contains("access denied")
        );
        assert!(
            other
                .retire_reference(&topic, live, "denied")
                .unwrap_err()
                .to_string()
                .contains("access denied")
        );
    }
    assert!(
        chief
            .observe(&topic)
            .unwrap_err()
            .to_string()
            .contains("access denied")
    );
    assert!(
        chief
            .download(&topic, None)
            .unwrap_err()
            .to_string()
            .contains("access denied")
    );
    assert!(
        chief
            .publication(&store, "anything")
            .unwrap_err()
            .to_string()
            .contains("access denied")
    );
    assert!(chief.retire_reference(&tag, tagged, "protected").is_err());
    assert_eq!(repo.reference(&tag).unwrap(), Some(tagged));
    let wrong = if store == "0".repeat(32) {
        "1".repeat(32)
    } else {
        "0".repeat(32)
    };
    assert!(
        connect(&endpoint, "client")
            .bind_store(&wrong)
            .unwrap()
            .retire_reference(&topic, live, "wrong-store")
            .unwrap_err()
            .to_string()
            .contains("store does not match")
    );
    assert_eq!(repo.reference(&topic).unwrap(), Some(live));

    let address = endpoint.strip_prefix("avc+https://").unwrap();
    let key = "close-topic";
    let body = serde_json::to_vec(&serde_json::json!({
        "store": store, "name": topic.as_str(), "action": "retire", "key": key,
        "expected": {"revision": revision.to_string(), "generation": live.generation}
    }))
    .unwrap();
    let req = http::Request::post(format!("https://{address}/v1/ref-lifecycle"))
        .header("content-type", "application/json")
        .header("content-length", body.len())
        .body(())
        .unwrap();
    let retired = lose_tls_reply(&root, address, req, body, || {
        match repo.reference_state(&topic).unwrap() {
            RefState::Retired(tip) => Some(tip),
            _ => None,
        }
    });
    assert_eq!(
        retired,
        RefValue {
            revision,
            generation: live.generation + 1
        }
    );
    drop(server);
    let (_server, endpoint) = Server::start(&holder, &config);
    let chief = connect(&endpoint, "client").bind_store(&store).unwrap();
    let writer = connect(&endpoint, "writer").bind_store(&store).unwrap();
    let alternate = connect(&endpoint, "alternate").bind_store(&store).unwrap();
    let reader = connect(&endpoint, "reader").bind_store(&store).unwrap();
    assert!(
        reader
            .download(&topic, None)
            .unwrap_err()
            .to_string()
            .contains("retired")
    );
    assert!(
        !reader
            .references(None, 20)
            .unwrap()
            .refs
            .iter()
            .any(|entry| entry.name == topic)
    );
    assert!(
        matches!(writer.push_history(&sender, &store, &topic, candidate, Some(live), "while-closed").unwrap(), NativePublication::Retired { observed, .. } if observed == retired)
    );

    // Read and change the remote without a local repository or Git.
    let shown = success(
        Command::new(env!("CARGO_BIN_EXE_avc"))
            .current_dir(&root)
            .env("PATH", "")
            .args([
                "ref",
                "show",
                "topic",
                "--peer",
                &endpoint,
                "--tls-config",
                "alternate.json",
                "--store",
                &store,
            ])
            .output()
            .unwrap(),
    );
    assert!(
        shown.contains("state=retired")
            && shown.contains(&format!("generation={}", retired.generation))
    );
    // Another granted leaf can use the same client key for a distinct operation.
    let reopened = success(
        cli(&root)
            .args([
                "ref",
                "reopen",
                "topic",
                "--peer",
                &endpoint,
                "--tls-config",
                "alternate.json",
                "--store",
                &store,
                "--request-key",
                key,
                "--expect",
                &format!("{}:{revision}", retired.generation),
            ])
            .output()
            .unwrap(),
    );
    assert!(reopened.contains("state=live"));
    let recovered = success(
        cli(&root)
            .args([
                "ref",
                "retire",
                "topic",
                "--peer",
                &endpoint,
                "--tls-config",
                "client.json",
                "--store",
                &store,
                "--request-key",
                key,
                "--expect",
                &format!("{}:{revision}", live.generation),
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(
        recovered,
        format!(
            "ref=topic revision={revision} generation={} request={key} operation=ref-retire state=retired\n",
            retired.generation
        )
    );
    assert_eq!(
        chief.reference_state(&topic).unwrap().1,
        RefState::Live(RefValue {
            revision,
            generation: retired.generation + 1
        })
    );
    let reuse = chief.reopen_reference(&topic, retired, key).unwrap_err();
    assert!(reuse.to_string().contains("key was reused"), "{reuse}");
    assert!(
        alternate
            .retire_reference(&topic, live, "old-lease")
            .unwrap_err()
            .to_string()
            .contains("exact lease")
    );
    assert!(
        repo.receipt(key).unwrap().is_none(),
        "remote keys are not local receipts"
    );

    let (closed, pushed) = std::thread::scope(|scope| {
        let closed = scope.spawn(|| chief.retire_reference(&race, live, "race-close"));
        let pushed = writer
            .push_history(&sender, &store, &race, candidate, Some(live), "race-push")
            .unwrap();
        (closed.join().unwrap(), pushed)
    });
    match (closed, pushed) {
        (Ok(receipt), NativePublication::Retired { observed, .. }) => {
            assert_eq!(receipt.after, observed);
            assert_eq!(
                repo.reference_state(&race).unwrap(),
                RefState::Retired(observed)
            );
        }
        (Err(error), NativePublication::Published(receipt)) => {
            assert!(error.to_string().contains("exact lease"), "{error}");
            assert_eq!(
                repo.reference_state(&race).unwrap(),
                RefState::Live(receipt.after)
            );
        }
        other => panic!("competing exact leases must have one winner: {other:?}"),
    }
    assert_eq!(repo.status().unwrap(), selection);
    assert_eq!(
        fs::read(holder.join("tracked")).unwrap(),
        b"uncommitted editor data"
    );
}

#[test]
fn configured_peer_streamlines_daily_sync_and_refuses_a_replacement_store() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let holder = root.join("holder");
    fs::create_dir(&holder).unwrap();
    let mut repo = Repository::init(&holder).unwrap();
    let name = "release".parse().unwrap();
    let a = commit(&holder, b"first", "first");
    let tip = repo.set_reference(&name, a, 0, "first").unwrap().after;
    generate_ca(&root, "ca");
    generate_leaf(&root, "holder", "serverAuth", "2");
    generate_leaf(&root, "client", "clientAuth", "3");
    fs::write(
        root.join("client.json"),
        r#"{"ca":"ca.pem","certificate":"client.pem","key":"client.key"}"#,
    )
    .unwrap();
    let config = root.join("service.json");
    let serving = r#"{"listen":"127.0.0.1:0","tls":{"ca":"ca.pem","certificate":"holder.pem","key":"holder.key"},"readers":["client.pem"],"writers":["client.pem"]}"#;
    fs::write(&config, serving).unwrap();
    let (server, endpoint) = Server::start(&holder, &config);
    success(
        cli(&root)
            .args([
                "clone",
                &endpoint,
                "editor",
                "--ref",
                "release",
                "--tls-config",
                "client.json",
            ])
            .output()
            .unwrap(),
    );
    let editor = root.join("editor");
    let run = |args: &[&str]| cli(&editor).args(args).output().unwrap();
    let refuse = |args: &[&str], detail: &str| {
        let result = run(args);
        assert!(
            !result.status.success() && String::from_utf8_lossy(&result.stderr).contains(detail),
            "{args:?}: {result:?}"
        );
    };
    refuse(&["fetch"], "no native peer configured");
    let add = ["peer", "add", &endpoint, "--tls-config", "../client.json"];
    let configured = success(run(&add));
    assert!(configured.contains("branch=\"release\"") && configured.contains("ref=\"release\""));
    assert_eq!(success(run(&["peer", "show"])), configured);
    refuse(&add, "already configured");
    refuse(&["pull", "--ref", "main"], "explicit PEER");
    let target = NativeFetchTarget::pin(&editor).unwrap();
    let binding = target.peer_binding().unwrap().unwrap();
    let incoming = binding.incoming();
    assert!(target.reference(&incoming).unwrap().is_none());
    assert!(success(run(&["pull"])).contains("already contains"));
    let b = commit(&holder, b"second", "second");
    repo.set_reference(&name, b, tip.generation, "second")
        .unwrap();
    success(run(&["fetch"]));
    assert_eq!(target.reference(&incoming).unwrap().unwrap().revision, b);
    assert_eq!(fs::read(editor.join("tracked")).unwrap(), b"first");
    fs::write(editor.join("notes"), b"open notes").unwrap();
    success(run(&["pull"]));
    assert_eq!(fs::read(editor.join("tracked")).unwrap(), b"second");
    assert_eq!(fs::read(editor.join("notes")).unwrap(), b"open notes");
    // Changing only the attachment generation at the same revision still
    // invalidates a prior pull pin before configured ref reception.
    let basis = Repository::pin_branch_advance(&editor).unwrap();
    success(run(&["branch", "detach"]));
    refuse(&["peer", "show"], "no native peer configured");
    success(run(&["branch", "attach", "release"]));
    assert!(target.configured_peer(Some(&basis)).is_err());

    // Two linked directories share objects, not their branch's default route.
    let topic = root.join("topic-editor");
    success(run(&["branch", "create", "topic", &b.to_string()]));
    success(run(&[
        "worktree",
        "add",
        topic.to_str().unwrap(),
        "--branch",
        "topic",
    ]));
    let topic_run = |args: &[&str]| cli(&topic).args(args).output().unwrap();
    for action in ["fetch", "pull", "push"] {
        let result = topic_run(&[action]);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("no native peer configured"));
    }
    let topic_config = success(topic_run(&[
        "peer",
        "add",
        &endpoint,
        "--ref",
        "staging",
        "--tls-config",
        "../client.json",
    ]));
    assert!(topic_config.contains("branch=\"topic\"") && topic_config.contains("ref=\"staging\""));
    let topic_target = NativeFetchTarget::pin(&topic).unwrap();
    let topic_incoming = topic_target.peer_binding().unwrap().unwrap().incoming();
    assert_ne!(topic_incoming, incoming);
    success(topic_run(&["push"]));
    assert_eq!(
        repo.reference(&"staging".parse().unwrap())
            .unwrap()
            .unwrap()
            .revision,
        b
    );
    assert_eq!(repo.reference(&name).unwrap().unwrap().revision, b);
    success(topic_run(&["fetch"]));
    assert_eq!(
        topic_target
            .reference(&topic_incoming)
            .unwrap()
            .unwrap()
            .revision,
        b
    );
    assert_eq!(success(run(&["peer", "show"])), configured);

    success(topic_run(&["branch", "detach"]));
    success(run(&["branch", "rename", "topic", "renamed"]));
    success(topic_run(&["branch", "attach", "renamed"]));
    let renamed = success(topic_run(&["peer", "show"]));
    assert_eq!(
        renamed,
        topic_config.replace("branch=\"topic\"", "branch=\"renamed\"")
    );
    assert!(success(topic_run(&["pull"])).contains("already contains"));
    success(topic_run(&["branch", "detach"]));
    success(run(&["branch", "delete", "renamed"]));
    success(topic_run(&["branch", "new", "renamed"]));
    assert!(topic_target.peer_binding().unwrap().is_none());
    assert_eq!(
        topic_target
            .reference(&topic_incoming)
            .unwrap()
            .unwrap()
            .revision,
        b
    );
    assert_eq!(success(run(&["peer", "show"])), configured);

    let c = commit(&editor, b"third", "third");
    fs::write(editor.join("tracked"), b"not authored").unwrap();
    success(run(&["push"]));
    assert_eq!(repo.reference(&name).unwrap().unwrap().revision, c);
    assert_eq!(fs::read(holder.join("tracked")).unwrap(), b"second");
    assert_eq!(fs::read(editor.join("tracked")).unwrap(), b"not authored");
    fs::write(editor.join("tracked"), b"third").unwrap();

    // The same TLS identity, socket, ref and revision do not identify a store.
    // A new store with the same tip must not be accepted by either history route.
    let replacement = root.join("replacement");
    let mut other = Repository::clone_native(&holder, &name, Some(c), &replacement)
        .map(|_| Repository::open(&replacement).unwrap())
        .unwrap();
    other.set_reference(&name, c, 0, "replacement").unwrap();
    drop(server);
    fs::write(
        &config,
        serving.replace(
            "127.0.0.1:0",
            endpoint.strip_prefix("avc+https://").unwrap(),
        ),
    )
    .unwrap();
    let (_server, new_endpoint) = Server::start(&replacement, &config);
    assert_eq!(endpoint, new_endpoint);
    let before = target.reference(&incoming).unwrap();
    let listing = TlsPeer::new(&endpoint, &root.join("client.json"))
        .unwrap()
        .bind_store(&binding.store)
        .unwrap()
        .references(None, 20)
        .err()
        .unwrap();
    assert!(listing.to_string().contains("store does not match"));
    for action in ["fetch", "pull", "push"] {
        refuse(&[action], "store does not match");
        assert_eq!(target.reference(&incoming).unwrap(), before);
    }
    assert_eq!(success(run(&["peer", "show"])), configured);
    success(run(&["peer", "remove"]));
    refuse(&["peer", "show"], "no native peer configured");
    success(run(&add));
    let rebound = target.peer_binding().unwrap().unwrap();
    assert_ne!(binding.store, rebound.store);
    assert_ne!(incoming, rebound.incoming());
    assert_eq!(target.reference(&incoming).unwrap(), before);
    assert!(target.reference(&rebound.incoming()).unwrap().is_none());
    assert!(success(run(&["pull"])).contains("already contains"));
}
