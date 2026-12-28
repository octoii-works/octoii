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
import termios
import time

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
        body = json.loads(line)
        if body["method"] == "tools/call" and body["params"]["arguments"].get("id") == 99:
            Path("mcp-running").touch()
            time.sleep(30)
        packet = mcp_reply(body)
        if packet:
            print(json.dumps(packet), flush=True)
    sys.exit(0)


class Paused:
    def __init__(self, answer):
        self.started = threading.Event()
        self.release = threading.Event()
        self.answer = answer
        answers.append(self)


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
        if isinstance(item, Paused):
            item.started.set()
            assert item.release.wait(20)
            item = item.answer
        if item == 429:
            self.send_response(429)
            self.send_header("Retry-After", "10")
            self.end_headers()
            return
        if isinstance(item, str):
            item = {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": item}]}
        data = json.dumps({"status": "completed", "output": [item]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        try:
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            pass  # An interrupted client may have already closed the socket.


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
        assert "ToolSetMismatch" in prompt("/model local/plain")
        assert "Model selected" in prompt("/model local/alternate")
        assert "49152" in prompt("/context")
        assert "Model selected" in prompt("/model default")
        assert "32768" in prompt("/context")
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


def crash_after_ack():
    """Restart from an accepted prompt while its original model request is pending."""
    master, slave = pty.openpty()
    held = Paused(call("write", path="late", content="stale"))
    process = subprocess.Popen([binary, "initial request"], env=env, cwd=workspace,
                               stdin=slave, stdout=slave, stderr=slave)
    try:
        assert held.started.wait(5)
        os.write(master, b"/model local/alternate\nsurvive restart\n")
        output = b""
        while b"Guidance accepted." not in output:
            assert select.select([master], [], [], 5)[0], output
            output += os.read(master, 32768)
        process.kill()
        process.wait()
        held.release.set()
        before = len(requests)
        answers.extend(["first response", "continued"])
        assert run("-p", "-c") == "continued\n"
        assert len(requests) == before + 2
        assert requests[-2]["input"] == requests[-3]["input"]
        assert [req["model"] for req in requests[-3:]] == ["fixture", "fixture", "alternate"]
        answers.extend(["temporary", "preferred"])
        assert run("-p", "-c", "-m", "local/fixture", "override") == "temporary\n"
        assert run("-p", "-c", "check") == "preferred\n"
        assert [req["model"] for req in requests[-2:]] == ["fixture", "alternate"]
        assert str(requests[-1]["input"]).count("survive restart") == 1
        assert not (workspace / "late").exists()
    finally:
        held.release.set()
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(slave)
        os.close(master)


def live_input():
    master, slave = pty.openpty()
    saved = termios.tcgetattr(slave)
    process = subprocess.Popen([binary, "--shell"], env=env, cwd=workspace,
                               stdin=slave, stdout=slave, stderr=slave)
    pending = bytearray()

    def until(marker=b"> ", timeout=8):
        deadline = time.monotonic() + timeout
        while marker not in pending:
            wait = max(0, deadline - time.monotonic())
            assert select.select([master], [], [], wait)[0], (marker, process.poll(), pending)
            pending.extend(os.read(master, 32768))
        end = pending.index(marker) + len(marker)
        result = bytes(pending[:end])
        del pending[:end]
        return result

    def send(data):
        os.write(master, data)

    try:
        assert b"Octoii" in until()
        send(b"/con\t\n")
        thread = re.search(rb"[0-9a-f]{32}", until()).group().decode()
        folder = settings / "threads" / thread
        auth = settings / "auth.json"
        other = {"baseUrl": "https://other.invalid", "apiKey": "untouched"}
        auth.write_text(json.dumps({"other": other}))
        auth.chmod(0o600)
        send(b"/login secure\n")
        assert b"example.invalid" in until(b"hidden: ")
        send(b"never-written\x03")
        assert b"Login cancelled" in until()
        assert json.loads(auth.read_text()) == {"other": other}
        send(b"/login secure\n")
        until(b"hidden: ")
        send(b"\x1b[Dnever-echoed\n")
        invalid = until()
        assert b"InvalidCredentials" in invalid and b"never-echoed" not in invalid
        send(b"/login secure\n")
        until(b"hidden: ")
        send(b"\x1b[200~example-secret\x1b[201~\n")
        confirmation = until()
        assert b"API key saved" in confirmation and b"example-secret" not in confirmation, confirmation
        assert auth.stat().st_mode & 0o777 == 0o600
        assert json.loads(auth.read_text()) == {"other": other, "secure": {
            "apiKey": "example-secret", "baseUrl": "https://example.invalid/v1"}}
        send(b"\x1b[A\x03/logout secure\n")
        reply = until()
        assert b"Local key removed" in reply and b"example-secret" not in reply
        assert json.loads(auth.read_text()) == {"other": other}
        send(b"/model secure/test\n")
        assert b"MissingCredentials" in until()
        send(b"/model local/alternate\n")
        assert b"Model selected" in until()
        assert json.loads((folder / "state.json").read_text())["config"] == {"revision": "1", "model": "local/alternate"}
        assert not (folder / "history" / "000001.jsonl").read_bytes()
        send(b"/reload\n")
        assert b"Thread " in until()
        held = Paused("first draft")
        answers.append("guided answer")
        send(b"start\n")
        assert held.started.wait(5)
        send(b"/new\n")
        until(b"Busy.")
        send(b"extra guidance\n")
        until(b"Guidance accepted.")
        send(b"/model default\n")
        until(b"Model selected")
        state = json.loads((folder / "state.json").read_text())
        assert state["config"] == {"revision": "2"}
        assert state["execution"]["model"] == "local/alternate"
        assert "extra guidance" in str(state)
        assert "extra guidance" not in str(requests[-1]["input"])
        held.release.set()
        assert b"guided answer" in until()
        assert str(requests[-1]["input"]).count("extra guidance") == 1
        assert [req["model"] for req in requests[-2:]] == ["alternate", "fixture"]

        held = Paused("stale summary")
        send(b"/compact\n")
        assert held.started.wait(5)
        send(b"\x1b")
        assert b"Compaction cancelled" in until()
        held.release.set()

        held = Paused("summary")
        answers.append("accepted during compaction")
        send(b"/compact\n")
        assert held.started.wait(5)
        send(b"new task\n")
        until(b"Task accepted.")
        send(b"more detail\n")
        until(b"Guidance accepted.")
        held.release.set()
        assert b"accepted during compaction" in until()
        assert "new task" in str(requests[-1]["input"])
        assert "more detail" in str(requests[-1]["input"])

        held = Paused(call("write", path="late", content="stale"))
        send(b"cancel model\n")
        assert held.started.wait(5)
        send(b"discard me\x03keep this\n")
        until(b"Guidance accepted.")
        assert "discard me" not in (folder / "state.json").read_text()
        send(b"\x03")
        assert b"Turn cancelled" in until()
        held.release.set()
        send(b"/unprocessed\n")
        assert b"Entry " in until()

        answers.append(429)
        send(b"retry\n")
        until(b"Retrying model")
        send(b"\x1b")
        assert b"Turn cancelled" in until()

        answers.append(call("shell", command="touch running; sleep 30; touch late"))
        send(b"run shell\n")
        until(b"Running tool")
        for _ in range(200):
            if (workspace / "running").exists():
                break
            time.sleep(0.01)
        assert (workspace / "running").exists()
        send(b"\x1b")
        assert b"Turn cancelled" in until()
        assert not (workspace / "late").exists()
        answers.append(call("execute", code="await tools.shell({command:'touch nested; sleep 30'});"
                            "await tools.write({path:'late',content:'unexpected'})"))
        send(b"nested shell\n")
        until(b"Running tool")
        for _ in range(200):
            if (workspace / "nested").exists():
                break
            time.sleep(0.01)
        assert (workspace / "nested").exists()
        send(b"\x03")
        assert b"Turn cancelled" in until()
        assert not (workspace / "late").exists()

        held = Paused("draft preserved")
        send(b"partial paste\n")
        assert held.started.wait(5)
        send(b"\x1b[200~/exit\nline")
        held.release.set()
        assert b"draft preserved" in until()
        answers.append("literal")
        send(b"\x1b[201~\x1b[13;2uend\n")
        assert b"literal" in until()
        assert "/exit\nline\nend" == requests[-1]["input"][-1]["content"]
        assert "keep this" not in str(requests[-1]["input"])
        answers.append("history")
        send(b"\x1b[A\n")
        assert b"history" in until()
        answers.append(call("execute", code="return await tools.stdio['issue.get']({id:99})"))
        send(b"cancel MCP\n")
        until(b"Running tool")
        for _ in range(200):
            if (workspace / "mcp-running").exists():
                break
            time.sleep(0.01)
        assert (workspace / "mcp-running").exists()
        send(b"\x1b")
        assert b"Turn cancelled" in until()
        send(b"/mcp\n")
        assert b"stdio  disconnected" in until()
        answers.extend([call("execute", code="return await tools.stdio['issue.get']({id:17})"), "reconnected"])
        send(b"resume tools\n")
        assert b"reconnected" in until()
        assert json.loads(requests[-1]["input"][-1]["output"]) == {"id": 17}
        send(b"/mcp reconnect\n")
        assert b"stdio  connected" in until()
        send(b"\x04")
        assert process.wait(timeout=5) == 0
        restored = termios.tcgetattr(slave)
        # Darwin sets PENDIN itself when switching back to canonical input.
        if sys.platform == "darwin":
            for attrs in (saved, restored):
                attrs[3] &= ~termios.PENDIN
        assert restored == saved, (saved, restored)
        for path in folder.rglob("*"):
            if path.is_file():
                assert b"example-secret" not in path.read_bytes()
        before = len(requests)
        answers.append("resumed")
        assert run("--shell", "-p", "-r", thread, "resume after cancel") == "resumed\n"
        assert len(requests) == before + 1
        assert not (workspace / "late").exists()
    finally:
        if "held" in locals():
            held.release.set()
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(slave)
        os.close(master)


with tempfile.TemporaryDirectory() as root, http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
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
                                "models": {"fixture": {"contextWindow": 32768},
                                           "alternate": {"contextWindow": 49152},
                                           "plain": {"contextWindow": 32768, "tools": False}}},
                      "secure": {"baseUrl": "https://example.invalid/v1", "protocol": "responses",
                                 "models": {"test": {"contextWindow": 32768}}}}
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
    crash_after_ack()
    (settings / "mcp.json").write_text(json.dumps({"mcpServers": {
        "stdio": {"command": sys.executable, "args": [str(Path(__file__).resolve()), "--mcp"]},
        "remote": {"url": f"http://127.0.0.1:{server.server_port}/mcp"},
    }}))
    live_input()
    for name in ["stdio", "remote"]:
        answers.extend([call("execute", code=f"return await tools.{name}['issue.get']({{id:17}})"), "received"])
        assert run("-p", "get issue") == "received\n"
        assert name in requests[-1]["instructions"]
        assert "issue.get" not in {t["name"] for t in requests[-1]["tools"]}
        assert json.loads(requests[-1]["input"][-1]["output"]) == {"id": 17}, requests[-1]["input"][-1]
    assert not answers
    server.shutdown()
    print("CLI PASS: interactive PTY, steering, cancellation, input boundaries, edit, JSONL, resume, Code Mode, opt-in shell, stdio and HTTP MCP")
