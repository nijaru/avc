"""Loopback TLS fixture using stock git http-backend, never an external host."""

import sys

print("HTTPS fixture: loading standard library", file=sys.stderr, flush=True)

import base64
import hmac
import http.server
import os
import socket
import socketserver
import ssl
import subprocess
import urllib.parse
from pathlib import Path

root, controls, cert, key = map(Path, sys.argv[1:])
auth = "Basic " + base64.b64encode(b"fixture:fixture-only-token").decode()
git_env = {
    "PATH": os.environ["PATH"],
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_PROJECT_ROOT": str(root),
    "GIT_HTTP_EXPORT_ALL": "1",
    "LC_ALL": "C",
}


class Handler(http.server.BaseHTTPRequestHandler):
    def handle(self):
        try:
            super().handle()
        except (ConnectionResetError, BrokenPipeError):
            pass  # TLS or transport intentionally refused by a client test.

    def log_message(self, *_):
        pass

    def do_GET(self):
        self.serve_git()

    def do_POST(self):
        self.serve_git()

    def do_PROPFIND(self):
        (controls / "webdav-request").touch()
        self.send_error(405, "WebDAV is not allowed")

    def serve_git(self):
        if not hmac.compare_digest(self.headers.get("Authorization", ""), auth):
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Basic realm="AVC TLS fixture"')
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        url = urllib.parse.urlsplit(self.path)
        if url.path.startswith("/redirect.git/"):
            self.send_response(307)
            self.send_header(
                "Location", self.path.replace("/redirect.git/", "/foreign.git/", 1)
            )
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        dumb = controls / "dumb-receive"
        if (
            url.path == "/foreign.git/info/refs"
            and url.query == "service=git-receive-pack"
            and dumb.exists()
        ):
            body = dumb.read_bytes()
            dumb.unlink()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        length = int(self.headers.get("Content-Length", 0))
        if self.headers.get("Transfer-Encoding") or length > 1024 * 1024:
            self.send_error(400, "fixture expects a small, fixed-length request")
            return
        data = self.rfile.read(length)
        receive = self.command == "POST" and url.path == "/foreign.git/git-receive-pack"
        if receive:
            with (controls / "receive-count").open("ab") as log:
                log.write(b"1\n")
            for marker, branch in (
                ("race-oid", "refs/heads/main"),
                ("race-topic-oid", "refs/heads/topic"),
            ):
                race = controls / marker
                if race.exists():
                    competing = race.read_text().strip()
                    race.unlink()
                    subprocess.run(
                        ["git", "--git-dir", str(root / "foreign.git"), "update-ref", branch, competing],
                        env=git_env,
                        check=True,
                        capture_output=True,
                    )
        response = subprocess.run(
            ["git", "http-backend"],
            check=False,
            input=data,
            capture_output=True,
            timeout=15,
            env={
                **git_env,
                "PATH_INFO": url.path,
                "QUERY_STRING": url.query,
                "REQUEST_METHOD": self.command,
                "REMOTE_USER": "fixture",
                "CONTENT_LENGTH": str(length),
                "CONTENT_TYPE": self.headers.get("Content-Type", ""),
                "HTTP_GIT_PROTOCOL": self.headers.get("Git-Protocol", ""),
            },
        )
        if response.returncode:
            self.send_error(500, "git http-backend failed")
            return
        if receive and (controls / "drop-reply").exists():
            (controls / "drop-reply").unlink()
            # The real Git server has finished the transaction. Only its reply
            # is lost; AVC must not infer failure or submit a second write.
            self.connection.shutdown(socket.SHUT_RDWR)
            self.close_connection = True
            return
        header, separator, body = response.stdout.partition(b"\r\n\r\n")
        if not separator:
            self.send_error(500, "invalid Git CGI response")
            return
        status, fields = 200, []
        for line in header.decode("ascii").split("\r\n"):
            name, val = line.split(":", 1)
            if name == "Status":
                status = int(val.split()[0])
            else:
                fields.append((name, val.strip()))
        if url.path == "/foreign.git/git-upload-pack":
            with (controls / "upload-bytes").open("a") as sizes:
                sizes.write(f"{len(body)}\n")
        self.send_response(status)
        for name, val in fields:
            self.send_header(name, val)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class LoopbackServer(http.server.ThreadingHTTPServer):
    def server_bind(self):
        # HTTPServer normally resolves the bound address with socket.getfqdn.
        # The fixture uses only a numeric loopback address and needs no DNS.
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address


print("HTTPS fixture: binding 127.0.0.1", file=sys.stderr, flush=True)
with LoopbackServer(("127.0.0.1", 0), Handler) as server:
    print("HTTPS fixture: loading TLS identity", file=sys.stderr, flush=True)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(cert, key)
    server.socket = tls.wrap_socket(server.socket, server_side=True)
    print("HTTPS fixture: publishing port", file=sys.stderr, flush=True)
    ready = controls / "port.tmp"
    ready.write_text(str(server.server_port))
    ready.replace(controls / "port")
    server.serve_forever()
