"""Exercise the public OAuth store across processes with a local TLS issuer."""
from contextlib import ExitStack
import base64
import fcntl
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import select
import ssl
import subprocess
import sys
import tempfile
import threading
from urllib.parse import parse_qs, urlencode, urlsplit


def tls(root):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True, capture_output=True, timeout=15)

    (root / "extensions").write_text(
        "basicConstraints=CA:FALSE\nsubjectAltName=DNS:127.0.0.1,IP:127.0.0.1\nextendedKeyUsage=serverAuth\n")
    for name in ("ca", "issuer"):
        openssl("ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", name + ".key")
    openssl("req", "-new", "-x509", "-sha256", "-days", "1", "-key", "ca.key",
            "-subj", "/CN=Octoii Local Test CA", "-out", "ca.pem")
    openssl("req", "-new", "-key", "issuer.key", "-subj", "/CN=127.0.0.1", "-out", "issuer.csr")
    openssl("x509", "-req", "-sha256", "-days", "1", "-in", "issuer.csr", "-CA", "ca.pem",
            "-CAkey", "ca.key", "-set_serial", "2", "-extfile", "extensions", "-out", "issuer.pem")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(root / "issuer.pem", root / "issuer.key")
    return context


class Issuer(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, status, value):
        data = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        origin = self.server.origin
        url = urlsplit(self.path)
        if url.path == "/.well-known/oauth-authorization-server":
            return self.reply(200, dict(issuer=origin, authorization_endpoint=origin + "/authorize",
                                        token_endpoint=origin + "/token", response_types_supported=["code"],
                                        code_challenge_methods_supported=["S256"],
                                        authorization_response_iss_parameter_supported=True))
        if url.path == "/.well-known/oauth-protected-resource/mcp":
            return self.reply(200, dict(resource=origin + "/mcp", authorization_servers=[origin]))
        if url.path != "/authorize":
            return self.send_error(404)
        params = parse_qs(url.query)
        if (params["code_challenge_method"] != ["S256"] or params["client_id"] != ["local-test"]
                or params.get("resource") != self.server.resource):
            return self.send_error(400)
        self.server.challenge = params["code_challenge"]
        self.server.redirect = params["redirect_uri"]
        query = urlencode(dict(state=params["state"][0], code="fixture-code", iss=origin))
        return self.reply(200, dict(query=query))

    def do_POST(self):
        server = self.server
        body = self.rfile.read(int(self.headers["Content-Length"]))
        if self.path in ("/v1/responses", "/v1/messages"):
            server.requests.append((self.path, self.headers.get("Authorization"), self.headers.get("x-api-key"),
                                    self.headers.get("anthropic-version")))
            if b"probe-" in body:
                return self.send_error(400)
            if server.mode == "denied":
                return self.reply(401, {"error": {"message": "probe-runtime", "code": "probe-private-error"}})
            if server.mode == "restore" and len(server.requests) == 1:
                return self.reply(503, {"error": {"message": "probe-vault-first"}})
            if self.path == "/v1/messages":
                return self.reply(200, dict(role="assistant", stop_reason="end_turn",
                                            content=[dict(type="text", text="ok")],
                                            usage=dict(input_tokens=2, output_tokens=1)))
            message = dict(type="message", role="assistant", content=[dict(type="output_text", text="ok")])
            return self.reply(200, dict(status="completed", output=[message]))
        if self.path == "/mcp":
            if "Authorization" in self.headers or json.loads(body)["method"] != "server/discover":
                return self.send_error(400)
            return self.reply(401, {})
        params = parse_qs(body.decode())
        if self.path == "/token" and params.get("grant_type") == ["authorization_code"]:
            digest = hashlib.sha256(params["code_verifier"][0].encode()).digest()
            challenge = base64.urlsafe_b64encode(digest).rstrip(b"=").decode()
            if ([challenge] != server.challenge or params.get("resource") != server.resource
                    or params["redirect_uri"] != server.redirect or params["code"] != ["fixture-code"]):
                return self.send_error(400)
            server.challenge = None
            return self.reply(200, dict(access_token="old", refresh_token="initial",
                                        token_type="Bearer", expires_in=3600))
        server.calls.append((self.path, params))
        server.entered.set()
        if not server.release.wait(10):
            return self.send_error(500)
        self.reply(*server.answer)


