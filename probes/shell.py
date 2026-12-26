"""Run a fixed Shell trace against the real CLI, including log paging."""
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
import pty
import re
import select
import time
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread


class Server(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(data)
        outputs = [json.loads(x["output"]) for x in data["input"] if x.get("type") == "function_call_output"]
        if not outputs:
            item = dict(type="function_call", name="shell", arguments=json.dumps({"command":"sh ./emit.sh"}))
        elif len(outputs) == 1 and outputs[0].get("output_path"):
            item = dict(type="function_call", name="grep", arguments=json.dumps(
                {"path":outputs[0]["output_path"], "pattern":"build-id"}))
        else:
            item = dict(type="message", role="assistant", content=[dict(type="output_text", text="done")])
        body = json.dumps(dict(status="completed", output=[item])).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def run(exe, home, server):
    provider = dict(protocol="responses", baseUrl=f"http://127.0.0.1:{server.server_port}", contextWindow=131072)
    folder = home / ".octoii"
    folder.mkdir()
    (folder / "config.json").write_text(json.dumps(dict(model="fixture/demo", providers=dict(fixture=provider), shellLogRetentionDays=7)))
    (home / "emit.sh").write_text("echo run >> count\necho build-id=42\nawk 'BEGIN {for(i=1;i<=2500;i++)print i}'\necho END\nexit 3\n")
    server.requests = []
    result = subprocess.run([exe,"--shell","-p","--json","run fixture"],cwd=home,env=dict(HOME=str(home),PATH="/bin:/usr/bin"),
                            text=True, input="", capture_output=True, timeout=30)
    assert result.returncode == 0, (result.returncode, result.stdout[:200], result.stderr[:1300])
    assert (home / "count").read_text() == "run\n"
    assert len(server.requests) == 3, len(server.requests)
    outputs = [json.loads(x["output"]) for x in server.requests[-1]["input"] if x.get("type") == "function_call_output"]
    assert outputs[0]["truncated"] and outputs[0]["exit_code"] == 3 and "END" in outputs[0]["text"]
    assert "build-id" not in outputs[0]["text"]
    assert "build-id=42" in outputs[1]["text"], outputs[1]
    log = Path(outputs[0]["output_path"])
    assert log.read_text().splitlines()[0] == "build-id=42" and log.stat().st_mode & 0o777 == 0o600
    print("Shell full log, failure diagnostics and targeted grep OK")
    original_id = json.loads(result.stdout.splitlines()[-1])["threadId"]
    master, slave = pty.openpty()
    try:
        with subprocess.Popen([exe, "--shell", "-r", original_id], cwd=home,
                              env=dict(HOME=str(home), PATH="/bin:/usr/bin"),
                              stdin=slave, stdout=slave, stderr=slave) as process:
            try:
                os.write(master, b"/fork\n/exit\n")
                assert process.wait(timeout=12) == 0
                assert select.select([master], [], [], 1)[0]
                match = re.search(rb"Forked (th[0-9a-f]{16}) from", os.read(master, 8192))
                assert match
                child = match.group(1).decode()
            finally:
                if process.poll() is None:
                    process.kill()
    finally:
        os.close(master)
        os.close(slave)
    saved = log.read_bytes()
    log.unlink()
    resumed = subprocess.run([exe, "--shell", "-r", child, "-p", "--json", "check log"],
                             cwd=home, env=dict(HOME=str(home), PATH="/bin:/usr/bin"),
                             text=True, input="", capture_output=True, timeout=30)
    assert resumed.returncode == 0, resumed
    recovered = [json.loads(x["output"]) for x in server.requests[-1]["input"] if x.get("type") == "function_call_output"]
    child_log = Path(recovered[0]["output_path"])
    assert child in child_log.parts and child_log.read_bytes() == saved
    assert ".fork-" not in str(child_log)
    assert (home / "count").read_text() == "run\n"
    print("Forked shell log is independent of the parent after restart OK")
    # Change the fixture before a fresh interactive turn. The log must be
    # readable while the producer is alive and remain readable after Esc.
    server.requests = []
    (home / "emit.sh").write_text("echo running\nsleep 15\necho leaked > late\n")
    master, slave = pty.openpty()
    try:
        with subprocess.Popen([exe, "--shell", "interactive shell"], cwd=home,
                              env=dict(HOME=str(home), PATH="/bin:/usr/bin"),
                              stdin=slave, stdout=slave, stderr=slave) as process:
            try:
                deadline = time.monotonic() + 8
                while time.monotonic() < deadline:
                    active = [p for p in folder.rglob("shell-*.out") if p.read_bytes() == b"running\n"]
                    if active:
                        break
                    time.sleep(0.025)
                assert len(active) == 1
                os.write(master, b"\x1b")
                buf = b""
                while b"Cancelled." not in buf:
                    assert select.select([master], [], [], 5)[0], buf[-500:]
                    buf += os.read(master, 8192)
                assert active[0].read_bytes() == b"running\n"
                os.write(master, b"/exit\n")
                assert process.wait(timeout=8) == 0
                assert len(server.requests) == 1 and not (home / "late").exists()
            finally:
                if process.poll() is None:
                    process.kill()
    finally:
        os.close(master)
        os.close(slave)
    print("Concurrent shell log, cancellation and diagnostic preservation OK")


if __name__ == "__main__":
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()
    with TemporaryDirectory() as tmp, HTTPServer(("127.0.0.1",0), Server) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            run(binary, Path(tmp), server)
        finally:
            server.shutdown()
            thread.join()
