#![cfg(any(target_os = "linux", target_os = "macos"))]

use avc::{Id, repository::Repository};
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
fn real_mtls_read_clone_fetch_and_pull_without_git() {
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
    fs::write(root.join("service.json"), r#"{"listen":"127.0.0.1:0","tls":{"ca":"ca.pem","certificate":"holder.pem","key":"holder.key"},"readers":["reader.pem"]}"#).unwrap();
    for (config, cert, ca) in [
        ("reader.json", "reader", "ca"),
        ("excluded.json", "excluded", "ca"),
        ("bad-ca.json", "reader", "wrong"),
    ] {
        fs::write(
            root.join(config),
            format!(r#"{{"ca":"{ca}.pem","certificate":"{cert}.pem","key":"{cert}.key"}}"#),
        )
        .unwrap();
    }
    let (_service, endpoint) = Server::start(&holder, &root.join("service.json"));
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
    let b = commit(&holder, b"small immediate follow-up", "second");
    store
        .set_reference(&main, b, tip.generation, "publish-b")
        .unwrap();
    let tls = root.join("reader.json");
    success(
        cli(&colleague)
            .args([
                "fetch",
                &endpoint,
                "--into",
                "incoming/main",
                "--tls-config",
            ])
            .arg(&tls)
            .output()
            .unwrap(),
    );
    let clone = Repository::open(&colleague).unwrap();
    assert_eq!(clone.status().unwrap().revision, Some(a));
    assert_eq!(fs::read(colleague.join("tracked")).unwrap(), first);
    fs::write(colleague.join("notes"), b"not in the repo").unwrap();
    success(
        cli(&colleague)
            .args(["pull", &endpoint, "--tls-config"])
            .arg(&tls)
            .output()
            .unwrap(),
    );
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
}
