"""Offline CLI smoke test using a synthetic workspace and Responses server."""
import http.server
import json
import os
import pty
import re
import select
from pathlib import Path
import subprocess
import sys
import tempfile
import threading

binary = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()
requests = []
answers = []


def mcp_reply(request):
    method = request["method"]
    if method == "notifications/initialized":
        return None
    if method == "initialize":
        assert request["params"]["capabilities"] == {}
        value = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
                 "serverInfo": {"name": "fixture", "version": "1"}}
    elif method == "tools/list":
        if not request["params"].get("cursor"):
            value = {"tools": [], "nextCursor": "next"}
        else:
            value = {"tools": [{"name": "issue.get", "description": "Get fixture issue",
                                "inputSchema": {"type": "object"}, "outputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        assert request["params"] == {"name": "issue.get", "arguments": {"id": 17}}
        value = {"content": [{"type": "text", "text": "ok"}], "structuredContent": {"id": 17}}
    else:
        raise AssertionError(method)
    return {"jsonrpc": "2.0", "id": request["id"], "result": value}


if len(sys.argv) > 1 and sys.argv[1] == "--mcp":
    for line in sys.stdin:
        packet = mcp_reply(json.loads(line))
        if packet:
            print(json.dumps(packet), flush=True)
    sys.exit(0)


class Provider(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        if self.path == "/mcp":
            payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if payload["method"] != "initialize":
                assert self.headers["Mcp-Session-Id"] == "fixture-session"
                assert self.headers["MCP-Protocol-Version"] == "2025-11-25"
            packet = mcp_reply(payload)
            self.send_response(200 if packet else 202)
            if payload["method"] == "initialize":
                self.send_header("Mcp-Session-Id", "fixture-session")
            streaming = payload["method"] == "tools/call"
            self.send_header("Content-Type", "text/event-stream" if streaming else "application/json")
            self.end_headers()
            if packet:
                data = json.dumps(packet)
                self.wfile.write((f"data: {data}\n\n" if streaming else data).encode())
            return
        assert self.path == "/v1/responses"
        assert self.headers.get("Authorization") is None
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert request["store"] is False
        requests.append(request)
        item = answers.pop(0)
        if isinstance(item, str):
            item = {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": item}]}
        data = json.dumps({"status": "completed", "output": [item]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def call(name, **args):
    return {"type": "function_call", "name": name, "arguments": json.dumps(args)}


def run(*args, stdin="", status=0):
    p = subprocess.run([binary, *args], env=env, cwd=workspace, input=stdin, text=True,
                       capture_output=True, timeout=20)
    assert p.returncode == status, (p.returncode, p.stdout, p.stderr)
    assert "leaked" not in p.stderr
    if "--json" not in args:
        return p.stdout
    events = [json.loads(line) for line in p.stdout.splitlines()]
    assert [e["seq"] for e in events] == [str(i + 1) for i in range(len(events))]
    assert sum(e["type"] == "result" for e in events) == 1
    assert events[-1]["type"] == "result"
    assert events[-1]["status"] == ("completed" if status == 0 else "failed")
    if not status:
        assert events[0]["type"] == "started"
        assert events[0]["turnId"] == events[-1]["turnId"]
    return events[-1]


def interactive():
    master, slave = pty.openpty()
    process = subprocess.Popen([binary], env=env, cwd=workspace, stdin=slave, stdout=slave, stderr=slave)
    os.close(slave)

    def prompt(command=None):
        if command:
            os.write(master, (command + "\n").encode())
        response = b""
        while not response.endswith(b"> "):
            assert select.select([master], [], [], 15)[0], response
            response += os.read(master, 32768)
        return response.decode()

    try:
        assert "Octoii" in prompt()
        assert "32768" in prompt("/model")
        answers.append("terminal reply")
        assert "terminal reply" in prompt("hello")
        original = re.search(r"[0-9a-f]{32}", prompt("/context")).group()
        assert "UnknownModel" in prompt("/model local/no-such-model")
        assert original in prompt("/reload")
        fork = re.search(r"[0-9a-f]{32}", prompt("/fork")).group()
        assert fork != original
        answers.append("handoff")
        assert "History summarized" in prompt("/compact")
        assert original in prompt("/resume " + original)
        assert "Thread " in prompt("/new")
        assert "No completed" in prompt("/compact")
        assert "Thread " in prompt("/resume " + fork)
        os.write(master, b"/exit\n")
        assert process.wait(timeout=5) == 0
    finally:
        os.close(master)
        if process.poll() is None:
            process.kill()
            process.wait()


with tempfile.TemporaryDirectory() as root, http.server.HTTPServer(("127.0.0.1", 0), Provider) as server:
    threading.Thread(target=server.serve_forever, daemon=True).start()
    home = Path(root) / "home"
    workspace = Path(root) / "project"
    workspace.mkdir()
    env = {**os.environ, "HOME": str(home)}
    settings = home / ".octoii"
    settings.mkdir(mode=0o700, parents=True)
    (settings / "config.json").write_text(json.dumps({
        "model": "local/fixture",
        "providers": {"local": {"baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
                                "protocol": "responses", "auth": "none", "stream": False,
                                "models": {"fixture": {"contextWindow": 32768}}}}
    }))
    assert run("-p", "--json", "-r", "-c", status=2)["code"] == "ConflictingResume"
    assert run("-p", "--json", status=2)["code"] == "MissingTask"
    assert not (settings / "threads").exists()
    (workspace / "AGENTS.md").write_text("Use precise spelling.")
    (workspace / "note").write_text("teh")
    answers.extend([call("read", path="note"),
                    call("edit", path="note", edits=[{"old": "teh", "new": "the"}]),
                    call("read", path="note"), "verified"])
    result = run("-p", "--json", "Fix it", stdin="second block")
    assert result["text"] == "verified"
    assert (workspace / "note").read_text() == "the"
    assert "Use precise spelling" in requests[0]["instructions"]
    assert "shell" not in {t["name"] for t in requests[0]["tools"]}
    assert "the" in str(requests[-1]["input"][-1])
    history = settings / "threads" / result["threadId"] / "history" / "000001.jsonl"
    user = json.loads(history.read_text().splitlines()[0])["message"]
    assert [b["text"] for b in user["content"]] == ["Fix it", "second block"]
    answers.append("from history")
    assert run("-p", "-c", "recall") == "from history\n"
    assert "verified" in str(requests[-1]["input"])
    answers.extend([call("execute", code="const x=await tools.read({path:'note'});store('value',x.text);return x.text"), "stored"])
    assert run("-p", "--json", "-r", result["threadId"], "remember")["text"] == "stored"
    assert "the" in str(requests[-1]["input"][-1])
    answers.extend([call("shell", command="printf fixture"), "shell verified"])
    assert run("-p", "--shell", "test shell") == "shell verified\n"
    assert "fixture" in str(requests[-1]["input"][-1])
    assert "shell" in {t["name"] for t in requests[-1]["tools"]}
    interactive()
    (settings / "mcp.json").write_text(json.dumps({"mcpServers": {
        "stdio": {"command": sys.executable, "args": [str(Path(__file__).resolve()), "--mcp"]},
        "remote": {"url": f"http://127.0.0.1:{server.server_port}/mcp"},
    }}))
    for name in ["stdio", "remote"]:
        answers.extend([call("execute", code=f"return await tools.{name}['issue.get']({{id:17}})"), "received"])
        assert run("-p", "get issue") == "received\n"
        assert name in requests[-1]["instructions"]
        assert "issue.get" not in {t["name"] for t in requests[-1]["tools"]}
        assert json.loads(requests[-1]["input"][-1]["output"]) == {"id": 17}, requests[-1]["input"][-1]
    assert not answers
    server.shutdown()
    print("CLI PASS: interactive PTY, input boundaries, edit, JSONL, resume, Code Mode, opt-in shell, stdio and HTTP MCP")
