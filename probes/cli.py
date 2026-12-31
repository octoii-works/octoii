"""Offline CLI smoke test using a synthetic workspace and Responses server."""
from contextlib import contextmanager
import fcntl
import http.server
import json
import os
import pty
import re
import select
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import threading
import termios
import time

import stateless_mcp

binary = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()
requests = []
answers = []
http_reply = threading.Event()
cancelled = threading.Event()
waiting = []
capabilities = []
changed = False
png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="


def question(mode):
    params = {"message": "Choose a label", "mode": mode}
    if mode == "form":
        params["requestedSchema"] = {"type": "object", "properties": {
            "label": {"type": "string", "minLength": 3}}, "required": ["label"]}
    else:
        params.update(url="https://service.invalid/start?token=opaque-value", elicitationId="opaque-id")
    return {"id": "input", "jsonrpc": "2.0", "method": "elicitation/create", "params": params}



def mcp_reply(request, transport="stdio"):
    method = request["method"]
    if method == "server/discover":
        assert request["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] == "2026-07-28"
        return {"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32601, "message": "unknown method"}}
    expanded = server.notify.is_set() if transport == "events" else changed
    if request.get("params", {}).get("_meta"):
        assert request["params"].pop("_meta")["progressToken"] == request["id"]
    if method == "notifications/initialized":
        return None
    if method == "initialize":
        caps = request["params"]["capabilities"]
        if "elicitation" in caps:
            assert caps["elicitation"]["form"] == {}
        if "roots" in caps:
            assert caps["roots"] == {}
        capabilities.append(caps)
        value = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}, "resources": {}},
                 "serverInfo": {"name": "fixture", "version": "1"}}
        if "roots" in caps:
            value["capabilities"]["logging"] = {}
        if transport in ("events", "post-only") or "--notify" in sys.argv or "--fail-refresh" in sys.argv or "--rotate" in sys.argv:
            value["capabilities"]["tools"]["listChanged"] = True
    elif method == "logging/setLevel":
        assert request["params"] == {"level": "warning"}
        value = {}
    elif method in ("resources/list", "resources/templates/list"):
        templates = method == "resources/templates/list"
        field = "resourceTemplates" if templates else "resources"
        key = "uriTemplate" if templates else "uri"
        cursor = transport + " " + field + "/?opaque="
        if request["params"] == {}:
            value = {field: [], "nextCursor": cursor}
        else:
            assert request["params"] == {"cursor": cursor}
            value = {field: [{"name": "fixture", key: "fixture://{name}" if templates else "fixture://item"}]}
    elif method == "resources/read":
        if request["params"] == {"uri": "fixture://image"}:
            value = {"contents": [{"uri": "fixture://image", "mimeType": "image/png", "blob": png}]}
        else:
            assert request["params"] == {"uri": "fixture://item"}
            value = {"contents": [{"uri": "fixture://item", "text": transport},
                                  {"uri": "fixture://binary", "mimeType": "application/octet-stream", "blob": "YQ=="}]}
    elif method == "tools/list":
        if not request["params"].get("cursor"):
            value = {"tools": [], "nextCursor": "next"}
            if expanded and "--rotate" in sys.argv:
                value["tools"].append({"name": "issue.first", "inputSchema": {"type": "object"}})
        else:
            value = {"tools": [{"name": "issue.get", "description": "Get fixture issue",
                                "inputSchema": {"type": "object"}, "outputSchema": {"type": "object"}}]}
            if ((transport == "stdio" and "--resource-tool" in sys.argv) or
                    (transport == "remote" and getattr(server, "resource_tool", False))):
                value["tools"].append({"name": "read_resource", "description": "Server-defined tool",
                                       "inputSchema": {"type": "object", "properties": {"uri": {"type": "string"}}}})
            if expanded:
                if transport == "events":
                    server.listed.set()
                    assert server.release.wait(10)
                elif "--notify" in sys.argv:
                    Path("stdio-listed").touch()
                    while not Path("stdio-release").exists():
                        time.sleep(0.01)
                if "--fail-refresh" in sys.argv:
                    Path("failed-page").touch()
                    return {"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32603, "message": "failed"}}
                if "--rotate" in sys.argv:
                    value["tools"].clear()
                value["tools"].append({"name": "issue.new", "inputSchema": {"type": "object"}})
    elif method == "tools/call":
        if request["params"] == {"name": "read_resource", "arguments": {"uri": "fixture://item"}}:
            value = {"content": [{"type": "text", "text": "tool-" + transport}]}
        elif request["params"] == {"name": "issue.get", "arguments": {"id": 25}}:
            value = {"content": [{"type": "image", "mimeType": "image/png", "data": png}]}
        elif expanded and request["params"] == {"name": "issue.new", "arguments": {}}:
            value = {"content": [{"type": "text", "text": "new tool"}]}
        else:
            assert request["params"] == {"name": "issue.get", "arguments": {"id": 17}}
            value = {"content": [{"type": "text", "text": "ok"}], "structuredContent": {"id": 17}}
    else:
        raise AssertionError(method)
    return {"jsonrpc": "2.0", "id": request["id"], "result": value}


if len(sys.argv) > 1 and sys.argv[1] == "--mcp":
    if "--disconnect" in sys.argv and Path("offline").exists():
        sys.exit(0)
    if "--project-test" in sys.argv:
        assert os.environ.get("OCTOII_SOURCE") == "project"
        assert "OCTOII_USER_ONLY" not in os.environ
        with Path("project-launches").open("a") as log:
            print(os.getpid(), file=log)
    if "--track" in sys.argv:
        with Path("launches").open("a") as log:
            print(os.getpid(), file=log)
    if "--fail-refresh" in sys.argv:
        def notify_peer():
            global changed
            while not Path("refresh-both").exists():
                time.sleep(0.01)
            changed = True
            print(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}), flush=True)
            Path("refresh-sent").touch()

        threading.Thread(target=notify_peer, daemon=True).start()
    if "--notify" in sys.argv:
        def notify():
            global changed
            while not Path("stdio-notify").exists():
                time.sleep(0.01)
            print(json.dumps({"jsonrpc": "2.0", "method": "ping", "id": "idle-ping"}), flush=True)
            changed = True
            # Fragment a frame while the terminal is otherwise idle.
            sys.stdout.write('{"jsonrpc":"2.0",')
            sys.stdout.flush()
            time.sleep(0.05)
            print('"method":"notifications/tools/list_changed"}', flush=True)

        threading.Thread(target=notify, daemon=True).start()
    for line in sys.stdin:
        body = json.loads(line)
        if "--project-test" in sys.argv:
            if body.get("method") == "initialize":
                assert body["params"]["capabilities"]["roots"] == {}
            if body.get("method") == "logging/setLevel":
                print(json.dumps(stateless_mcp.log("debug")), flush=True)
                print(json.dumps(stateless_mcp.log("error")), flush=True)
            if body.get("method") == "tools/list" and not body["params"].get("cursor"):
                print(json.dumps({"jsonrpc": "2.0", "id": "root", "method": "roots/list"}), flush=True)
                response = json.loads(sys.stdin.readline())
                assert response == {"jsonrpc": "2.0", "id": "root",
                                    "result": {"roots": [{"uri": Path.cwd().as_uri()}]}}
        if "--hold-result" in sys.argv and body.get("method") == "tools/call":
            with Path("effect-count").open("a") as log:
                print("mcp", file=log)
            deadline = time.monotonic() + 20
            while not Path("effect-release").exists():
                assert time.monotonic() < deadline
                time.sleep(0.02)
        if "--disconnect" in sys.argv and body.get("method") == "tools/call":
            number = body["params"]["arguments"]["id"]
            with Path("sent").open("a") as log:
                print(number, file=log)
            if number == 16:
                Path("offline").touch()
                sys.exit(0)
        if body.get("id") == "idle-ping":
            assert body == {"jsonrpc": "2.0", "id": "idle-ping", "result": {}}
            Path("stdio-pong").touch()
            continue
        if body["method"] == "server/discover" and Path("hold-reconnect").exists():
            Path("retry-started").touch()
            while Path("hold-reconnect").exists():
                time.sleep(0.01)
        if "--slow" in sys.argv and body["method"] == "server/discover":
            # Send the probe response only after initialize has been dispatched.
            delayed = mcp_reply(body)
            continue
        if "--slow" in sys.argv and body["method"] == "initialize":
            print(json.dumps(delayed), flush=True)
            while not Path("ready").exists():
                time.sleep(0.02)
        if body["method"] == "tools/call" and body["params"]["arguments"].get("id") == 24:
            changed = True
            print(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}), flush=True)
            if "--rotate" in sys.argv:
                Path("refresh-both").touch()
                while not Path("refresh-sent").exists():
                    time.sleep(0.01)
            body["params"]["arguments"]["id"] = 17
        if body["method"] == "tools/call" and body["params"]["arguments"].get("id") == 99:
            Path("mcp-running").touch()
            time.sleep(30)
        if body["method"] == "tools/call" and body["params"]["arguments"].get("id") in (20, 21, 22, 23):
            kind = body["params"]["arguments"]["id"]
            print(json.dumps(question("url" if kind == 21 else "form")), flush=True)
            line = sys.stdin.readline()
            if not line:
                break
            reply = json.loads(line)
            expected = {20: {"action": "accept", "content": {"label": "private-choice"}},
                        21: {"action": "decline"}, 22: {"action": "cancel"}, 23: {"action": "decline"}}
            assert reply == {"jsonrpc": "2.0", "id": "input", "result": expected[kind]}
            body["params"]["arguments"]["id"] = 17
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

    def do_GET(self):
        assert self.path in ("/events", "/post-only", "/project-mcp")
        assert self.headers["Accept"] == "text/event-stream"
        assert self.headers["MCP-Protocol-Version"] == "2025-11-25"
        assert self.headers["Mcp-Session-Id"] == "fixture-session"
        if self.path == "/post-only":
            self.send_response(405)
            self.end_headers()
            self.server.refused.set()
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if self.path == "/project-mcp":
            if not self.server.test_idle_logs.is_set():
                return
            for packet in [stateless_mcp.log("alert"), {"jsonrpc": "2.0", "method": "roots/list", "id": "unrelated"}]:
                self.wfile.write(b"data: " + json.dumps(packet).encode() + b"\n\n")
            self.server.close_idle.wait(10)
            return
        if "Last-Event-ID" not in self.headers:
            self.wfile.write(b"id: before-change\nretry: 250\ndata:\n\n")
            return
        assert self.headers["Last-Event-ID"] == "before-change"
        self.server.watching.set()
        assert self.server.notify.wait(10)
        self.wfile.write(b'data: {"jsonrpc":"2.0","method":"ping","id":77}\n\n')
        assert self.server.pong.wait(5)
        self.wfile.write(b": heartbeat\n\nid: after-change\r\ndata: {\"jsonrpc\":\"2.0\",\r\n"
                         b"data: \"method\":\"notifications/tools/list_changed\"}\r\n\r\n")
        self.server.finish.wait(15)

    def do_POST(self):
        if self.path == "/modern":
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            reply = self.server.modern.reply(request, self.headers)
            if reply is None:
                self.close_connection = True
                return
            self.send_response(400 if self.server.modern.scenario == "unsupported" else 200)
            stream = request["method"] in ("tools/call", "subscriptions/listen")
            self.send_header("Content-Type", "text/event-stream" if stream else "application/json")
            self.end_headers()
            for packet in reply if isinstance(reply, list) else [reply]:
                data = json.dumps(packet).encode()
                self.wfile.write(b"data: " + data + b"\n\n" if stream else data)
            return
        if self.path in ("/mcp", "/events", "/post-only", "/project-mcp"):
            payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if payload.get("method") == "server/discover":
                assert self.headers["Mcp-Method"] == "server/discover"
                assert self.headers["MCP-Protocol-Version"] == "2026-07-28"
                self.send_response(400)
                self.end_headers()
                return
            if payload.get("method") != "initialize":
                assert self.headers["Mcp-Session-Id"] == "fixture-session"
                assert self.headers["MCP-Protocol-Version"] == "2025-11-25"
            if self.path == "/project-mcp":
                if payload.get("method") == "initialize":
                    assert payload["params"]["capabilities"]["roots"] == {}
                if payload.get("id") == "unrelated":
                    assert "result" not in payload and payload["error"]["code"] == -32602
                    self.send_response(202)
                    self.end_headers()
                    self.server.root_refused.set()
                    return
                if payload.get("id") == "project-root":
                    assert payload == {"jsonrpc": "2.0", "id": "project-root",
                                       "result": {"roots": [{"uri": workspace.resolve().as_uri()}]}}
                    self.send_response(202)
                    self.end_headers()
                    self.server.got_root.set()
                    return
                if payload.get("method") == "logging/setLevel":
                    assert payload["params"] == {"level": "warning"}
                    self.server.got_root.clear()
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.end_headers()
                    for packet in [stateless_mcp.log("notice"), stateless_mcp.log("critical"),
                                   {"jsonrpc": "2.0", "id": "project-root", "method": "roots/list", "params": {}}]:
                        self.wfile.write(b"data: " + json.dumps(packet).encode() + b"\n\n")
                    assert self.server.got_root.wait(4)
                    packet = {"jsonrpc": "2.0", "id": payload["id"], "result": {}}
                    self.wfile.write(b"data: " + json.dumps(packet).encode() + b"\n\n")
                    return
            if payload.get("id") == 77 and "result" in payload:
                assert payload == {"jsonrpc": "2.0", "id": 77, "result": {}}
                self.send_response(202)
                self.end_headers()
                self.server.pong.set()
                return
            if payload.get("method") == "notifications/cancelled":
                assert waiting == [payload["params"]["requestId"]]
                self.send_response(202)
                self.end_headers()
                cancelled.set()
                return
            if payload.get("params", {}).get("arguments", {}).get("id") == 30:
                token = payload["params"]["_meta"]["progressToken"]
                waiting.append(payload["id"])
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                for ref, n in ((token + 1, 100), (token, 42), (token, 2)):
                    progress = {"jsonrpc":"2.0", "method":"notifications/progress",
                                "params":{"progressToken":ref, "progress":n, "total":100,
                                          "message":"do-not-display"}}
                    self.wfile.write(b"data: " + json.dumps(progress).encode() + b"\n\n")
                assert cancelled.wait(10)
                return
            if payload.get("id") == "input":
                assert payload["result"] == {"action": "accept", "content": {"label": "private-choice"}}
                self.send_response(202)
                self.end_headers()
                http_reply.set()
                return
            if payload["method"] == "resources/read" and payload["params"]["uri"] == "fixture://ask":
                http_reply.clear()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(b": comment\r\n\r\n")
                self.wfile.write(b"data: " + json.dumps(question("form")).encode() + b"\r\n\r\n")
                assert http_reply.wait(10)
                result = {"contents": [{"uri": "fixture://ask", "text": "answered" + "x" * 10000}]}
                final = {"jsonrpc": "2.0", "id": payload["id"], "result": result}
                self.wfile.write(b"data: " + json.dumps(final).encode() + b"\n\n")
                return
            transport = {"/project-mcp": "remote", "/events": "events", "/post-only": "post-only", "/mcp": "remote"}[self.path]
            if transport == "post-only" and payload.get("method") == "tools/call":
                assert self.server.refused.wait(3)
            packet = mcp_reply(payload, transport)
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
        if isinstance(item, tuple):
            body = b"".join(b"data: " + json.dumps(event).encode() + b"\n\n" for event in item)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if item == 429:
            self.send_response(429)
            self.send_header("Retry-After", "10")
            self.end_headers()
            return
        if isinstance(item, str):
            item = {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": item}]}
        if not isinstance(item, dict) or "output" not in item:
            item = {"status": "completed", "output": item if isinstance(item, list) else [item]}
        data = json.dumps(item).encode()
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
    assert events[-1]["status"] == ({0: "completed", 3: "waiting"}.get(status, "failed"))
    if not status:
        assert events[0]["type"] == "started"
        assert events[0]["turnId"] == events[-1]["turnId"]
    return events[-1]


def waiting_binding():
    (settings / "mcp.json").write_text(json.dumps({"mcpServers": {
        "demo": {"command": sys.executable,
                 "args": [str(Path(__file__).resolve()), "--mcp", "--disconnect"]},
    }}))
    script = call("execute", code="try {await tools.demo['issue.get']({id:16})} catch(e) {} "
                  "try {return await tools.demo['issue.get']({id:17})} catch(e) {return e.code}")
    answers.append(script)
    result = run("-p", "--json", "disconnect", status=3)
    assert result["code"] == "ToolBindingUnavailable" and "demo.issue.get" in result["text"]
    thread, turn = result["threadId"], result["turnId"]
    count = len(requests)
    again = run("-p", "--json", "-r", thread, status=3)
    assert again["threadId"] == thread and again["turnId"] == turn
    assert len(requests) == count and (workspace / "sent").read_text().splitlines() == ["16"]
    (workspace / "offline").unlink()
    answers.append("resumed")
    done = run("-p", "--json", "-r", thread)
    assert done["turnId"] == turn and len(requests) == count + 1
    assert (workspace / "sent").read_text().splitlines() == ["16", "17"]
    assert json.loads(requests[-1]["input"][-1]["output"]) == {"id": 17}

    for command in ("cancel", "disable", "reconnect"):
        (workspace / "sent").unlink()
        answers.append(script)
        master, slave = pty.openpty()
        process = subprocess.Popen([binary], env=env, cwd=workspace, stdin=slave, stdout=slave, stderr=slave)
        os.close(slave)

        def prompt(line=None):
            if line:
                os.write(master, (line + "\n").encode())
            output = b""
            while not output.endswith(b"> "):
                assert select.select([master], [], [], 15)[0], output
                output += os.read(master, 32768)
            return output

        try:
            prompt()
            assert b"Waiting for demo.issue.get" in prompt("disconnect")
            marker = workspace / "offline"
            if command == "cancel":
                assert b"Turn cancelled" in prompt("/cancel")
                marker.unlink()
            elif command == "disable":
                answers.append("withdrawn")
                assert b"withdrawn" in prompt("/mcp disable demo")
                assert "unavailable" in requests[-1]["input"][-1]["output"]
                marker.unlink()
            else:
                marker.unlink()
                answers.append("reconnected")
                assert b"reconnected" in prompt("/mcp reconnect")
            assert (workspace / "sent").read_text().splitlines() == (["16", "17"] if command == "reconnect" else ["16"])
            os.write(master, b"/exit\n")
            assert process.wait(timeout=5) == 0
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            os.close(master)


def streamed_output():
    private = dict(type="reasoning", encrypted_content="private-marker", summary=[])
    part = dict(type="output_text", text="hello!")
    message = dict(type="message", role="assistant", content=[part])
    frames = (
        dict(type="response.output_item.added", output_index=0, item=private),
        dict(type="response.output_item.done", output_index=0, item=private),
        dict(type="response.output_item.added", output_index=1, item={**message, "content": []}),
        dict(type="response.content_part.added", output_index=1, content_index=0, part={**part, "text": ""}),
        dict(type="response.output_text.delta", output_index=1, content_index=0, delta="hello"),
        dict(type="response.output_item.done", output_index=1, item=message),
        dict(type="response.completed", response=dict(status="completed", output=[private, message])),
    )
    answers.append(frames)
    proc = subprocess.run([binary, "-p", "--json", "stream a response"], cwd=workspace, env=env,
                          stdin=subprocess.DEVNULL, text=True, capture_output=True, timeout=20)
    assert proc.returncode == 0, (proc.stdout, proc.stderr)
    events = [json.loads(line) for line in proc.stdout.splitlines()]
    assert [e["type"] for e in events] == ["started", "progress", "progress", "result"], events
    assert [e["text"] for e in events[1:]] == ["hello", "!", "hello!"]
    assert "private-marker" not in proc.stdout + proc.stderr
    history = settings / "threads" / events[-1]["threadId"] / "history" / "000001.jsonl"
    assert "private-marker" not in history.read_text()
    answers.append(frames[:-1] + (dict(type="response.incomplete"),))
    assert run("-p", "--json", "no terminal success", status=2)["status"] == "failed"


def low_returns():
    """Simulate four high-usage tool steps with little reduction in estimated size."""
    path = settings / "config.json"
    original = path.read_bytes()
    try:
        config = json.loads(original)
        config["compaction"] = {"keepRecentTokens": 0}
        path.write_text(json.dumps(config))
        for flags in ([], ["--json"]):
            for i in range(4):
                response = dict(status="completed", output=[call("read", path="note")],
                                usage=dict(input_tokens=26000, output_tokens=20, total_tokens=26020))
                answers.append(response)
                if i < 3:
                    answers.append("s" * (1400 * (i + 1)))
            answers.append("finished")
            count = len(requests)
            proc = subprocess.run([binary, "-p", *flags, "inspect"], cwd=workspace, env=env,
                                  stdin=subprocess.DEVNULL, text=True, capture_output=True, timeout=20)
            assert proc.returncode == 0, (proc.stdout[-500:], proc.stderr)
            assert len(requests) == count + 8 and not answers
            if not flags:
                assert proc.stdout == "finished\n"
                assert proc.stderr.count("Automatic compaction paused") == 1
                continue
            events = [json.loads(line) for line in proc.stdout.splitlines()]
            progress = [e["text"] for e in events if e["type"] == "progress"]
            assert progress.count("Summarizing history") == 3, progress
            assert sum(x.startswith("Automatic compaction paused") for x in progress) == 1, progress
            assert events[-1]["text"] == "finished"
    finally:
        path.write_bytes(original)


def skill_reload(prompt, thread):
    """A failed reload must leave the last selected skill and provider intact."""
    path = settings / "config.json"
    original = path.read_bytes()
    marker = workspace / "ran-skill"
    files = []
    try:
        for base, kind in [(workspace, "project"), (home, "user")]:
            for name in ("octoii", "agents"):
                folder = base / ("." + name) / "skills" / "duplicate"
                folder.mkdir(parents=True)
                skill = folder / "SKILL.md"
                skill.write_text(f"---\nname: duplicate\ndescription: {kind}-{name}-skill\n---\nBODY_ONLY")
                script = folder / "run.sh"
                script.write_text(f"#!/bin/sh\ntouch '{marker}'\n")
                script.chmod(0o755)
                files.extend([skill, script])
        # Skills are an optional extension and remain off by default.
        assert thread in prompt("/reload")
        answers.append("off")
        assert "off" in prompt("inspect default")
        default_req = requests[-1]
        default_data = default_req["instructions"] + str(default_req["input"])
        assert not any(x in default_data for x in ("project-octoii-skill", "project-agents-skill",
                                                   "user-octoii-skill", "user-agents-skill", "BODY_ONLY"))
        # Enabling via CLI --skills discovers skills for that invocation without user config.
        answers.append("flag-ok")
        flag_run = run("-p", "--skills", "check flag skill")
        assert "flag-ok" in flag_run
        flag_req = requests[-1]
        flag_data = flag_req["instructions"] + str(flag_req["input"])
        assert "project-octoii-skill" in flag_data and str(files[0].resolve()) in flag_data
        assert "BODY_ONLY" not in flag_data
        # Enabling via user config activates skills across reloads; failed reloads keep the last index.
        enabled = json.loads(original)
        enabled["skills"] = True
        path.write_text(json.dumps(enabled))
        for fail in (False, False, True):
            if fail:
                files[0].write_text("---\nname: duplicate\ndescription: unpublished-skill\n---")
                config = json.loads(original)
                config["skills"] = True
                config["model"] = "local/alternate"
                config["compaction"] = {"model": "notes/missing"}
                path.write_text(json.dumps(config))
                assert "UnknownCompactionModel" in prompt("/reload")
            else:
                assert thread in prompt("/reload")
            answers.append("checked")
            assert "checked" in prompt("inspect skill")
            request = requests[-1]
            assert request["model"] == "fixture"
            data = request["instructions"] + str(request["input"])
            assert "project-octoii-skill" in data and str(files[0].resolve()) in data
            assert not any(x in data for x in ("project-agents-skill", "user-octoii-skill",
                                               "user-agents-skill", "unpublished-skill", "BODY_ONLY"))
            assert not marker.exists()
    finally:
        path.write_bytes(original)
        for file in files:
            file.unlink()
    assert thread in prompt("/reload")


def assert_terminal_restored(slave, saved):
    restored = termios.tcgetattr(slave)
    # Darwin sets PENDIN itself when switching back to canonical input.
    if sys.platform == "darwin":
        for attrs in (saved, restored):
            attrs[3] &= ~termios.PENDIN
    assert restored == saved, (saved, restored)


@contextmanager
def terminal(*args, columns=80):
    master, slave = pty.openpty()
    saved = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, columns, 0, 0))
    process = subprocess.Popen([binary, *args], env=env, cwd=workspace, stdin=slave, stdout=slave, stderr=slave)

    def prompt(command=None, *, wait_for=b""):
        if isinstance(command, bytes):
            os.write(master, command)
        elif command:
            os.write(master, (command + "\n").encode())
        response = b""
        while wait_for not in response or not response.endswith(b"> "):
            assert select.select([master], [], [], 15)[0], response
            chunk = os.read(master, 32768)
            assert chunk, response
            response += chunk
        return response.decode()

    try:
        assert "Octoii" in prompt()
        yield prompt
        os.write(master, b"/exit\n")
        assert process.wait(timeout=5) == 0
        assert_terminal_restored(slave, saved)
    finally:
        os.close(slave)
        os.close(master)
        if process.poll() is None:
            process.kill()
            process.wait()


