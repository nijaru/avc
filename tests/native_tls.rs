#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{
    Id,
    repository::{NativeFetchTarget, NativePublication, Repository, TlsPeer},
};
use std::{
    fs,
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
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
        NativePublication::NotRecorded => panic!("push never returns not-recorded"),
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
    drop(service);

    let (_service, endpoint) = Server::start(&holder, &root.join("service.json"));
    let publisher = TlsPeer::new(&endpoint, &publisher_config).unwrap();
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
    let add = [
        "peer",
        "add",
        &endpoint,
        "--ref",
        "release",
        "--tls-config",
        "../client.json",
    ];
    let configured = success(run(&add));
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
    success(run(&["branch", "new", "topic"]));
    refuse(&["push"], "configured peer is for branch");
    refuse(&["pull"], "configured peer is for branch");
    success(run(&["branch", "switch", "release"]));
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
