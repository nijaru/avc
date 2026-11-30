use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub const USER: &str = "fixture";
pub const TOKEN: &str = "fixture-only-token";

pub struct HttpsServer {
    controls: tempfile::TempDir,
    port: u16,
    child: Child,
}

impl HttpsServer {
    pub fn start(root: &Path) -> Self {
        let controls = tempfile::tempdir().unwrap();
        let path = controls.path();
        let settings = path.join("tls.conf");
        fs::write(&settings, "[req]\ndistinguished_name=dn\nx509_extensions=ext\nprompt=no\n[dn]\nCN=127.0.0.1\n[ext]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,digitalSignature,keyEncipherment,keyCertSign\nsubjectAltName=IP:127.0.0.1\n").unwrap();
        let cert = path.join("certificate.pem");
        let key = path.join("key.pem");
        let output = Command::new("openssl")
            .args([
                "req", "-new", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-config",
            ])
            .arg(settings)
            .arg("-out")
            .arg(&cert)
            .arg("-keyout")
            .arg(&key)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "openssl: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let child = Command::new("python3")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/git_https.py"))
            .args([root, path, &cert, &key])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Self {
            controls,
            port: 0,
            child,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(value) = fs::read_to_string(server.controls.path().join("port")) {
                server.port = value.parse().unwrap();
                return server;
            }
            assert!(
                server.child.try_wait().unwrap().is_none(),
                "HTTPS fixture exited"
            );
            assert!(Instant::now() < deadline, "HTTPS fixture did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn url(&self, repository: &str) -> String {
        format!("https://127.0.0.1:{}/{repository}", self.port)
    }

    pub fn ca_file(&self) -> PathBuf {
        self.controls.path().join("certificate.pem")
    }

    pub fn command(&self, command: &mut Command) {
        // Merely inheriting these variables must not authenticate the request.
        command
            .env("AVC_GIT_USERNAME", USER)
            .env("AVC_GIT_TOKEN", TOKEN);
    }

    pub fn on_receive(&self, event: &str, bytes: &[u8]) {
        fs::write(self.controls.path().join(event), bytes).unwrap();
    }

    pub fn saw_webdav(&self) -> bool {
        self.controls.path().join("webdav-request").exists()
    }

    pub fn receives(&self) -> usize {
        fs::read_to_string(self.controls.path().join("receive-count"))
            .unwrap_or_default()
            .lines()
            .count()
    }
}

impl Drop for HttpsServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