def narrow_terminal():
    (workspace / "wide").write_text("detail-marker\x1b[2J" + "界" * 500)
    task = "前缀一二三四"
    answers.extend([call("read", path="wide"), "scroll-start\n" + "长行\n" * 100 + "\x1b[2Jscroll-end"])
    with terminal(columns=11) as prompt:
        response = prompt(task, wait_for=b"scroll-end")
        # Two prompt cells and the spare last cell leave eight display cells.
        assert "\r\x1b[2C\x1b[K一二三四\r\n" in response, repr(response[:160])
        assert requests[-1]["input"][0]["content"] == task
        assert response.count("长行") == 100 and "scroll-end" in response
        assert "detail-marker" not in response
        more = prompt(b"\x0f")
        assert "Tool details on" in more and "detail-marker" in more
        assert "scroll-start" not in more and "scroll-end" not in more
        for escape in ("\x1b[2J", "\x1b[3J", "\x1b[?1049h"):
            assert escape not in response + more


def model_preferences():
    config = settings / "config.json"
    previous = config.read_bytes()
    answers.append("started")
    thread = run("-p", "--json", "start")["threadId"]
    directory = settings / "threads" / thread
    history = directory / "history" / "000001.jsonl"

    def preference():
        return json.loads((directory / "state.json").read_bytes())["config"].get("model")

    try:
        before = history.read_bytes()
        with terminal("-r", thread) as prompt:
            assert "Model selected" in prompt("/model local/alternate")
        assert preference() == "local/alternate" and history.read_bytes() == before
        current = json.loads(previous)
        current["providers"]["local"]["models"]["current"] = {"contextWindow": 40960}
        current["model"] = "local/current"
        config.write_text(json.dumps(current))
        with terminal("-r", thread, "-m", "local/fixture") as prompt:
            assert "32768" in prompt("/context")
            config.write_text(json.dumps({**current, "unknownKey": True}))
            response = prompt("/reload")
            assert "UnknownField" in response, response
            answers.append("temporary response")
            assert "temporary response" in prompt("test override")
            assert requests[-1]["model"] == "fixture"
        assert preference() == "local/alternate"
        config.write_text(json.dumps(current))
        with terminal("-r", thread) as prompt:
            assert "49152" in prompt("/context")
            before = history.read_bytes()
            assert "Model selected" in prompt("/model default")
            assert "40960" in prompt("/context")
            assert preference() is None and history.read_bytes() == before
        answers.append("inherited")
        assert run("-p", "-r", thread, "test default") == "inherited\n"
        assert requests[-1]["model"] == "current"
    finally:
        config.write_bytes(previous)