def exercise(root, server, binary):
    store = root / "store"
    store.mkdir(mode=0o700)
    server.entered = threading.Event()
    server.release = threading.Event()
    server.calls = []
    server.origin = f"https://127.0.0.1:{server.server_port}"
    success = 200, dict(access_token="renewed", refresh_token="rotated", token_type="Bearer", expires_in=3600)

    def command(kind, op):
        return [binary, str(server.server_port), kind, op]

    def run(kind, op):
        result = subprocess.run(command(kind, op), cwd=root, env={**os.environ, "HOME": str(root)}, capture_output=True, timeout=20)
        assert result.returncode == 0, (kind, op, result.stderr[:300])
        assert result.stdout in (b"", b"ready\n") and not result.stderr

    def race(kind, operations):
        server.release.clear()
        server.entered.clear()
        server.calls.clear()
        with ExitStack() as stack:
            workers = []
            try:
                for op in operations:
                    worker = stack.enter_context(subprocess.Popen(command(kind, op), cwd=root,
                                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE))
                    workers.append(worker)
                    assert select.select([worker.stdout], [], [], 5)[0] and worker.stdout.readline() == b"ready\n"
                    if len(workers) == 1:
                        assert server.entered.wait(5), "Issuer did not receive the first refresh"
                # The refresh must own the same lock that login and logout use.
                with (store / "auth.lock").open("r+") as lock:
                    try:
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    except BlockingIOError:
                        pass
                    else:
                        raise AssertionError("Refresh released the write lock before publication")
                assert all(worker.poll() is None for worker in workers)
            finally:
                server.release.set()
            for worker in workers:
                out, err = worker.communicate(timeout=20)
                assert worker.returncode == 0 and not out and not err, (worker.args[-1], err[:300])
        expected = dict(grant_type=["refresh_token"], client_id=["local-test"], refresh_token=["initial"])
        if kind == "mcp":
            expected["resource"] = [f"https://127.0.0.1:{server.server_port}/mcp"]
        assert server.calls == [("/token", expected)], (kind, len(server.calls))

    for kind in ("provider", "mcp"):
        server.resource = [server.origin + "/mcp"] if kind == "mcp" else None
        path = store / ("auth.json" if kind == "provider" else "mcp-auth.json")
        run(kind, "login")
        before = path.read_bytes()
        server.release.set()
        server.answer = 503, {"error": "temporarily_unavailable"}
        run(kind, "OAuthExchangeFailed")
        assert path.read_bytes() == before
        server.answer = success
        race(kind, ["access"] * 3 + (["other"] if kind == "provider" else []))
        assert path.stat().st_mode & 0o777 == 0o600
        entry = json.loads(path.read_text())["fixture"]["oauth"]
        assert entry["access"] == "renewed" and entry["refresh"] == "rotated"
        assert entry["refreshAfter"] < entry["expires"]
        run(kind, "access")
        assert len(server.calls) == 1

        run(kind, "login")
        race(kind, ["access", "logout"])
        run(kind, "MissingCredentials")
        assert "fixture" not in json.loads(path.read_text()) and len(server.calls) == 1

        run(kind, "login")
        server.answer = 400, {"error": "invalid_grant"}
        race(kind, ["OAuthLoginRequired"] * 3)
        run(kind, "OAuthLoginRequired")
        assert len(server.calls) == 1
        assert "refresh" not in json.loads(path.read_text())["fixture"]["oauth"]
        run(kind, "logout")
        assert json.loads((store / "auth.json").read_text())["other"]["apiKey"] == "unrelated"
        print(kind, "PASS: discovery, PKCE, transient failure, one rotation, logout, invalid grant and independent records")

    # The SDK fixture has no native credential directory. Deliberately make
    # the default CLI file unusable and verify that it remains untouched.
    threads = root / "threads"
    threads.mkdir()
    settings = root / ".octoii"
    settings.mkdir(mode=0o700)
    sentinel = settings / "auth.json"
    sentinel.write_text("not JSON")
    sentinel.chmod(0o600)
    before = sentinel.stat()
    server.requests = []
    for mode in ("prepare", "drift", "restore", "stale", "denied", "anonymous", "messages"):
        server.mode = mode
        run("sdk", mode)
        if mode in ("prepare", "drift"):
            assert not server.requests
    assert server.requests == [
        ("/v1/responses", "Bearer probe-vault-first", None, None),
        ("/v1/responses", "Bearer probe-vault-next", None, None),
        ("/v1/responses", "Bearer probe-runtime", None, None),
        ("/v1/responses", None, None, None),
        ("/v1/messages", None, "probe-vault-first", "2023-06-01"),
    ]
    assert list(settings.iterdir()) == [sentinel]
    assert sentinel.stat().st_ino == before.st_ino and sentinel.read_text() == "not JSON"
    for path in threads.rglob("*"):
        if path.is_file():
            assert b"probe-" not in path.read_bytes(), path
    print("SDK PASS: custom store, restore, endpoint changes, retry, 401, anonymous and Messages")


if __name__ == "__main__":
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii-oauth-probe").resolve()
    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(("127.0.0.1", 0), Issuer) as server:
        root = Path(directory)
        server.socket = tls(root).wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            exercise(root, server, binary)
        finally:
            server.shutdown()
            thread.join()
