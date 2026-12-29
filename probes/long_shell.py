"""Opt-in wall-clock verification of RFC-0003's unlimited Shell default."""
import concurrent.futures
import http.server
import json
import os
from pathlib import Path
import pty
import select
import subprocess
import tempfile
import threading
import time

binary = Path("zig-out/bin/octoii").resolve()


def run(nested):
    kind = "script" if nested else "direct"
    command = "touch started; sleep 602; touch alive; exec sleep 120"
    args = {"command": command}
    call = dict(type="function_call", name="execute" if nested else "shell",
                arguments=json.dumps({"code": f"return await tools.shell({json.dumps(args)})"} if nested else args))
    sent = []

    class Provider(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            sent.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            reply = json.dumps(dict(status="completed", output=[call])).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(reply)))
            self.end_headers()
            self.wfile.write(reply)

    with tempfile.TemporaryDirectory() as root, http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        home = Path(root) / "home"
        home.mkdir()
        workspace = Path(root) / "workspace"
        workspace.mkdir()
        settings = home / ".octoii"
        settings.mkdir(mode=0o700)
        provider = dict(baseUrl=f"http://127.0.0.1:{server.server_port}/v1", protocol="responses",
                        auth="none", stream=False, models={"test": dict(contextWindow=32768)})
        (settings / "config.json").write_text(json.dumps(dict(model="local/test", providers={"local": provider})))
        master, slave = pty.openpty()
        proc = subprocess.Popen([binary, "--shell"], cwd=workspace, env={**os.environ, "HOME": str(home)},
                                stdin=slave, stdout=slave, stderr=slave)

        def until(marker):
            buf = b""
            deadline = time.monotonic() + 10
            while marker not in buf:
                assert select.select([master], [], [], max(0, deadline - time.monotonic()))[0], buf[-400:]
                buf += os.read(master, 32768)
            return buf

        try:
            until(b"> ")
            os.write(master, b"test unlimited shell\n")
            until(b"Running tool")
            start = time.monotonic()
            for name, limit in (("started", 10), ("alive", 650)):
                while not (workspace / name).exists():
                    assert proc.poll() is None and len(sent) == 1 and time.monotonic() - start < limit, kind
                    time.sleep(0.2)
                print(kind, name, round(time.monotonic() - start, 2), flush=True)
            assert time.monotonic() - start > 600 and len(sent) == 1
            os.write(master, b"\x1b")
            assert until(b"> ").count(b"Turn cancelled") == 1 and len(sent) == 1
            os.write(master, b"/exit\n")
            assert proc.wait(timeout=10) == 0
            print("PASS", kind, flush=True)
        finally:
            if proc.poll() is None:
                os.write(master, b"\x1b")
                proc.terminate()
                proc.wait(timeout=10)
            os.close(slave)
            os.close(master)
            server.shutdown()


if __name__ == "__main__":
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        list(pool.map(run, (False, True)))
