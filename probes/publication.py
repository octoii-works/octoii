"""Check CLI exit, publication and tool dispatch after a lost directory sync."""
import http.server
import json
import os
import pty
import select
from pathlib import Path
import subprocess
import sys
import tempfile
import threading


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        assert self.path == "/v1/responses"
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert request["store"] is False
        self.server.calls += 1
        if self.server.calls == 1:
            item = dict(type="function_call", name="write",
                        arguments=json.dumps(dict(path="marker", content="once")))
        else:
            item = dict(type="message", role="assistant", content=[dict(type="output_text", text="done")])
        reply = json.dumps(dict(status="completed", output=[item])).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)


def interactive_failure(binary, project, env):
    master, slave = pty.openpty()
    try:
        with subprocess.Popen([binary], cwd=project, env=env, stdin=slave, stdout=slave, stderr=slave) as proc:
            try:
                output = b""
                while not output.endswith(b"> "):
                    assert select.select([master], [], [], 10)[0], output
                    output += os.read(master, 32768)
                os.write(master, b"write the marker\n")
                assert proc.wait(timeout=15) == 2
                after = b""
                while select.select([master], [], [], 0)[0]:
                    after += os.read(master, 32768)
                assert after.count(b"CommitUnconfirmed") == 1, after
                assert b"resume" not in after.lower() and not after.endswith(b"> "), after
            finally:
                if proc.poll() is None:
                    proc.kill()
    finally:
        os.close(master)
        os.close(slave)


def run(binary, server, mode, output):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        home = root / "home"
        project = root / "project"
        project.mkdir()
        settings = home / ".octoii"
        settings.mkdir(parents=True, mode=0o700)
        provider = dict(baseUrl=f"http://127.0.0.1:{server.server_port}/v1", protocol="responses",
                        auth="none", stream=False, models=dict(test=dict(contextWindow=32768)))
        (settings / "config.json").write_text(json.dumps(dict(model="demo/test", providers=dict(demo=provider))))
        server.calls = 0
        env = {**os.environ, "HOME": str(home), "OCTOII_TEST_PUBLICATION": mode}
        failed = mode == "persistent"
        if output == "terminal":
            interactive_failure(binary, project, env)
        else:
            args = [binary, "-p"] + (["--json"] if output == "JSON" else []) + ["write the marker"]
            proc = subprocess.run(args, cwd=project, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                                  timeout=20, env=env)
            assert proc.returncode == (2 if failed else 0), (proc.returncode, proc.stdout, proc.stderr)
            if failed:
                assert "resume" not in (proc.stdout + proc.stderr).lower()
        thread, = (settings / "threads").iterdir()
        state = json.loads((thread / "state.json").read_text())
        history = (thread / "history" / "000001.jsonl").read_bytes()
        assert int(state["position"]["offset"]) == len(history)
        rows = [json.loads(line) for line in history.splitlines()]
        assert sum(r["type"] == "turn_end" for r in rows) == (0 if failed else 1)
        assert server.calls == (1 if failed else 2)
        if output == "JSON":
            events = [json.loads(line) for line in proc.stdout.splitlines()]
            result, = [e for e in events if e["type"] == "result"]
            assert events[-1] == result
            assert result["status"] == ("failed" if failed else "completed")
            if failed:
                assert result["code"] == "CommitUnconfirmed" and "confirm" in result["text"]
                assert not any(e.get("text") == "Running tool" for e in events)
            else:
                assert result["text"] == "done"
                assert sum(e.get("text") == "Running tool" for e in events) == 1
        elif output == "plain":
            if failed:
                assert not proc.stdout and "CommitUnconfirmed" in proc.stderr
            else:
                assert proc.stdout == "done\n"
        if failed:
            assert not (project / "marker").exists()
            assert state["position"]["revision"] == "2" and state["execution"] is not None
        else:
            assert (project / "marker").read_text() == "once" and state["execution"] is None
        print("PASS", mode, output)


if __name__ == "__main__":
    program = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii-publication-probe").resolve()
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            for mode in ("persistent", "transient"):
                for output in ("JSON", "plain"):
                    run(program, server, mode, output)
            run(program, server, "persistent", "terminal")
        finally:
            server.shutdown()
