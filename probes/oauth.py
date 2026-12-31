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
        target = urlsplit(self.path).path if self.path.startswith("https://") else self.path
        if target in ("/v1/responses", "/v1/messages"):
            if server.mode in ("anthropic_ok", "anthropic_denied"):
                payload = json.loads(body)
                server.anthropic_requests.append((
                    self.path,
                    self.headers.get("Host"),
                    self.headers.get("Content-Type"),
                    self.headers.get("Authorization"),
                    self.headers.get("x-api-key"),
                    self.headers.get("anthropic-version"),
                    payload.get("model"),
                    payload.get("stream"),
                    "system" in payload and "messages" in payload and "max_tokens" in payload,
                ))
            else:
                server.requests.append((self.path, self.headers.get("Authorization"), self.headers.get("x-api-key"),
                                        self.headers.get("anthropic-version")))
            if b"probe-" in body:
                return self.send_error(400)
            if server.mode in ("denied", "anthropic_denied"):
                key = "probe-anthropic-env" if server.mode == "anthropic_denied" else "probe-runtime"
                return self.reply(401, {"error": {"type": "authentication_error", "message": key, "code": "probe-private-error"}})
            if server.mode == "restore" and len(server.requests) == 1:
                return self.reply(503, {"error": {"message": "probe-vault-first"}})
            if server.mode == "anthropic_ok" and target == "/v1/messages":
                frames = [
                    dict(type="message_start", message=dict(role="assistant", usage=dict(input_tokens=4, output_tokens=1))),
                    dict(type="content_block_start", index=0, content_block=dict(type="text", text="")),
                    dict(type="content_block_delta", index=0, delta=dict(type="text_delta", text="anthropic ok")),
                    dict(type="content_block_stop", index=0),
                    dict(type="message_delta", delta=dict(stop_reason="end_turn"), usage=dict(output_tokens=2)),
                    dict(type="message_stop"),
                ]
                data = "".join("data: " + json.dumps(frame) + "\n\n" for frame in frames).encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            if target == "/v1/messages":
                return self.reply(200, dict(role="assistant", stop_reason="end_turn",
                                            content=[dict(type="text", text="ok")],
                                            usage=dict(input_tokens=2, output_tokens=1)))
            message = dict(type="message", role="assistant", content=[dict(type="output_text", text="ok")])
            return self.reply(200, dict(status="completed", output=[message]))
        if self.path == "/mcp":
            try:
                request = json.loads(body)
            except ValueError:
                request = {}
            params = request.get("params") if isinstance(request, dict) else None
            meta = params.get("_meta") if isinstance(params, dict) else None
            method = request.get("method") if isinstance(request, dict) else None
            expected_meta = {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": dict(name="octoii", version="0.1.0-dev"),
                "io.modelcontextprotocol/clientCapabilities": {},
            }
            server.mcp_discoveries.append((self.headers.get("Authorization"), method, meta))
            if "Authorization" in self.headers or method != "server/discover" or meta != expected_meta:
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
    server.mcp_discoveries = []
    server.anthropic_requests = []
    server.origin = f"https://127.0.0.1:{server.server_port}"
    expected_mcp_discovery = (None, "server/discover", {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": dict(name="octoii", version="0.1.0-dev"),
        "io.modelcontextprotocol/clientCapabilities": {},
    })
    success = 200, dict(access_token="renewed", refresh_token="rotated", token_type="Bearer", expires_in=3600)

    def command(kind, op, extra=()):
        return [binary, str(server.server_port), kind, op, *extra]

    def run(kind, op, extra=(), env_extra=None):
        env = {**os.environ, "HOME": str(root)}
        if env_extra:
            env.update(env_extra)
        result = subprocess.run(command(kind, op, extra), cwd=root, env=env, capture_output=True, timeout=20)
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
        server.mcp_discoveries.clear()
        path = store / ("auth.json" if kind == "provider" else "mcp-auth.json")
        run(kind, "login")
        assert server.mcp_discoveries == ([expected_mcp_discovery] if kind == "mcp" else []), server.mcp_discoveries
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
        assert server.mcp_discoveries == ([expected_mcp_discovery] * 2 if kind == "mcp" else []), server.mcp_discoveries
        race(kind, ["access", "logout"])
        run(kind, "MissingCredentials")
        assert "fixture" not in json.loads(path.read_text()) and len(server.calls) == 1

        run(kind, "login")
        assert server.mcp_discoveries == ([expected_mcp_discovery] * 3 if kind == "mcp" else []), server.mcp_discoveries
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

    # Exercise the unmodified anthropic preset (model + contextWindow + ANTHROPIC_API_KEY)
    # through the local TLS proxy so the real default target URL, path, headers and 401 handling run.
    anthropic_store = root / "anthropic-store"
    anthropic_store.mkdir(mode=0o700)
    for mode in ("anthropic_ok", "anthropic_denied"):
        server.mode = mode
        run("sdk", mode, extra=(str(server.server_port),), env_extra={"ANTHROPIC_API_KEY": "probe-anthropic-env"})
    assert server.anthropic_requests == [
        ("https://api.anthropic.com/v1/messages", "api.anthropic.com", "application/json", None,
         "probe-anthropic-env", "2023-06-01", "claude-sonnet-4-5", True, True),
        ("https://api.anthropic.com/v1/messages", "api.anthropic.com", "application/json", None,
         "probe-anthropic-env", "2023-06-01", "claude-sonnet-4-5", True, True),
    ]
    for path in threads.rglob("*"):
        if path.is_file():
            assert b"probe-" not in path.read_bytes(), path
    print("SDK PASS: custom store, restore, endpoint changes, retry, 401, anonymous, Messages and Anthropic preset")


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