def file_roundtrip(prompt=None):
    target = workspace / ("terminal-file" if prompt else "print-file")

    def apply(tool, **args):
        answers.extend([call(tool, path=target.name, **args), "change complete"])
        response = prompt("change file") if prompt else run("-p", "change file")
        assert "change complete" in response

    assert not target.exists()
    apply("write", content="original long text")
    assert target.read_text() == "original long text"
    apply("write", content="target")
    assert target.read_text() == "target"
    target.write_text("external\ntarget\nend")
    apply("edit", edits=[{"old": "target", "new": "changed"}])
    assert target.read_text() == "external\nchanged\nend"


def closed_stdout():
    """Break the output pipe after the side effect, before the final answer."""
    marker = workspace / "effect-count"
    answers.append(call("shell", command="printf x >> effect-count"))
    held = Paused("done")
    with subprocess.Popen([binary, "-p", "--shell", "--json", "run once"], cwd=workspace, env=env,
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
        try:
            assert held.started.wait(15)
            assert marker.read_bytes() == b"x"
            proc.stdout.close()
            held.release.set()
            assert proc.wait(timeout=15) != 0
            assert marker.read_bytes() == b"x"
        finally:
            held.release.set()
            if proc.poll() is None:
                proc.kill()


def heuristics_extension(prompt):
    """Heuristics stay off by default, curate via Code Mode, preload on new Threads, and survive resume."""
    assert "disabled" in prompt("/heuristics")
    # Default off: no heuristics section or tool namespace exposed.
    answers.append("baseline")
    assert "baseline" in run("-p", "check default heuristics")
    assert "Workspace heuristics" not in requests[-1]["instructions"]
    assert "heuristics" not in requests[-1]["instructions"]

    # Opt-in via --heuristics: model adds an item via Code Mode, next Thread preloads it,
    # and resuming the first Thread keeps its frozen baseline without BindingMismatch.
    code = (
        'const r = await tools.heuristics.update({ops:[{op:"add",text:"Run zig fmt before build"}]});'
        'return r.structuredContent.entries[0].id;'
    )
    answers.extend([call("execute", code=code), "saved"])
    assert "saved" in run("-p", "--heuristics", "learn gotcha")
    first_req = requests[-2]
    assert "Workspace heuristics" in first_req["instructions"]
    assert "Run zig fmt before build" not in first_req["instructions"]

    # Next fresh Thread preloads [h1] automatically.
    answers.append("recalled")
    assert "recalled" in run("-p", "--heuristics", "use gotcha")
    second_req = requests[-1]
    assert "- [h1] Run zig fmt before build" in second_req["instructions"]

    # Interactive /heuristics lists, drops, and clears; resuming after disk changes succeeds.
    listed = prompt("/heuristics")
    assert "h1  Run zig fmt before build" in listed, listed
    assert "Dropped h1." in prompt("/heuristics drop h1")
    assert "No heuristics recorded" in prompt("/heuristics")

    # Add again and test clear + resume preservation across changes.
    answers.extend([call("execute", code=code), "saved2"])
    assert "saved2" in run("-p", "--heuristics", "learn again")
    assert "Workspace heuristics cleared." in prompt("/heuristics clear")
    assert "No heuristics recorded" in prompt("/heuristics")
    # Resume the previous heuristics-enabled Thread after its disk store was cleared.
    answers.append("continued")
    assert "continued" in run("-p", "-c", "continue safely")


def interactive():
    with terminal("--shell") as prompt:
        file_roundtrip(prompt)
        heuristics_extension(prompt)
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
        skill_reload(prompt, original)
        reply = prompt("/fork")
        assert "Thread " in reply, reply
        fork = re.search(r"[0-9a-f]{32}", reply).group()
        assert fork != original
        answers.append("handoff")
        assert "History summarized" in prompt("/compact")
        assert original in prompt("/resume " + original)
        assert "Thread " in prompt("/new")
        assert "No completed" in prompt("/compact")
        assert "Thread " in prompt("/resume " + fork)
        # Set retention for the parent only. Forking must preserve its deadlines.
        config = settings / "config.json"
        previous = config.read_text()
        config.write_text(json.dumps({**json.loads(previous), "shellLogRetentionDays": 1}))
        try:
            assert "Thread " in prompt("/new")
        finally:
            config.write_text(previous)
        # Keep the output small in bytes but exceed both tools' line limits.
        assert "Model selected" in prompt("/model local/alternate")
        original = re.search(r"[0-9a-f]{32}", prompt("/context")).group()
        parent = settings / "threads" / original
        answers.extend([call("shell", command="awk 'BEGIN {for(i=0;i<2100;i++)print 7}'"),
                        call("execute", code="await tools.shell({command:\"awk 'BEGIN {for(i=0;i<2100;i++)print 8}'\"});"
                             "store('fork', 73); image('data:image/png;base64," + png +
                             "'); text('x\\n'.repeat(2101))"), "files ready"])
        result = prompt("make managed outputs")
        assert "files ready" in result, result[-300:]
        files = list((parent / "outputs").iterdir())
        assert len(files) == 3, files
        shell = next(f for f in files if f.name.startswith("shell-"))
        data = shell.read_bytes()
        shell.write_bytes(b"!" + data[1:])
        assert "Corrupt" in prompt("/fork")
        assert original in prompt("/context")
        shell.write_bytes(data)
        child_id = re.search(r"[0-9a-f]{32}", prompt("/fork")).group()
        child = settings / "threads" / child_id
        assert "49152" in prompt("/context")
        state = json.loads((child / "state.json").read_text())
        assert state["config"]["model"] == "local/alternate"
        files.extend([next((parent / "images").iterdir()), parent / state["codeStore"]["blob"]])
        for src in files:
            dest = child / src.relative_to(parent)
            assert dest.read_bytes() == src.read_bytes() and not src.samefile(dest)
        history = (child / "history" / "000001.jsonl").read_text()
        assert original not in history and child_id in history
        managed = [row for row in map(json.loads, history.splitlines())
                   if row.get("message", {}).get("role") == "tool_result"]
        assert len(managed) == 2
        direct = managed[0]["message"]
        preview, = direct["content"]
        lines = preview["text"].splitlines()
        assert lines[:-1] == ["7"] * 1999
        assert "truncated, lines 102-2100" in lines[-1]
        assert lines[-1].endswith(direct["details"]["fullOutputPath"])
        assert Path(direct["details"]["fullOutputPath"]).read_bytes() == b"7\n" * 2100
        for row in managed:
            details = row["message"]["details"]
            assert details["expiresAt"] == row["timestamp"] + 86_400_000
            assert Path(details["fullOutputPath"]).parent.samefile(child / "outputs")
        nested, = managed[-1]["message"]["details"]["shellOutputs"]
        assert nested["expiresAt"] <= managed[-1]["message"]["details"]["expiresAt"]
        assert Path(nested["fullOutputPath"]).read_bytes() == b"8\n" * 2100
        parent.rename(settings / "offline")
        assert child_id in prompt("/reload")
        answers.extend([call("execute", code="return load('fork')"), "independent"])
        assert "independent" in prompt("verify store")
        assert "73" in requests[-1]["input"][-1]["output"]
        assert "Removed 0" in prompt("/gc")
        # Interrupt a separate CLI before its first commit. Its writer lock
        # prevents collection while it is live, even in the same workspace.
        extra_master, extra_slave = pty.openpty()
        extra = subprocess.Popen([binary], env=env, cwd=workspace, stdin=extra_slave,
                                 stdout=extra_slave, stderr=extra_slave)
        os.close(extra_slave)
        try:
            banner = b""
            while not banner.endswith(b"> "):
                assert select.select([extra_master], [], [], 10)[0]
                banner += os.read(extra_master, 32768)
            pending, = (settings / "threads").glob(".pending-*")
            assert "and 0 abandoned" in prompt("/gc")
            assert pending.is_dir()
        finally:
            if extra.poll() is None:
                extra.kill()
            extra.wait(timeout=5)
            os.close(extra_master)
        assert "and 1 abandoned" in prompt("/gc")
        assert not pending.exists()


def summary_model():
    """A separate Messages endpoint summarizes history for a Responses model."""
    seen = []

    class Summarizer(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            assert self.path == "/v1/messages"
            assert self.headers.get("Authorization") is None and self.headers.get("x-api-key") is None
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            seen.append(body)
            assert body["model"] == "digest" and body["max_tokens"] == 256
            assert not body["stream"] and "tools" not in body and "reasoning" not in body
            assert "Markdown" in body["system"]
            assert "first response" in str(body["messages"])
            data = json.dumps({"role": "assistant", "stop_reason": "end_turn",
                               "content": [{"type": "text", "text": "separate handoff"}],
                               "usage": {"input_tokens": 400, "output_tokens": 5}}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Summarizer) as summaries:
        threading.Thread(target=summaries.serve_forever, daemon=True).start()
        path = settings / "config.json"
        original = path.read_bytes()
        config = json.loads(original)
        config["reasoning"] = "high"
        for model in config["providers"]["local"]["models"].values():
            model["reasoning"] = True
        config["providers"]["notes"] = {
            "baseUrl": f"http://127.0.0.1:{summaries.server_port}/v1", "protocol": "messages",
            "auth": "none", "stream": False,
            "models": {"digest": {"contextWindow": 8192, "maxOutputTokens": 256, "tools": False},
                       "tiny": {"contextWindow": 100, "tools": False}}}
        config["compaction"] = {"model": "notes/tiny", "keepRecentTokens": 0}
        path.write_text(json.dumps(config))
        master, slave = pty.openpty()
        process = subprocess.Popen([binary], env=env, cwd=workspace, stdin=slave, stdout=slave, stderr=slave)

        def prompt(command=None):
            if command:
                os.write(master, (command + "\n").encode())
            output = b""
            while not output.endswith(b"> "):
                assert select.select([master], [], [], 10)[0], (output, process.poll())
                output += os.read(master, 32768)
            return output.decode()

        def reload_model(name):
            config["compaction"]["model"] = name
            path.write_text(json.dumps(config))
            return prompt("/reload")

        try:
            assert "Octoii" in prompt()
            answers.append("first response")
            assert "first response" in prompt("hello")
            thread = re.search(r"[0-9a-f]{32}", prompt("/context")).group()
            count = len(requests)
            assert "SummaryStepTooLarge" in prompt("/compact")
            assert thread in reload_model("secure/test")
            assert "MissingCredentials" in prompt("/compact")
            assert thread in reload_model("notes/digest")
            assert "notes/digest  8192 token window" in prompt("/context")
            assert "UnknownCompactionModel" in reload_model("notes/absent")
            assert not seen and len(requests) == count
            assert "Model selected" in prompt("/model local/alternate")
            assert "History summarized" in prompt("/compact")
            assert len(seen) == 1 and len(requests) == count
            rows = [json.loads(line) for line in (settings / "threads" / thread / "history" / "000001.jsonl").read_text().splitlines()]
            usage = [r for r in rows if r.get("purpose") == "summary"]
            assert len(usage) == 1 and usage[0]["model"] == "notes/digest"
            assert usage[0]["usage"]["output"] == 5
            answers.append("continued")
            assert "continued" in prompt("continue")
            req = requests[-1]
            assert req["model"] == "alternate" and req["reasoning"]["effort"] == "high"
            assert "separate handoff" in str(req["input"]) and "first response" not in str(req["input"])
            assert req["tools"]
            assert "Reasoning high (inherited)" in prompt("/reasoning")
            assert "preference saved" in prompt("/reasoning low")
            assert thread in reload_model(None)
            assert "Reasoning low" in prompt("/reasoning")
            answers.append("low effort")
            assert "low effort" in prompt("verify reasoning")
            assert requests[-1]["reasoning"]["effort"] == "low"
            assert "preference cleared" in prompt("/reasoning default")
            assert "Reasoning high (inherited)" in prompt("/reasoning")
            answers.append("inherited")
            assert "History summarized" in prompt("/compact")
            assert requests[-1]["model"] == "alternate" and len(seen) == 1
            os.write(master, b"/exit\n")
            assert process.wait(timeout=5) == 0
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            os.close(master)
            os.close(slave)
            path.write_bytes(original)
            summaries.shutdown()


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
        while not re.search(rb"guidance #[0-9]+ accepted", output):
            assert select.select([master], [], [], 5)[0], output
            output += os.read(master, 32768)
        assert len(re.findall(rb"guidance #[0-9]+ accepted", output)) == 1, output
        assert b"Guidance accepted." not in output, output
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


def idle_notifications():
    for name in ("notify", "watching", "listed", "release", "finish", "pong"):
        setattr(server, name, threading.Event())
    (settings / "mcp.json").write_text(json.dumps({"mcpServers": {
        "pipe": {"command": sys.executable, "args": [str(Path(__file__).resolve()), "--mcp", "--notify", "--track"]},
        "feed": {"url": f"http://127.0.0.1:{server.server_port}/events"},
    }}))
    master, slave = pty.openpty()
    process = subprocess.Popen([binary], env=env, cwd=workspace, stdin=slave, stdout=slave, stderr=slave)

    def prompt(command=None):
        if command:
            os.write(master, command + b"\n")
        output = b""
        while not output.endswith(b"> "):
            assert select.select([master], [], [], 7)[0], (output, process.poll())
            output += os.read(master, 32768)
        return output

    try:
        assert b"Octoii" in prompt()
        assert server.watching.wait(5)
        before = len(requests)
        config_path = settings / "mcp.json"
        config = json.loads(config_path.read_text())
        launches = workspace / "launches"
        initial_pid = launches.read_text()
        initial_http = len(capabilities)
        assert b"Thread " in prompt(b"/reload")
        assert launches.read_text() == initial_pid and len(capabilities) == initial_http
        # No prompt, model request, or /mcp command triggers this refresh.
        server.notify.set()
        (workspace / "stdio-notify").touch()
        assert server.listed.wait(4)
        for _ in range(100):
            if (workspace / "stdio-listed").exists():
                break
            time.sleep(0.01)
        assert (workspace / "stdio-listed").exists()
        assert (workspace / "stdio-pong").exists()
        status = prompt(b"/mcp")
        assert status.count(b"1 tools  resources  refreshing") == 2, status
        assert len(requests) == before
        server.release.set()
        (workspace / "stdio-release").touch()
        for _ in range(50):
            status = prompt(b"/mcp")
            if status.count(b"2 tools  resources") == 2:
                break
            time.sleep(0.02)
        else:
            raise AssertionError(status)
        answers.extend([call("execute", code="return [await tools.pipe['issue.new']({}),"
                            "await tools.feed['issue.new']({})]"), "idle refresh"])
        assert b"idle refresh" in prompt(b"call both tools")
        assert len(requests) == before + 2
        assert json.loads(requests[-1]["input"][-1]["output"]) == ["new tool", "new tool"]
        # A bad replacement must leave the current connections and their catalogs intact.
        config_path.write_text('{"mcpServers":{"broken":{}}}')
        assert b"InvalidMcpConfig" in prompt(b"/reload")
        assert prompt(b"/mcp").count(b"2 tools  resources") == 2
        assert launches.read_text() == initial_pid and len(capabilities) == initial_http

        # Only the changed child should restart. Keep the HTTP session, including its stream.
        pipe = config["mcpServers"]["pipe"]
        pipe["args"].remove("--notify")
        pipe["env"] = {"MARKER": "second"}
        config_path.write_text(json.dumps(config))
        assert b"Thread " in prompt(b"/reload")
        status = prompt(b"/mcp")
        assert b"pipe  connected  1 tools" in status, status
        assert b"feed  connected  2 tools" in status, status
        assert len(launches.read_text().splitlines()) == 2 and len(capabilities) == initial_http
        answers.extend([call("execute", code="return await tools.feed['issue.new']({})"), "retained"])
        assert b"retained" in prompt(b"call retained service")
        assert requests[-1]["input"][-1]["output"] == "new tool"
        # Stopping an open SSE subscription must not wait for the server to close it.
        assert b"feed  disabled" in prompt(b"/mcp disable feed")
        assert b"Thread " in prompt(b"/reload")
        assert b"feed  disabled" in prompt(b"/mcp")
        assert len(capabilities) == initial_http
        os.write(master, b"/exit\n")
        assert process.wait(timeout=4) == 0
    finally:
        server.notify.set()
        server.release.set()
        server.finish.set()
        (workspace / "stdio-release").touch()
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(slave)
        os.close(master)


def project_mcp():
    project = workspace / ".octoii"
    project.mkdir(exist_ok=True)
    (workspace / ".git").mkdir(exist_ok=True)
    subdir = workspace / "mcp-nested"
    subdir.mkdir()
    local = project / "mcp.json"
    user = settings / "mcp.json"
    script = str(Path(__file__).resolve())
    user_config = {"mcpServers": {"docs": {"command": sys.executable, "enabled": False,
                                            "env": {"OCTOII_USER_ONLY": "user-only-mcp-value"}}}}
    user.write_text(json.dumps(user_config))
    config = {"mcpServers": {"docs": {"command": sys.executable,
                                      "args": [script, "--mcp", "--project-test"],
                                      "roots": True, "logLevel": "warning",
                                      "env": {"OCTOII_SOURCE": "project"}}}}
    server.got_root = threading.Event()
    server.root_refused = threading.Event()
    server.test_idle_logs = threading.Event()
    server.close_idle = threading.Event()
    config["mcpServers"]["web"] = {"url": f"http://127.0.0.1:{server.server_port}/project-mcp",
                                   "roots": True, "logLevel": "warning"}
    local.write_text(json.dumps(config))
    before = len(capabilities)
    launches = workspace / "project-launches"
    answers.append("ignored")
    assert run("-p", "ignore project") == "ignored\n"
    assert not launches.exists() and len(capabilities) == before
    assert "- docs" not in requests[-1]["instructions"]
    answers.extend([call("execute", code="return [await tools.docs['issue.get']({id:17}),"
                                         "await tools.web['issue.get']({id:17})]"), "project"])
    assert run("--project-mcp", "-p", "project") == "project\n"
    assert len(capabilities) == before + 1
    assert json.loads(requests[-1]["input"][-1]["output"]) == [{"id": 17}, {"id": 17}]
    assert len(launches.read_text().splitlines()) == 1
    assert "user-only-mcp-value" not in str(requests[-1])

    server.test_idle_logs.set()
    master, slave = pty.openpty()
    process = subprocess.Popen([binary, "--project-mcp"], env=env, cwd=subdir,
                               stdin=slave, stdout=slave, stderr=slave)

    def prompt(line=None):
        if line:
            os.write(master, line + b"\n")
        reply = b""
        while not reply.endswith(b"> "):
            assert select.select([master], [], [], 8)[0], (reply, process.poll())
            reply += os.read(master, 32768)
        return reply

    try:
        assert b"Octoii" in prompt()
        assert server.root_refused.wait(5)
        status = prompt(b"/mcp")
        assert b"docs  connected" in status and b"web  connected" in status, status
        assert status.count(b"  project") == 2, status
        assert b"logs 1 (highest error)" in status and b"logs 2 (highest alert)" in status, status
        assert stateless_mcp.LOG_DATA.encode() not in status
        startup = launches.read_text()
        assert len(startup.splitlines()) == 2
        user_config["mcpServers"]["extra"] = {"command": "ignored", "enabled": False}
        user.write_text(json.dumps(user_config))
        assert b"Thread " in prompt(b"/reload")
        assert b"extra  disabled" in prompt(b"/mcp")
        assert launches.read_text() == startup
        config["mcpServers"]["docs"]["cwd"] = "mcp-nested"
        local.write_text(json.dumps(config))
        for command in (b"/reload", b"/new"):
            assert b"ProjectMcpChanged" in prompt(command)
            assert b"docs  connected" in prompt(b"/mcp")
        assert launches.read_text() == startup
        assert not (subdir / "project-launches").exists()
        os.write(master, b"/exit\n")
        assert process.wait(timeout=5) == 0
    finally:
        server.close_idle.set()
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(master)
        os.close(slave)
    local.write_text('{"mcpServers":{"docs":{"enabled":true}}}')
    assert run("--project-mcp", "-p", "--json", "invalid", status=2)["code"] == "InvalidMcpConfig"
    answers.append("user only")
    assert run("-p", "ignore invalid project") == "user only\n"
    assert launches.read_text() == startup
    assert stateless_mcp.LOG_DATA not in str(requests)
    for path in (settings / "threads").rglob("*"):
        if path.is_file():
            assert stateless_mcp.LOG_DATA.encode() not in path.read_bytes()


def concurrent_refresh():
    """One listing loses its second page as a peer replaces its complete catalog."""
    args = [str(Path(__file__).resolve()), "--mcp"]
    (settings / "mcp.json").write_text(json.dumps({"mcpServers": {
        "broken": {"command": sys.executable, "args": args + ["--fail-refresh"]},
        "rotate": {"command": sys.executable, "args": args + ["--rotate"]},
        "steady": {"command": sys.executable, "args": args},
    }}))
    snapshot = "const names=()=>search('issue.').matches.map(t=>t.name);"
    old = ["broken.issue.get", "rotate.issue.get", "steady.issue.get"]
    new = ["rotate.issue.first", "rotate.issue.new", "steady.issue.get"]
    answers.extend([
        call("execute", code=snapshot + "const before=names(); await tools.rotate['issue.get']({id:24});"
             "return [before,names(),await tools.steady['issue.get']({id:17})]"),
        call("execute", code=snapshot + "return [names(),await tools.rotate['issue.new']({})]"),
        "catalog verified",
    ])
    before = len(requests)
    assert run("-p", "replace catalogs") == "catalog verified\n"
    assert (workspace / "failed-page").exists()
    assert len(requests) == before + 3
    outputs = [json.loads(req["input"][-1]["output"]) for req in requests[before + 1:]]
    assert outputs == [[old, old, {"id": 17}], [new, "new tool"]], outputs


def slow_startup():
    master, slave = pty.openpty()
    process = subprocess.Popen([binary], env=env, cwd=workspace, stdin=slave, stdout=slave, stderr=slave)

    def prompt(command=None):
        if command:
            os.write(master, command + b"\n")
        output = b""
        while not output.endswith(b"> "):
            assert select.select([master], [], [], 7)[0], output
            output += os.read(master, 32768)
        return output

    try:
        assert b"Octoii" in prompt()
        status = prompt(b"/mcp")
        assert b"slow  connecting" in status and b"later  connecting" in status, status
        assert b"quick  connected" in status, status
        answers.extend([call("execute", code="return search('issue.').matches.map(t=>t.name)"), "ready only"])
        assert b"ready only" in prompt(b"inspect ready tools")
        assert json.loads(requests[-1]["input"][-1]["output"]) == ["quick.issue.get"]
        instructions = requests[-2]["instructions"]
        assert "\n- quick" in instructions and "\n- slow" not in instructions and "\n- later" not in instructions
        answers.append("still available")
        assert b"still available" in prompt(b"keep working")
        (workspace / "ready").touch()
        for _ in range(100):
            if prompt(b"/mcp").count(b"connected  1 tools") == 3:
                break
            time.sleep(0.02)
        else:
            raise AssertionError("Late server did not publish")
        answers.extend([call("execute", code="return await tools.slow['issue.get']({id:17})"), "late server"])
        assert b"late server" in prompt(b"use late server")
        assert json.loads(requests[-1]["input"][-1]["output"]) == {"id": 17}
        os.write(master, b"/exit\n")
        assert process.wait(timeout=5) == 0
    finally:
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
        send(b"/mcp\n")
        assert b"private  needs_auth" in until()
        send(b"/mcp logout private\n")
        assert b"private  needs_auth" in until()
        send(b"/model oauth/test\n")
        assert b"MissingCredentials" in until()
        send(b"/logout oauth\n")
        assert b"Local OAuth credentials removed" in until()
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
        acked = until(b" accepted\r\n")
        send(b"/model default\n")
        switched = until(b"Model selected")
        combined = acked + switched
        matches = re.findall(rb"guidance #([0-9]+) accepted", combined)
        assert len(matches) == 1 and b"Guidance accepted." not in combined, combined
        gid = matches[0]
        state = json.loads((folder / "state.json").read_text())
        assert state["config"] == {"revision": "2"}
        assert state["execution"]["model"] == "local/alternate"
        assert state["execution"]["configRevision"] == "1"
        assert "extra guidance" in str(state)
        assert "extra guidance" not in str(requests[-1]["input"])
        held.release.set()
        finished = until()
        assert b"guided answer" in finished
        applied = b"guidance #" + gid + b" applied: extra guidance"
        assert finished.count(applied) == 1 and b"Guidance accepted." not in finished, finished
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
        task_ack = until(b"Task accepted.")
        assert task_ack.count(b"Task accepted.") == 1 and not re.search(rb"guidance #[0-9]+ accepted", task_ack), task_ack
        send(b"more detail\n")
        compact_ack = until(b" accepted\r\n")
        compact_ids = re.findall(rb"guidance #([0-9]+) accepted", compact_ack)
        assert len(compact_ids) == 1 and b"Guidance accepted." not in compact_ack, compact_ack
        held.release.set()
        compact_done = until()
        assert b"accepted during compaction" in compact_done
        assert compact_done.count(b"guidance #" + compact_ids[0] + b" applied: more detail") == 1, compact_done
        assert b"Guidance accepted." not in compact_done, compact_done
        assert "new task" in str(requests[-1]["input"])
        assert "more detail" in str(requests[-1]["input"])

        held = Paused(call("write", path="late", content="stale"))
        send(b"cancel model\n")
        assert held.started.wait(5)
        send(b"discard me\x03keep this\n")
        cancel_ack = until(b" accepted\r\n")
        cancel_ids = re.findall(rb"guidance #([0-9]+) accepted", cancel_ack)
        assert len(cancel_ids) == 1 and b"Guidance accepted." not in cancel_ack, cancel_ack
        assert "discard me" not in (folder / "state.json").read_text()
        send(b"\x03")
        cancelled_out = until()
        assert b"Turn cancelled" in cancelled_out and b"Guidance accepted." not in cancelled_out, cancelled_out
        assert b"applied" not in cancelled_out, cancelled_out
        held.release.set()
        send(b"/unprocessed\n")
        listed = until()
        key = re.search(rb"Entry ([0-9]+)  keep this", listed)
        assert key and key[1] == cancel_ids[0], (listed, cancel_ids)
        send(b"/unprocessed " + key[1] + b"\n")
        assert b"keep this" in until()
        send(b"/unprocessed next\n")
        assert b"No more guidance" in until()

        answers.append("closed later turn")
        send(b"follow up\n")
        assert b"closed later turn" in until()
        assert "keep this" not in str(requests[-1]["input"])
        # Compact complete steps until the cancelled turn is outside the active window.
        for _ in range(6):
            answers.append("short recap")
            send(b"/compact\n")
            assert b"History summarized" in until()
            assert "keep this" not in str(requests[-1]["input"])
            log = (folder / "history" / "000001.jsonl").read_bytes()
            rows = list(map(json.loads, log.splitlines()))
            cut = rows[-1]["from"]
            assert cut["segment"] == 1
            if b"keep this" in log[:int(cut["offset"])]:
                break
        else:
            raise AssertionError("Compaction never covered the unused guidance")
        assert next(row["status"] for row in reversed(rows) if row["type"] == "turn_end") == "completed"
        assert b"keep this" not in log[int(cut["offset"]):]
        send(b"/reload\n")
        assert b"Thread " in until()
        send(b"/unprocessed " + key[1] + b"\n")
        assert b"keep this" in until()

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
        # The cancelled transport must not delay the next turn or publish
        # tools before the replacement has negotiated a complete list.
        hold = workspace / "hold-reconnect"
        hold.touch()
        try:
            answers.extend([call("execute", code="return search({namespace:'stdio'}).matches"), "retrying"])
            send(b"inspect pending namespace\n")
            assert b"retrying" in until(timeout=1.8)
            assert json.loads(requests[-1]["input"][-1]["output"]) == []
            send(b"/mcp\n")
            assert b"stdio  connecting" in until()
            for _ in range(100):
                if (workspace / "retry-started").exists():
                    break
                time.sleep(0.02)
            assert (workspace / "retry-started").exists()
        finally:
            hold.unlink()
        for _ in range(100):
            send(b"/mcp\n")
            if b"stdio  connected" in until():
                break
            time.sleep(0.02)
        else:
            raise AssertionError("The replacement was not published")
        answers.extend([call("execute", code="return await tools.stdio['issue.get']({id:17})"), "reconnected"])
        send(b"resume tools\n")
        assert b"reconnected" in until()
        assert json.loads(requests[-1]["input"][-1]["output"]) == {"id": 17}
        send(b"/mcp reconnect\n")
        assert b"stdio  connected" in until()
        send(b"/mcp disable stdio\n")
        assert b"stdio  disabled" in until()
        send(b"/mcp enable stdio\n")
        assert b"stdio  connected" in until()
        answers.extend([call("execute", code="return await tools.stdio['issue.get']({id:24})"),
                        call("execute", code="return await tools.stdio['issue.new']({})"), "refreshed"])
        send(b"refresh directory\n")
        assert b"refreshed" in until()
        assert requests[-1]["input"][-1]["output"] == "new tool"
        send(b"\x0f")
        assert b"Tool details on" in until()
        send(b"\x0f")
        assert b"Tool details off" in until()
        answers.append(call("execute", code="return await tools.remote['issue.get']({id:30})"))
        send(b"progress then cancel\n")
        progress = until(b"MCP progress 42/100")
        assert b"do-not-display" not in progress and b"MCP progress 100/100" not in progress
        send(b"\x1b")
        stopped = until()
        assert b"Turn cancelled" in stopped and b"MCP progress 2/100" not in stopped
        assert cancelled.wait(3)
        assert "elicitation" in capabilities[-1]
        cases = [20, 22, 23, "http"]
        if "url" in capabilities[-1]["elicitation"]:
            cases.append(21)
        for kind in cases:
            code = (f"return await tools.stdio['issue.get']({{id:{kind}}})" if kind != "http" else
                    "return (await tools.mcp.read_resource({server:'remote',uri:'fixture://ask'})).contents[0].text.slice(0,8)")
            answers.extend([call("execute", code=code), "handled input"])
            send(b"invoke MCP\n")
            if kind == 21:
                display = until(b"MCP choice: ")
                assert b"service.invalid" in display and b"opaque-value" not in display
                send(b"decline\n")
            else:
                display = until(b"MCP form: ")
                assert (b"remote" if kind == "http" else b"stdio") in display
                if kind == 22:
                    send(b"\x1b")
                elif kind == 23:
                    send(b"decline\n")
                else:
                    send(b'{"label":"a"}\n')
                    assert b"Invalid form" in until(b"MCP form: ")
                    send(b'{"label":"private-choice"}\n')
                    until(b"MCP send / edit / decline: ")
                    send(b"send\n")
            assert b"handled input" in until()
            output = requests[-1]["input"][-1]["output"]
            assert output == "answered" if kind == "http" else json.loads(output) == {"id": 17}
            assert "private-choice" not in str(requests[-1])
        held = Paused("fork draft")
        answers.append("fork guided")
        send(b"fork start\n")
        assert held.started.wait(5)
        send(b"once only\n")
        fork_ack = until(b" accepted\r\n")
        fork_ids = re.findall(rb"guidance #([0-9]+) accepted", fork_ack)
        assert len(fork_ids) == 1, fork_ack
        held.release.set()
        fork_turn = until()
        assert b"fork guided" in fork_turn
        assert fork_turn.count(b"guidance #" + fork_ids[0] + b" applied: once only") == 1, fork_turn
        send(b"/fork\n")
        forked_out = until()
        assert b"Thread " in forked_out, forked_out
        assert b"applied" not in forked_out and b"Tool execute" not in forked_out and b"completed" not in forked_out, forked_out
        send(b"\x04")
        assert process.wait(timeout=5) == 0
        assert_terminal_restored(slave, saved)
        for path in folder.rglob("*"):
            if path.is_file():
                data = path.read_bytes()
                assert all(term not in data for term in (b"example-secret", b"private-choice", b"opaque-value"))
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


def crash_during_tool():
    """Kill the real print-mode client after the effect, before its receipt."""
    marker = workspace / "effect-count"
    release = workspace / "effect-release"
    (settings / "mcp.json").write_text(json.dumps({"mcpServers": {
        "demo": {"command": sys.executable, "args": [str(Path(__file__).resolve()), "--mcp", "--hold-result"]},
    }}))
    for name, action in (
        ("shell", call("shell", command="echo shell >> effect-count; "
                       "for i in 1 2 3 4 5 6 7 8 9 10; do test -f effect-release && break; sleep 1; done")),
        ("mcp", call("execute", code="try {return await tools.demo['issue.get']({id:17})} "
                                    "catch(e) {return e.code}")),
    ):
        marker.unlink(missing_ok=True)
        release.unlink(missing_ok=True)
        previous = set((settings / "threads").iterdir())
        before = len(requests)
        answers.append(action)
        proc = subprocess.Popen([binary, "-p", "--json", "--shell", "record " + name],
                                env=env, cwd=workspace, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            deadline = time.monotonic() + 15
            while not marker.exists() or not marker.stat().st_size:
                assert proc.poll() is None and time.monotonic() < deadline, name
                time.sleep(0.02)
            proc.kill()
            proc.wait(timeout=5)
        finally:
            release.touch()
            if proc.poll() is None:
                proc.kill()
            proc.communicate(timeout=15)
        thread, = [p for p in (set((settings / "threads").iterdir()) - previous) if (p / "state.json").exists()]
        state = json.loads((thread / "state.json").read_text())
        tool = state["execution"]["tool"]
        if name == "mcp":
            tool = tool["script"]["slots"][0]["frame"]
        assert tool["stage"] == "running" and tool["replay"] == "unsafe"
        assert not answers and len(requests) == before + 1
        answers.append("recovered")
        done = run("-p", "--json", "--shell", "-r", thread.name)
        assert done["text"] == "recovered" and done["turnId"] == state["execution"]["turn"]
        assert len(requests) == before + 2 and marker.read_text().splitlines() == [name]
        last = requests[-1]["input"][-1]
        assert last["type"] == "function_call_output" and "interrupted" in last["output"].lower(), last
        history = [json.loads(line) for line in (thread / "history" / "000001.jsonl").read_text().splitlines()]
        assert sum(entry["type"] == "turn_end" for entry in history) == 1
        assert sum(entry.get("message", {}).get("role") == "tool_result" for entry in history) == 1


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
                                "models": {"fixture": {"contextWindow": 32768, "input": ["text", "image"]},
                                           "alternate": {"contextWindow": 49152, "input": ["text", "image"]},
                                           "plain": {"contextWindow": 32768, "tools": False}}},
                      "oauth": {"baseUrl": "https://example.invalid/v1", "protocol": "responses",
                                "auth": "oauth", "oauth": {"issuer": "https://id.invalid", "clientId": "demo"},
                                "models": {"test": {"contextWindow": 32768}}},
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
    streamed_output()
    model_preferences()
    file_roundtrip()
    closed_stdout()
    narrow_terminal()
    answers.extend([call("execute", code="const x=await tools.read({path:'note'});store('value',x.text);return x.text"), "stored"])
    assert run("-p", "--json", "-r", result["threadId"], "remember")["text"] == "stored"
    assert "the" in str(requests[-1]["input"][-1])
    answers.extend([[call("read", path="note"), call("glob", pattern="note"), call("grep", pattern="the")],
                    "read batch"])
    batch = run("-p", "--json", "inspect three ways")
    assert batch["text"] == "read batch"
    saved_batch = json.loads((settings / "threads" / batch["threadId"] / "state.json").read_text())
    assert saved_batch["position"]["revision"] == "7" and saved_batch["execution"] is None
    inputs = requests[-1]["input"]
    declared = [item for item in inputs if item.get("type") == "function_call"]
    paired = [item for item in inputs if item.get("type") == "function_call_output"]
    assert [item["name"] for item in declared] == ["read", "glob", "grep"]
    assert [item["call_id"] for item in declared] == [item["call_id"] for item in paired]
    assert paired[0]["output"] == "the" and all("note" in item["output"] for item in paired[1:])
    answers.append("read again")
    assert run("-p", "-r", batch["threadId"], "recall") == "read again\n"
    assert requests[-1]["input"][:len(inputs)] == inputs
    answers.extend([call("execute", code="const r=await Promise.all([tools.read({path:'note'}),"
                         "tools.glob({pattern:'note'})]);return [r[0].text,r[1].paths]"), "script reads"])
    assert run("-p", "script reads") == "script reads\n"
    assert json.loads(requests[-1]["input"][-1]["output"]) == ["the", [str((workspace / "note").resolve())]]
    answers.extend([call("shell", command="printf fixture"), "shell verified"])
    assert run("-p", "--shell", "test shell") == "shell verified\n"
    assert "fixture" in str(requests[-1]["input"][-1])
    assert "shell" in {t["name"] for t in requests[-1]["tools"]}
    low_returns()
    interactive()
    summary_model()
    crash_after_ack()
    waiting_binding()
    (settings / "mcp.json").write_text(json.dumps({"mcpServers": {
        "stdio": {"command": sys.executable, "args": [str(Path(__file__).resolve()), "--mcp"]},
        "private": {"url": "https://example.invalid/mcp",
                    "oauth": {"issuer": "https://id.invalid", "clientId": "demo"}},
        "remote": {"url": f"http://127.0.0.1:{server.server_port}/mcp"},
    }}))
    live_input()
    resource_config = json.loads((settings / "mcp.json").read_text())
    resource_config["mcpServers"]["stdio"]["args"].append("--resource-tool")
    (settings / "mcp.json").write_text(json.dumps(resource_config))
    server.resource_tool = True
    for name in ["stdio", "remote"]:
        answers.extend([call("execute", code=f"return await tools.{name}['issue.get']({{id:17}})"), "received"])
        assert run("-p", "get issue") == "received\n"
        assert name in requests[-1]["instructions"]
        assert "issue.get" not in {t["name"] for t in requests[-1]["tools"]}
        assert json.loads(requests[-1]["input"][-1]["output"]) == {"id": 17}, requests[-1]["input"][-1]
        code = """
        const server = %s;
        const m = tools.mcp;
        const first = await m.list_resources({server});
        const page = await m.list_resources({server, cursor:first.nextCursor});
        const templates = await m.list_resource_templates({server});
        const last = await m.list_resource_templates({server, cursor:templates.nextCursor});
        const uri = page.resources[0].uri;
        const result = await m.read_resource({server, uri});
        const tool = await tools[server].read_resource({uri});
        return [result.server, result.contents[0].text, result.contents[1].blob, last.resourceTemplates[0].uriTemplate, tool];
        """ % json.dumps(name)
        answers.extend([call("execute", code=code), "resource read"])
        assert run("-p", "get a resource") == "resource read\n"
        assert not any(t["name"].startswith("mcp.") for t in requests[-1]["tools"])
        assert json.loads(requests[-1]["input"][-1]["output"]) == [
            name, name, "YQ==", "fixture://{name}", "tool-" + name]
    server.resource_tool = False
    for kind in (20, 21):
        code = "try { await tools.stdio['issue.get']({id:%d}) } catch (e) { return e.message }" % kind
        answers.extend([call("execute", code=code), "no interaction"])
        assert run("-p", "headless MCP") == "no interaction\n"
        assert capabilities[-1] == {}
        assert "requires interactive input" in requests[-1]["input"][-1]["output"]
        assert "opaque-value" not in str(requests[-1])
    for code in ["image(await tools.stdio['issue.get']({id:25}))",
                 "const x=(await tools.mcp.read_resource({server:'remote',uri:'fixture://image'})).contents[0];"
                 "image({type:'image',mimeType:x.mimeType,data:x.blob})"]:
        answers.extend([call("execute", code=code), "image received"])
        assert run("-p", "read fixture image") == "image received\n"
        assert "data:image/png;base64," + png in str(requests[-1]["input"])
    (settings / "mcp.json").write_text(json.dumps({"mcpServers": {
        "quick": {"command": sys.executable, "args": [str(Path(__file__).resolve()), "--mcp"]},
        "later": {"command": sys.executable, "args": [str(Path(__file__).resolve()), "--mcp", "--slow"]},
        "slow": {"command": sys.executable, "args": [str(Path(__file__).resolve()), "--mcp", "--slow"]},
    }}))
    slow_startup()
    concurrent_refresh()
    idle_notifications()
    server.refused = threading.Event()
    (settings / "mcp.json").write_text(json.dumps({"mcpServers": {
        "fallback": {"url": f"http://127.0.0.1:{server.server_port}/post-only"},
    }}))
    answers.extend([call("execute", code="return await tools.fallback['issue.get']({id:17})"), "post succeeded"])
    assert run("-p", "call after GET refusal") == "post succeeded\n"
    assert server.refused.is_set()
    assert json.loads(requests[-1]["input"][-1]["output"]) == {"id": 17}
    stateless_mcp.exercise(binary, settings, workspace, env, server, answers, requests, call, run)
    project_mcp()
    crash_during_tool()
    assert not answers
    server.shutdown()
    print("CLI PASS: terminal, interrupted creation cleanup, independent fork, retention, summary model, steering, cancellation, edit, JSONL, resume, shell, Code Mode, MCP transports, lifecycle, idle notifications, resources, images, session and stateless elicitation, project MCP")
