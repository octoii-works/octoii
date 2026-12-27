"""Check automatic, manual and overflow compaction across native CLI processes."""
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append(request)
        status = 200
        if request["model"] == "summary":
            assert "tools" not in request
            source = json.loads(request["input"][-1]["content"])
            seq = source["history"][0]["seq"]
            text = json.dumps(dict(Rules=[], Facts=[], Decisions=[], Pending=[],
                                   Progress=[dict(text="remembered", sources=[seq])]))
        elif self.server.overflow:
            status = 400
            self.server.overflow = False
        else:
            length = 32 if self.server.mode == "measured-high" else 18000
            text = "long answer " + "x" * length if len(self.server.calls) == 1 else "ok"
        if status == 200:
            data = dict(status="completed", output=[dict(type="message", role="assistant",
                        content=[dict(type="output_text", text=text)])])
            if len(self.server.calls) == 1 and self.server.mode.startswith("measured-"):
                total = 9000 if self.server.mode == "measured-high" else 2600
                data["usage"] = dict(input_tokens=total - 100, output_tokens=100,
                                     total_tokens=total, input_tokens_details=dict(cached_tokens=2200),
                                     output_tokens_details=dict(reasoning_tokens=80))
            if len(self.server.calls) == 1 and self.server.mode == "continued":
                data["context_tokens"] = 1700
                data["usage"] = dict(input_tokens=8900, output_tokens=100, total_tokens=9000)
        else:
            data = dict(error=dict(code="context_length_exceeded"))
        body = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def scenario(exe, server, home, mode):
    server.calls = []
    server.mode = mode
    server.overflow = False
    conf = Path(home, ".octoii")
    conf.mkdir()
    provider = dict(protocol="responses", contextWindow=20000, baseUrl=f"http://127.0.0.1:{server.server_port}/v1")
    config = dict(model="local/chat", providers=dict(local=provider),
                  compaction=dict(model="local/summary", threshold=95 if mode in ("manual", "fork", "overflow") else 20, keepTurns=1))
    (conf / "config.json").write_text(json.dumps(config))

    def ask(*args):
        result = subprocess.run([exe, "-p", "--json", *args], env=dict(HOME=home), cwd=home,
                                input="", text=True, capture_output=True, timeout=12)
        assert not result.returncode, result
        return json.loads(result.stdout.splitlines()[-1])

    first = ask("start")
    if mode in ("manual", "fork"):
        master, slave = pty.openpty()
        try:
            with subprocess.Popen([exe, "-c"], stdin=slave, stdout=slave, stderr=slave,
                                  cwd=home, env=dict(HOME=home)) as process:
                try:
                    os.write(master, b"/compact\n/fork\n/exit\n" if mode == "fork" else b"/compact\n/exit\n")
                    assert process.wait(timeout=12) == 0
                    assert select.select([master], [], [], 1)[0]
                    buf = os.read(master, 8192)
                    assert b"Compacted" in buf, buf
                    if mode == "fork":
                        assert b"Forked" in buf, buf
                finally:
                    if process.poll() is None:
                        process.kill()
        finally:
            os.close(master)
            os.close(slave)
        assert len(server.calls) == 2
        if mode == "fork":
            states = {p.parent.name: p.stat().st_mtime_ns
                      for p in (conf / "threads").glob("*/*/checkpoint.json")}
            parent_time = states.pop(first["threadId"])
            child_time, = states.values()
            assert child_time >= parent_time, (child_time, parent_time)
    server.overflow = mode == "overflow"
    second = ask("-c", "continue")
    assert (first["threadId"] != second["threadId"]) == (mode == "fork")
    assert second["turnId"] in ("2", "1") if mode == "fork" else second["turnId"] == "2"
    if mode == "fork":
        parent, = (conf / "threads").glob("*/" + first["threadId"])
        child, = (conf / "threads").glob("*/" + second["threadId"])
        # The long answer was stored in the parent journal; child fork carries
        # only the latest window (summary + pinned user input + new turn).
        batches = [json.loads(line) for f in sorted((child / "journal").glob("*.jsonl"))
                   for line in f.read_text().splitlines()]
        events = [ev["data"] for b in batches for ev in b["events"]]
        fork_ev, = [e["forked"] for e in events if "forked" in e]
        inherited = [e["inherited"] for e in events if "inherited" in e]
        assert inherited[0]["source"]["thread"] == first["threadId"]
        assert fork_ev["citations"] == sum("citation" in e for e in events)
        assert len(inherited) == 1 and inherited[0]["message"]["user"]["text"] == "start"
        assert b"remembered" in (child / "checkpoint.json").read_bytes()
        assert b"long answer" not in (child / "checkpoint.json").read_bytes()
        assert all("long answer" not in f.read_text() for f in (child / "journal").glob("*.jsonl"))
    if mode in ("measured-low", "continued"):
        assert [c["model"] for c in server.calls] == ["chat", "chat"]
        assert "long answer" in str(server.calls[-1])
        print(mode, "retained history across restart OK")
        return
    assert [c["model"] for c in server.calls] == (
        ["chat", "chat", "summary", "chat"] if mode == "overflow" else ["chat", "summary", "chat"])
    assert "remembered" in server.calls[-1]["input"][0]["content"]
    assert "long answer" not in str(server.calls[-1])
    ask("-c", "after restart")
    assert "remembered" in server.calls[-1]["input"][0]["content"]
    assert "long answer" not in str(server.calls[-1])
    print(mode, "compaction and restart OK")


if __name__ == "__main__":
    exe = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()
    with HTTPServer(("127.0.0.1", 0), Endpoint) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            for mode in ("automatic", "manual", "fork", "overflow", "measured-high", "measured-low", "continued"):
                with TemporaryDirectory() as home:
                    scenario(exe, server, home, mode)
        finally:
            server.shutdown()
            thread.join()
