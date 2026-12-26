"""Change providers during a held request and restart on either side of activation."""
import json
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from tempfile import TemporaryDirectory
from threading import Event, Thread


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        s = self.server
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        s.calls.append((self.path, raw))
        first = len(s.calls) == 1
        old = self.path == "/a/responses"
        if first:
            s.started.set()
            s.release.wait(15)
        elif not old and s.mode == "after" and not s.activated.is_set():
            s.activated.set()
            s.release_new.wait(15)
        status = 503 if first and s.mode == "retry" else 200
        parts = [dict(type="message", role="assistant", content=[
            dict(type="output_text", text="first answer" if old else "second answer")])]
        if old:
            parts.insert(0, dict(type="reasoning", id="source-id", encrypted_content="private-A", summary=[]))
        data = json.dumps(dict(status="completed", output=parts) if status == 200 else {}).encode()
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            pass


def run(exe, home, server, mode):
    server.mode = mode
    server.calls = []
    server.started, server.release, server.activated, server.release_new = (Event() for _ in range(4))
    conf = home / ".octoii"
    conf.mkdir()
    cfg = conf / "config.json"
    cfg.write_text(json.dumps(dict(model="a/old", providers={
        key: dict(protocol="responses", stream=False, baseUrl=f"http://127.0.0.1:{server.server_port}/{key}",
                  contextWindow=window, imageInput=key == "a")
        for key, window in [("a", 128000), ("b", 16000)]
    })))
    env = dict(HOME=str(home))
    master, slave = pty.openpty()

    def expect(marker):
        buf = b""
        deadline = time.monotonic() + 10
        while marker not in buf:
            assert select.select([master], [], [], max(0, deadline - time.monotonic()))[0], buf[-400:]
            buf += os.read(master, 8192)
        return buf

    try:
        with subprocess.Popen([exe, "first"], cwd=home, env=env, stdin=slave, stdout=slave, stderr=slave) as p:
            try:
                assert server.started.wait(10)
                os.write(master, b"/model b/new\r")
                expect(b"Model selected for the next request.")
                os.write(master, b"/model missing/nope\r")
                expect(b"Model unchanged.")
                os.write(master, b"second guidance\r")
                expect(b"Guidance queued.")
                if mode != "before":
                    server.release.set()
                if mode == "after":
                    assert server.activated.wait(10)
                if mode == "retry":
                    assert b"second answer" in expect(b" > ")
                    os.write(master, b"/model\r")
                    assert b"b/new" in expect(b" > ")
                    os.write(master, b"/exit\r")
                    assert p.wait(timeout=10) == 0
                else:
                    p.kill()
                    p.wait(timeout=10)
            finally:
                server.release.set()
                server.release_new.set()
                if p.poll() is None:
                    p.kill()
    finally:
        os.close(master)
        os.close(slave)
    if mode != "retry":
        if mode == "after":
            # A forced wrong binding must fail before transport.
            wrong = subprocess.run([exe, "-c", "-m", "a/old", "-p", "--json"], input="", text=True,
                                   cwd=home, env=env, capture_output=True, timeout=10)
            assert wrong.returncode == 2 and json.loads(wrong.stdout)["code"] == "BindingMismatch", wrong
            assert len(server.calls) == 2
            # A matching name must not allow a changed endpoint to inherit the retry.
            original = cfg.read_bytes()
            changed = json.loads(original)
            changed["providers"]["b"]["baseUrl"] += "/moved"
            cfg.write_text(json.dumps(changed))
            try:
                moved = subprocess.run([exe, "-c", "-p", "--json"], input="", text=True,
                                       cwd=home, env=env, capture_output=True, timeout=10)
                assert moved.returncode == 2 and json.loads(moved.stdout)["code"] == "BindingMismatch", moved
                assert len(server.calls) == 2
            finally:
                cfg.write_bytes(original)
        resumed = subprocess.run([exe, "-c", "-p", "--json"], input="", text=True,
                                 cwd=home, env=env, capture_output=True, timeout=10)
        assert resumed.returncode == 0 and json.loads(resumed.stdout.splitlines()[-1])["text"] == "second answer", resumed
    routes = [route for route, _ in server.calls]
    assert routes == (["/a/responses", "/b/responses", "/b/responses"] if mode == "after"
                      else ["/a/responses", "/a/responses", "/b/responses"]), routes
    index = 1 if mode == "after" else 0
    assert server.calls[index] == server.calls[index + 1], "retry changed provider or payload"
    for route, raw in server.calls:
        request = json.loads(raw)
        old = route == "/a/responses"
        assert request["model"] == ("old" if old else "new")
        assert b"private-A" not in raw and b"source-id" not in raw
        assert raw.count(b"second guidance") == int(not old)
        assert raw.count(b"first answer") == int(not old)
        assert b"/model " not in raw
    assert json.loads(cfg.read_text())["model"] == "a/old"
    print("active switch", mode, "OK")


if __name__ == "__main__":
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()
    with ThreadingHTTPServer(("127.0.0.1", 0), Endpoint) as service:
        worker = Thread(target=service.serve_forever)
        worker.start()
        try:
            for case in ("retry", "before", "after"):
                with TemporaryDirectory() as tmp:
                    run(binary, Path(tmp), service, case)
        finally:
            service.shutdown()
            worker.join()
