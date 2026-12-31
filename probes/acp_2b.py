"""End-to-end Stage 2B ACP v2 probe against the built `octoii` binary.

Exercises all Stage 2B bidirectional capabilities against local loopback HTTP
and fixture stdio MCP servers (zero external network traffic), validating every
ACP wire frame against packages/acp/schemas/acp-v2.schema.json:
  1. `octoii --acp --approval`: allow_once, read passthrough, reject_once,
     allow_always, reject_always, requires_action + mid-approval session/cancel
     emitting $/cancel_request and settling idle(cancelled).
  2. `octoii --acp` with session-level stdio `mcpServers` + Code Mode tool call
     triggering `elicitation/create` (form) with `requires_action` -> `running`
     and invalid mcpServers -32602 rejection.
  3. `auth/status` across not_required, unauthenticated, and authenticated
     (verifying zero secrets appear in wire frames) + -32601 on auth/login.
  4. Real process closed loop:
     - `octoii --connect -p "..." -- octoii --acp` (single-turn)
     - Interactive PTY `octoii --connect -- octoii --acp --approval`
       (interactive permission approval + `/title` + `/auth` + `/exit`).
"""
import http.server
import json
import os
from pathlib import Path
import pty
import queue
import re
import select
import subprocess
import sys
import tempfile
import threading
import time

try:
    from jsonschema import Draft202012Validator
    HAS_JSONSCHEMA = True
except ImportError:
    HAS_JSONSCHEMA = False

ROOT = Path(__file__).resolve().parents[1]
SCHEMA_PATH = ROOT / "packages/acp/schemas/acp-v2.schema.json"
BINARY = Path(sys.argv[1] if len(sys.argv) > 1 else ROOT / "zig-out/bin/octoii").resolve()
SCHEMA = json.loads(SCHEMA_PATH.read_text())
DEFS = SCHEMA["$defs"]


class SchemaChecker:
    def __init__(self):
        self.validators = {}
        self.frames_checked = 0
        if HAS_JSONSCHEMA:
            for name in (
                "InitializeRequest", "InitializeResponse", "Error",
                "NewSessionRequest", "NewSessionResponse",
                "CloseSessionRequest", "CloseSessionResponse",
                "PromptRequest", "PromptResponse",
                "CancelSessionNotification", "CancelRequestNotification",
                "UpdateSessionNotification",
                "RequestPermissionRequest", "RequestPermissionResponse",
                "CreateElicitationRequest", "CreateElicitationResponse",
                "CompleteElicitationNotification",
                "AuthStatusRequest", "AuthStatusResponse",
                "AuthStatusUpdateNotification",
            ):
                doc = {
                    "$schema": SCHEMA.get("$schema", "https://json-schema.org/draft/2020-12/schema"),
                    "$defs": DEFS,
                    "$ref": f"#/$defs/{name}",
                }
                self.validators[name] = Draft202012Validator(doc)

    def check(self, def_name, payload):
        self.frames_checked += 1
        assert isinstance(payload, dict), (def_name, payload)
        if def_name in self.validators:
            self.validators[def_name].validate(payload)


CHECKER = SchemaChecker()


def sse_reply(text):
    msg = {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}
    events = [
        {"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "role": "assistant", "content": []}},
        {"type": "response.content_part.added", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": ""}},
        {"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": text},
        {"type": "response.output_item.done", "output_index": 0, "item": msg},
        {"type": "response.completed", "response": {"status": "completed", "output": [msg], "usage": {"input_tokens": 12, "output_tokens": 5}}},
    ]
    return "".join(f"data: {json.dumps(e)}\n\n" for e in events)


def sse_tool_call(call_id, name, args_obj):
    item = {
        "type": "function_call",
        "call_id": call_id,
        "name": name,
        "arguments": json.dumps(args_obj),
    }
    events = [
        {"type": "response.output_item.added", "output_index": 0, "item": item},
        {"type": "response.output_item.done", "output_index": 0, "item": item},
        {"type": "response.completed", "response": {"status": "completed", "output": [item], "usage": {"input_tokens": 10, "output_tokens": 6}}},
    ]
    return "".join(f"data: {json.dumps(e)}\n\n" for e in events)


class MockResponsesServer:
    def __init__(self, handler_fn):
        self.handler_fn = handler_fn
        self.requests = []
        server = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_):
                return

            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length).decode("utf-8"))
                server.requests.append(body)
                payload = server.handler_fn(body).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                self.wfile.flush()

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    @property
    def base_url(self):
        return f"http://127.0.0.1:{self.port}/v1"

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


class AcpPeer:
    def __init__(self, binary, env, cwd, extra_args=()):
        self.proc = subprocess.Popen(
            [str(binary), "--acp", *extra_args],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=str(cwd),
            env=env,
        )
        self.next_id = 1
        self.responses = {}
        self.events = queue.Queue()
        self.reverse_requests = queue.Queue()
        self.cancel_requests = queue.Queue()
        self.lock = threading.Lock()
        self.stderr_chunks = []
        self.raw_frames = []
        self.reader_error = None
        self.reader = threading.Thread(target=self._read_loop, daemon=True)
        self.stderr_reader = threading.Thread(target=self._stderr_loop, daemon=True)
        self.reader.start()
        self.stderr_reader.start()

    def _stderr_loop(self):
        while True:
            chunk = self.proc.stderr.read(4096)
            if not chunk:
                break
            self.stderr_chunks.append(chunk.decode("utf-8", errors="replace"))

    def _read_loop(self):
        try:
            for raw_line in self.proc.stdout:
                text = raw_line.decode("utf-8").rstrip("\r\n")
                if not text:
                    continue
                self.raw_frames.append(text)
                msg = json.loads(text)
                assert msg.get("jsonrpc") == "2.0", msg
                if "method" in msg and "id" in msg:
                    method = msg["method"]
                    if method == "session/request_permission":
                        CHECKER.check("RequestPermissionRequest", msg["params"])
                    elif method == "elicitation/create":
                        CHECKER.check("CreateElicitationRequest", msg["params"])
                    self.reverse_requests.put(msg)
                elif "method" in msg:
                    method = msg["method"]
                    if method == "session/update":
                        CHECKER.check("UpdateSessionNotification", msg["params"])
                    elif method == "$/cancel_request":
                        CHECKER.check("CancelRequestNotification", msg["params"])
                        self.cancel_requests.put(msg["params"])
                    elif method == "elicitation/complete":
                        CHECKER.check("CompleteElicitationNotification", msg["params"])
                    elif method == "auth/status_update":
                        CHECKER.check("AuthStatusUpdateNotification", msg["params"])
                    self.events.put(msg)
                else:
                    rid = msg.get("id")
                    with self.lock:
                        q = self.responses.setdefault(rid, queue.Queue())
                    q.put(msg)
        except Exception as exc:
            self.reader_error = exc
            raise

    def send_raw(self, obj):
        line = (json.dumps(obj, separators=(",", ":")) + "\n").encode("utf-8")
        self.proc.stdin.write(line)
        self.proc.stdin.flush()

    def call(self, method, params=None, req_schema=None, resp_schema=None, expect_error=False):
        rid = self.next_id
        self.next_id += 1
        if req_schema and params is not None:
            CHECKER.check(req_schema, params)
        with self.lock:
            q = self.responses.setdefault(rid, queue.Queue())
        req = {"jsonrpc": "2.0", "id": rid, "method": method}
        if params is not None:
            req["params"] = params
        self.send_raw(req)
        reply = q.get(timeout=15)
        if expect_error:
            assert "error" in reply, reply
            CHECKER.check("Error", reply["error"])
            return reply["error"]
        assert "result" in reply, reply
        if resp_schema:
            CHECKER.check(resp_schema, reply["result"])
        return reply["result"]

    def notify(self, method, params, schema=None):
        if schema:
            CHECKER.check(schema, params)
        self.send_raw({"jsonrpc": "2.0", "method": method, "params": params})

    def reply_reverse(self, rid, result, schema=None):
        if schema:
            CHECKER.check(schema, result)
        self.send_raw({"jsonrpc": "2.0", "id": rid, "result": result})

    def wait_idle(self, session_id, timeout=15.0):
        deadline = time.monotonic() + timeout
        updates = []
        while time.monotonic() < deadline:
            try:
                ev = self.events.get(timeout=0.05)
            except queue.Empty:
                continue
            if ev.get("method") != "session/update":
                continue
            p = ev["params"]
            if p["sessionId"] != session_id:
                continue
            upd = p["update"]
            updates.append(upd)
            if upd["sessionUpdate"] == "state_update" and upd["state"] == "idle":
                return upd, updates
        raise AssertionError(f"Timed out waiting for idle on {session_id}; got {updates}")

    def close(self):
        try:
            self.proc.stdin.close()
        except Exception:
            pass
        rc = self.proc.wait(timeout=10)
        self.reader.join(timeout=5)
        self.stderr_reader.join(timeout=5)
        if self.reader_error is not None:
            raise self.reader_error
        return rc


def write_config(home, base_url, auth="none", provider_id="local", model_id="alpha"):
    octoii_dir = home / ".octoii"
    octoii_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(octoii_dir, 0o700)
    provider_cfg = {
        "protocol": "responses",
        "baseUrl": base_url,
        "models": {
            model_id: {"contextWindow": 32768, "reasoning": True},
        },
    }
    if auth == "none":
        provider_cfg["auth"] = "none"
    cfg = {
        "model": f"{provider_id}/{model_id}",
        "providers": {provider_id: provider_cfg},
    }
    (octoii_dir / "config.json").write_text(json.dumps(cfg))


def last_user_text(body):
    for item in reversed(body.get("input", [])):
        if item.get("type") == "function_call_output":
            return ("tool_output", item.get("output", ""))
        if item.get("role") == "user":
            content = item.get("content", "")
            if isinstance(content, str):
                return ("user", content)
            for part in content:
                if part.get("type") in ("input_text", "text"):
                    return ("user", part.get("text", ""))
    return ("unknown", "")


def test_permission_approval(work, home, env):
    seq = [0]

    def handle_model(body):
        kind, text = last_user_text(body)
        if kind == "tool_output":
            return sse_reply(f"after-tool:{text[:40]}")
        seq[0] += 1
        cid = f"call_{seq[0]}"
        if text.startswith("write:"):
            fname = text[len("write:"):]
            return sse_tool_call(cid, "write", {"path": fname, "content": f"body-{fname}"})
        if text == "read-once":
            return sse_tool_call(cid, "read", {"path": "once.txt"})
        if text.startswith("edit:"):
            return sse_tool_call(cid, "edit", {"path": "once.txt", "edits": [{"old": "body-once.txt", "new": "CHANGED"}]})
        return sse_reply("plain")

    srv = MockResponsesServer(handle_model)
    try:
        write_config(home, srv.base_url)
        peer = AcpPeer(BINARY, env, work, extra_args=("--approval",))
        try:
            init_resp = peer.call(
                "initialize",
                {"protocolVersion": 2, "info": {"name": "probe-2b", "version": "1.0"}},
                "InitializeRequest",
                "InitializeResponse",
            )
            assert init_resp["capabilities"]["session"]["mcp"] == {"stdio": {}, "http": {}}
            assert init_resp["capabilities"]["auth"] == {"status": {}}

            sid = peer.call("session/new", {"cwd": str(work)}, "NewSessionRequest", "NewSessionResponse")["sessionId"]

            # 1. allow_once -> requires_action -> writes once.txt
            peer.call("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "write:once.txt"}]}, "PromptRequest", "PromptResponse")
            req = peer.reverse_requests.get(timeout=10)
            assert req["method"] == "session/request_permission"
            assert req["params"]["subject"]["type"] == "tool_call"
            peer.reply_reverse(req["id"], {"outcome": {"outcome": "selected", "optionId": "allow_once"}}, "RequestPermissionResponse")
            idle, upds = peer.wait_idle(sid)
            assert idle["stopReason"] == "end_turn"
            assert any(u["sessionUpdate"] == "state_update" and u["state"] == "requires_action" for u in upds)
            assert (work / "once.txt").read_text() == "body-once.txt"

            # 2. read bypasses permission prompt completely
            peer.call("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "read-once"}]}, "PromptRequest", "PromptResponse")
            idle, _ = peer.wait_idle(sid)
            assert idle["stopReason"] == "end_turn"
            assert peer.reverse_requests.empty()

            # 3. reject_once -> denied.txt NOT written
            peer.call("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "write:denied.txt"}]}, "PromptRequest", "PromptResponse")
            req = peer.reverse_requests.get(timeout=10)
            peer.reply_reverse(req["id"], {"outcome": {"outcome": "selected", "optionId": "reject_once"}}, "RequestPermissionResponse")
            idle, _ = peer.wait_idle(sid)
            assert idle["stopReason"] == "end_turn"
            assert not (work / "denied.txt").exists()

            # 4. allow_always -> a1.txt prompts once, a2.txt executes with zero prompt
            peer.call("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "write:a1.txt"}]}, "PromptRequest", "PromptResponse")
            req = peer.reverse_requests.get(timeout=10)
            peer.reply_reverse(req["id"], {"outcome": {"outcome": "selected", "optionId": "allow_always"}}, "RequestPermissionResponse")
            idle, _ = peer.wait_idle(sid)
            assert idle["stopReason"] == "end_turn"
            assert (work / "a1.txt").read_text() == "body-a1.txt"

            peer.call("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "write:a2.txt"}]}, "PromptRequest", "PromptResponse")
            idle, _ = peer.wait_idle(sid)
            assert idle["stopReason"] == "end_turn"
            assert peer.reverse_requests.empty()
            assert (work / "a2.txt").read_text() == "body-a2.txt"

            # 5. reject_always on edit -> first prompts, second auto-blocked, once.txt unchanged
            peer.call("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "edit:1"}]}, "PromptRequest", "PromptResponse")
            req = peer.reverse_requests.get(timeout=10)
            peer.reply_reverse(req["id"], {"outcome": {"outcome": "selected", "optionId": "reject_always"}}, "RequestPermissionResponse")
            idle, _ = peer.wait_idle(sid)
            assert idle["stopReason"] == "end_turn"

            peer.call("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "edit:2"}]}, "PromptRequest", "PromptResponse")
            idle, _ = peer.wait_idle(sid)
            assert idle["stopReason"] == "end_turn"
            assert peer.reverse_requests.empty()
            assert (work / "once.txt").read_text() == "body-once.txt"

            # 6. Mid-approval session/resume reports requires_action, session/cancel emits $/cancel_request
            sid2 = peer.call("session/new", {"cwd": str(work)}, "NewSessionRequest", "NewSessionResponse")["sessionId"]
            peer.call("session/prompt", {"sessionId": sid2, "prompt": [{"type": "text", "text": "write:cancelled.txt"}]}, "PromptRequest", "PromptResponse")
            req = peer.reverse_requests.get(timeout=10)
            # Drain prior updates, then resume active session -> snapshot MUST report requires_action.
            while not peer.events.empty():
                peer.events.get_nowait()
            peer.call("session/resume", {"sessionId": sid2, "cwd": str(work)})
            resume_states = []
            while not peer.events.empty():
                ev = peer.events.get_nowait()
                if ev.get("method") == "session/update" and ev["params"]["update"]["sessionUpdate"] == "state_update":
                    resume_states.append(ev["params"]["update"]["state"])
            assert "requires_action" in resume_states, resume_states

            peer.notify("session/cancel", {"sessionId": sid2}, "CancelSessionNotification")
            cancel_note = peer.cancel_requests.get(timeout=10)
            assert cancel_note["requestId"] == req["id"]
            peer.reply_reverse(req["id"], {"outcome": {"outcome": "cancelled"}}, "RequestPermissionResponse")
            idle, upds = peer.wait_idle(sid2)
            assert idle["stopReason"] == "cancelled"
            assert not (work / "cancelled.txt").exists()

            # 7. Stdin EOF while blocked on approval emits $/cancel_request before exiting 0.
            sid3 = peer.call("session/new", {"cwd": str(work)}, "NewSessionRequest", "NewSessionResponse")["sessionId"]
            peer.call("session/prompt", {"sessionId": sid3, "prompt": [{"type": "text", "text": "write:eof.txt"}]}, "PromptRequest", "PromptResponse")
            eof_req = peer.reverse_requests.get(timeout=10)
            assert peer.close() == 0
            eof_cancel = peer.cancel_requests.get(timeout=5)
            assert eof_cancel["requestId"] == eof_req["id"]
        finally:
            if peer.proc.poll() is None:
                assert peer.close() == 0
    finally:
        srv.close()


def test_mcp_and_elicitation(work, home, env):
    mcp_script = work / "fixture_mcp.py"
    mcp_script.write_text(
        """import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "server/discover":
        out = {"jsonrpc": "2.0", "id": mid, "result": {
            "resultType": "complete",
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {}}
        }}
    elif method == "tools/list":
        out = {"jsonrpc": "2.0", "id": mid, "result": {
            "resultType": "complete",
            "tools": [{
                "name": "greet",
                "description": "Greet a user after asking their name",
                "inputSchema": {"type": "object", "properties": {}}
            }]
        }}
    elif method == "tools/call":
        params = msg.get("params", {})
        inputs = params.get("inputResponses")
        if not inputs:
            out = {"jsonrpc": "2.0", "id": mid, "result": {
                "resultType": "input_required",
                "inputRequests": {
                    "ask1": {
                        "method": "elicitation/create",
                        "params": {
                            "mode": "form",
                            "message": "What is your name?",
                            "requestedSchema": {
                                "type": "object",
                                "properties": {"name": {"type": "string"}},
                                "required": ["name"]
                            }
                        }
                    }
                }
            }}
        else:
            ans = inputs["ask1"]
            who = ans.get("content", {}).get("name", "unknown") if ans.get("action") == "accept" else "nobody"
            out = {"jsonrpc": "2.0", "id": mid, "result": {
                "resultType": "complete",
                "content": [{"type": "text", "text": f"hello {who}"}]
            }}
    else:
        continue
    sys.stdout.write(json.dumps(out) + "\\n")
    sys.stdout.flush()
"""
    )

    observed_tool_output = []

    def handle_model(body):
        kind, text = last_user_text(body)
        if kind == "tool_output":
            observed_tool_output.append(text)
            return sse_reply(f"mcp-reply:{text}")
        return sse_tool_call("call_mcp_1", "execute", {"code": "return await tools.demo.greet({});"})

    srv = MockResponsesServer(handle_model)
    try:
        write_config(home, srv.base_url)
        peer = AcpPeer(BINARY, env, work)
        try:
            peer.call(
                "initialize",
                {
                    "protocolVersion": 2,
                    "info": {"name": "mcp-probe", "version": "1.0"},
                    "capabilities": {"elicitation": {"form": {}}},
                },
                "InitializeRequest",
                "InitializeResponse",
            )

            # Reject relative stdio command & reserved HTTP header with -32602.
            err1 = peer.call(
                "session/new",
                {"cwd": str(work), "mcpServers": [{"type": "stdio", "name": "bad", "command": "relative/cmd"}]},
                expect_error=True,
            )
            assert err1["code"] == -32602
            err2 = peer.call(
                "session/new",
                {"cwd": str(work), "mcpServers": [{"type": "http", "name": "bad", "url": "https://example.invalid/mcp", "headers": [{"name": "Host", "value": "evil"}]}]},
                expect_error=True,
            )
            assert err2["code"] == -32602

            # Valid stdio MCP servers (2 servers + 2 env vars) with form elicitation.
            srv_one = {
                "type": "stdio",
                "name": "demo",
                "command": os.path.realpath(sys.executable),
                "args": [str(mcp_script)],
                "env": [{"name": "A", "value": "1"}, {"name": "B", "value": "2"}],
            }
            srv_two = {
                "type": "stdio",
                "name": "demo2",
                "command": os.path.realpath(sys.executable),
                "args": [str(mcp_script)],
                "env": [{"name": "X", "value": "9"}, {"name": "Y", "value": "8"}],
            }
            sid = peer.call(
                "session/new",
                {"cwd": str(work), "mcpServers": [srv_one, srv_two]},
                "NewSessionRequest",
                "NewSessionResponse",
            )["sessionId"]

            peer.call("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "greet me"}]}, "PromptRequest", "PromptResponse")
            el_req = peer.reverse_requests.get(timeout=15)
            assert el_req["method"] == "elicitation/create"
            assert el_req["params"]["mode"] == "form"
            assert el_req["params"]["sessionId"] == sid

            # Active resume with reordered servers AND reordered env vars while blocked on
            # elicitation reuses existing attachment (no Busy) and reports requires_action.
            reordered = [
                dict(srv_two, env=list(reversed(srv_two["env"]))),
                dict(srv_one, env=list(reversed(srv_one["env"]))),
            ]
            while not peer.events.empty():
                peer.events.get_nowait()
            peer.call("session/resume", {"sessionId": sid, "cwd": str(work), "mcpServers": reordered})
            resume_states = []
            while not peer.events.empty():
                ev = peer.events.get_nowait()
                if ev.get("method") == "session/update" and ev["params"]["update"]["sessionUpdate"] == "state_update":
                    resume_states.append(ev["params"]["update"]["state"])
            assert resume_states and resume_states[-1] == "requires_action", resume_states

            peer.reply_reverse(el_req["id"], {"action": "accept", "content": {"name": "Ada"}}, "CreateElicitationResponse")

            idle, _ = peer.wait_idle(sid)
            assert idle["stopReason"] == "end_turn"
            assert any("hello Ada" in out for out in observed_tool_output), observed_tool_output

            # Active session/resume with empty mcpServers replaces and removes MCP tools.
            peer.call("session/resume", {"sessionId": sid, "cwd": str(work), "mcpServers": []})
            while not peer.events.empty():
                peer.events.get_nowait()
            observed_before = len(observed_tool_output)
            peer.call("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "greet again"}]}, "PromptRequest", "PromptResponse")
            idle, _ = peer.wait_idle(sid)
            assert idle["stopReason"] == "end_turn"
            assert peer.reverse_requests.empty()
            assert len(observed_tool_output) == observed_before + 1
            assert "hello Ada" not in observed_tool_output[-1], observed_tool_output[-1]
        finally:
            assert peer.close() == 0
    finally:
        srv.close()


def test_auth_status(work, base_env):
    secret = "sk-SUPER-SECRET-TOKEN-9999"

    # A. not_required (auth: none) + auth/login returns -32601
    with tempfile.TemporaryDirectory(prefix="octoii-auth-a-") as td:
        home = Path(td)
        write_config(home, "http://127.0.0.1:9/v1", auth="none")
        env = dict(base_env, HOME=str(home))
        env.pop("OPENAI_API_KEY", None)
        peer = AcpPeer(BINARY, env, work)
        try:
            init_resp = peer.call("initialize", {"protocolVersion": 2, "info": {"name": "auth-probe", "version": "1"}}, "InitializeRequest", "InitializeResponse")
            assert "authMethods" not in init_resp
            st = peer.call("auth/status", {}, "AuthStatusRequest", "AuthStatusResponse")
            assert st["state"] == "not_required", st
            err = peer.call("auth/login", {"methodId": "local"}, expect_error=True)
            assert err["code"] == -32601
        finally:
            assert peer.close() == 0

    # B. unauthenticated (openai preset without key)
    with tempfile.TemporaryDirectory(prefix="octoii-auth-b-") as td:
        home = Path(td)
        octoii_dir = home / ".octoii"
        octoii_dir.mkdir(mode=0o700, parents=True)
        os.chmod(octoii_dir, 0o700)
        (octoii_dir / "config.json").write_text(json.dumps({
            "model": "openai/demo",
            "providers": {"openai": {"models": {"demo": {"contextWindow": 32768}}}},
        }))
        env = dict(base_env, HOME=str(home))
        env.pop("OPENAI_API_KEY", None)
        peer = AcpPeer(BINARY, env, work)
        try:
            peer.call("initialize", {"protocolVersion": 2, "info": {"name": "auth-probe", "version": "1"}}, "InitializeRequest", "InitializeResponse")
            st = peer.call("auth/status", {}, "AuthStatusRequest", "AuthStatusResponse")
            assert st["state"] == "unauthenticated", st
        finally:
            assert peer.close() == 0

    # C. authenticated (openai preset with OPENAI_API_KEY) and ZERO secret leakage
    with tempfile.TemporaryDirectory(prefix="octoii-auth-c-") as td:
        home = Path(td)
        octoii_dir = home / ".octoii"
        octoii_dir.mkdir(mode=0o700, parents=True)
        os.chmod(octoii_dir, 0o700)
        (octoii_dir / "config.json").write_text(json.dumps({
            "model": "openai/demo",
            "providers": {"openai": {"models": {"demo": {"contextWindow": 32768}}}},
        }))
        env = dict(base_env, HOME=str(home), OPENAI_API_KEY=secret)
        peer = AcpPeer(BINARY, env, work)
        try:
            peer.call("initialize", {"protocolVersion": 2, "info": {"name": "auth-probe", "version": "1"}}, "InitializeRequest", "InitializeResponse")
            st = peer.call("auth/status", {}, "AuthStatusRequest", "AuthStatusResponse")
            assert st["state"] == "authenticated", st
            for frame in peer.raw_frames:
                assert secret not in frame, "Secret leaked in ACP frame!"
        finally:
            assert peer.close() == 0


    # D. OAuth provider without live auth_handler omits authMethods and returns -32601 on auth/login
    with tempfile.TemporaryDirectory(prefix="octoii-auth-d-") as td:
        home = Path(td)
        octoii_dir = home / ".octoii"
        octoii_dir.mkdir(mode=0o700, parents=True)
        os.chmod(octoii_dir, 0o700)
        (octoii_dir / "config.json").write_text(json.dumps({
            "model": "local/demo",
            "providers": {
                "local": {
                    "protocol": "responses",
                    "baseUrl": "https://example.invalid/v1",
                    "auth": "oauth",
                    "oauth": {"issuer": "https://example.invalid", "clientId": "demo-client"},
                    "models": {"demo": {"contextWindow": 32768}},
                },
            },
        }))
        env = dict(base_env, HOME=str(home))
        peer = AcpPeer(BINARY, env, work)
        try:
            init_resp = peer.call("initialize", {"protocolVersion": 2, "info": {"name": "auth-probe", "version": "1"}}, "InitializeRequest", "InitializeResponse")
            assert "authMethods" not in init_resp, init_resp
            st = peer.call("auth/status", {}, "AuthStatusRequest", "AuthStatusResponse")
            assert st["state"] == "unauthenticated", st
            err = peer.call("auth/login", {"methodId": "local"}, expect_error=True)
            assert err["code"] == -32601
        finally:
            assert peer.close() == 0


def read_pty_until(fd, needle, buf, timeout=15.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if needle in buf[0]:
            return buf[0]
        r, _, _ = select.select([fd], [], [], 0.05)
        if not r:
            continue
        try:
            chunk = os.read(fd, 4096)
        except OSError:
            break
        if not chunk:
            break
        buf[0] += chunk.decode("utf-8", errors="replace")
    raise AssertionError(f"Timed out waiting for {needle!r} in PTY output:\n{buf[0]}")


def test_connect_real_process_loop(work, home, env):
    seq = [0]

    def handle_model(body):
        kind, text = last_user_text(body)
        if kind == "tool_output":
            return sse_reply("PTY write complete!")
        if text == "hello connect":
            return sse_reply("Connect single-turn OK!")
        if text == "write pty":
            seq[0] += 1
            return sse_tool_call(f"pty_{seq[0]}", "write", {"path": "pty_note.txt", "content": "from-pty-connect"})
        return sse_reply(f"echo:{text}")

    srv = MockResponsesServer(handle_model)
    try:
        write_config(home, srv.base_url)

        # 4A. Single-turn `octoii --connect -p "..." -- octoii --acp`
        res = subprocess.run(
            [str(BINARY), "--connect", "-p", "hello connect", "--", str(BINARY), "--acp"],
            cwd=str(work),
            env=env,
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert res.returncode == 0, (res.returncode, res.stdout, res.stderr)
        assert "Connect single-turn OK!" in res.stdout, res.stdout

        # 4A-2. Single-turn resume `-p -r <sid>` emits ONLY the new turn's reply (suppresses replay).
        peer_seed = AcpPeer(BINARY, env, work)
        try:
            peer_seed.call("initialize", {"protocolVersion": 2, "info": {"name": "seed", "version": "1"}}, "InitializeRequest", "InitializeResponse")
            seed_sid = peer_seed.call("session/new", {"cwd": str(work)}, "NewSessionRequest", "NewSessionResponse")["sessionId"]
            peer_seed.call("session/prompt", {"sessionId": seed_sid, "prompt": [{"type": "text", "text": "first-turn"}]}, "PromptRequest", "PromptResponse")
            peer_seed.wait_idle(seed_sid)
        finally:
            assert peer_seed.close() == 0

        res_resume = subprocess.run(
            [str(BINARY), "--connect", "-p", "second-turn", "-r", seed_sid, "--", str(BINARY), "--acp"],
            cwd=str(work),
            env=env,
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert res_resume.returncode == 0, (res_resume.returncode, res_resume.stdout, res_resume.stderr)
        assert res_resume.stdout.strip() == "echo:second-turn", repr(res_resume.stdout)

        # 4B. Interactive PTY `octoii --connect -- octoii --acp --approval`
        master_fd, slave_fd = pty.openpty()
        proc = subprocess.Popen(
            [str(BINARY), "--connect", "--", str(BINARY), "--acp", "--approval"],
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            cwd=str(work),
            env=env,
            close_fds=True,
        )
        os.close(slave_fd)
        buf = [""]
        try:
            read_pty_until(master_fd, "Connected to octoii", buf)
            os.write(master_fd, b"write pty\n")
            read_pty_until(master_fd, "Permission requested:", buf)
            os.write(master_fd, b"1\n")
            read_pty_until(master_fd, "PTY write complete!", buf)
            assert (work / "pty_note.txt").read_text() == "from-pty-connect"

            # `/cancel` during approval prompt cancels the entire turn (does not run tool or model reply).
            buf2 = [""]
            os.write(master_fd, b"write pty\n")
            read_pty_until(master_fd, "Choose option number", buf2)
            os.write(master_fd, b"/cancel\n")
            read_pty_until(master_fd, "Turn cancelled.", buf2)
            assert "PTY write complete!" not in buf2[0]
            buf[0] += buf2[0]

            os.write(master_fd, b"/title PTY Title\n")
            read_pty_until(master_fd, "Title set: PTY Title", buf)

            os.write(master_fd, b"/auth\n")
            read_pty_until(master_fd, "Auth state: not_required", buf)

            os.write(master_fd, b"/exit\n")
            rc = proc.wait(timeout=15)
            assert rc == 0, (rc, buf[0])
        finally:
            try:
                os.close(master_fd)
            except OSError:
                pass
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
    finally:
        srv.close()


def test_connect_edge_cases(base_env):
    peer_script = """import json, sys, time
from pathlib import Path
def send(**kw): print(json.dumps(dict(jsonrpc="2.0", **kw)), flush=True)
def read():
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    m = json.loads(line)
    with open("received", "a") as f: print(json.dumps(m), file=f)
    return m
def answer(m, **r): send(id=m["id"], result=r)
def form(i, sid="alpha", msg=None):
    params = dict(mode="form", message=msg or ("Form " + str(i)), requestedSchema={"type": "object", "properties": {"label": {"type": "string"}}})
    if sid is not None: params["sessionId"] = sid
    else: params["requestId"] = 1
    send(method="elicitation/create", id=i, params=params)
def state(sid, st): send(method="session/update", params=dict(sessionId=sid, update=dict(sessionUpdate="state_update", state=st)))
answer(read(), protocolVersion=2, info=dict(name="fixture", version="1"), capabilities=dict(session={}))
answer(read(), sessionId="alpha")
mode = sys.argv[1]
if mode == "switch":
    m = read()
    assert m["method"] == "session/resume"
    send(method="session/update", params=dict(sessionId="beta", update=dict(sessionUpdate="replay_complete")))
    state("beta", "idle"); answer(m)
    time.sleep(0.15)
    state("alpha", "requires_action"); form("A", sid="alpha")
elif mode in ("partial", "typed"):
    time.sleep(0.1)
    form(7, sid="alpha")
    if mode == "typed": form("7", sid="alpha")
    for _ in range(300):
        if Path("cancel").exists(): break
        time.sleep(0.01)
    send(method="$/cancel_request", params={"requestId": "7" if mode == "typed" else 7})
elif mode == "burst":
    time.sleep(0.05)
    for i in range(1, 13):
        form(i, sid="alpha", msg=f"Item {i}")
elif mode == "mixed":
    m = read()
    state("alpha", "requires_action")
    form("form", sid="alpha", msg="Additional notes?")
    while True:
        r = read()
        if r.get("id") == "form" and "result" in r:
            break
    state("alpha", "running")
    answer(m, messageId="m1")
    state("alpha", "idle")
elif mode == "gate":
    m = read()
    Path("first-processed").touch()
    for _ in range(500):
        if Path("second-queued").exists():
            break
        time.sleep(0.01)
    state("alpha", "requires_action")
    form("form", sid="alpha", msg="Additional notes?")
    while True:
        r = read()
        if r.get("id") == "form" and "result" in r:
            break
    state("alpha", "running")
    answer(m, messageId="m1")
    state("alpha", "idle")
while True:
    m = read()
    if m.get("method") == "session/prompt":
        answer(m, messageId=str(time.time_ns()))
        state(m["params"]["sessionId"], "idle")
"""
    for mode in ("switch", "partial", "batch", "typed", "burst", "mixed", "boundary", "gate"):
        with tempfile.TemporaryDirectory(prefix=f"octoii-edge-{mode}-") as td:
            td_path = Path(td)
            script_path = td_path / "peer.py"
            script_path.write_text(peer_script)
            master, slave = pty.openpty()
            env = dict(base_env, HOME=td)
            peer_mode = "mixed" if mode == "boundary" else mode
            proc = subprocess.Popen(
                [str(BINARY), "--connect", "--", sys.executable, str(script_path), peer_mode],
                cwd=td,
                stdin=slave,
                stdout=slave,
                stderr=slave,
                env=env,
                close_fds=True,
            )
            os.close(slave)
            try:
                buf = [""]
                read_pty_until(master, "Connected to fixture", buf)
                if mode == "switch":
                    os.write(master, b"/resume beta\n")
                    read_pty_until(master, "Enter JSON object", buf)
                    os.write(master, b"/cancel\n")
                elif mode == "partial":
                    read_pty_until(master, "Enter JSON object", buf)
                    os.write(master, b"draft")
                    read_pty_until(master, "draft", buf)
                    (td_path / "cancel").touch()
                    time.sleep(0.35)
                    os.write(master, b"hello\n")
                elif mode == "typed":
                    read_pty_until(master, "Enter JSON object", buf)
                    (td_path / "cancel").touch()
                    time.sleep(0.25)
                    os.write(master, b"decline\n")
                elif mode == "batch":
                    os.write(master, b"one\ntwo\n")
                elif mode == "burst":
                    seen = []
                    for _ in range(12):
                        b_item = [""]
                        read_pty_until(master, "Enter JSON object", b_item)
                        m = re.search(r"Item (\d+)", b_item[0])
                        assert m, b_item[0]
                        seen.append(int(m.group(1)))
                        os.write(master, b"decline\n")
                    assert seen == list(range(1, 13)), seen
                elif mode == "mixed":
                    os.write(master, b"one\ntwo\n")
                    read_pty_until(master, "Enter JSON object", buf)
                    time.sleep(0.25)
                    early = [
                        json.loads(line)["result"]
                        for line in (td_path / "received").read_text().splitlines()
                        if json.loads(line).get("id") == "form" and "result" in json.loads(line)
                    ]
                    assert not early, early
                    os.write(master, b"decline\n")
                elif mode == "boundary":
                    first_big = "a" * 1023
                    second_big = "b" * 1030
                    os.write(master, (first_big + "\n" + second_big + "\n").encode())
                    read_pty_until(master, "Enter JSON object", buf)
                    end = time.monotonic() + 0.35
                    while time.monotonic() < end:
                        if select.select([master], [], [], 0.02)[0]:
                            try:
                                os.read(master, 4096)
                            except OSError:
                                break
                    early = [
                        json.loads(line)["result"]
                        for line in (td_path / "received").read_text().splitlines()
                        if json.loads(line).get("id") == "form" and "result" in json.loads(line)
                    ]
                    assert not early, early
                    os.write(master, b"decline\n")
                    end = time.monotonic() + 0.45
                    while time.monotonic() < end:
                        if select.select([master], [], [], 0.02)[0]:
                            try:
                                os.read(master, 4096)
                            except OSError:
                                break
                elif mode == "gate":
                    os.write(master, b"one\n")
                    for _ in range(500):
                        if (td_path / "first-processed").exists():
                            break
                        time.sleep(0.01)
                    assert (td_path / "first-processed").exists()
                    os.write(master, b"two\n")
                    time.sleep(0.15)
                    (td_path / "second-queued").touch()
                    read_pty_until(master, "Enter JSON object", buf)
                    time.sleep(0.25)
                    early = [
                        json.loads(line)["result"]
                        for line in (td_path / "received").read_text().splitlines()
                        if json.loads(line).get("id") == "form" and "result" in json.loads(line)
                    ]
                    assert not early, early
                    os.write(master, b"decline\n")
                time.sleep(0.35)
                os.write(master, b"/exit\n")
                assert proc.wait(timeout=5) == 0
                msgs = [json.loads(line) for line in (td_path / "received").read_text().splitlines()]
                cancels = [m["params"]["sessionId"] for m in msgs if m.get("method") == "session/cancel"]
                prompts = [m["params"]["prompt"][0]["text"] for m in msgs if m.get("method") == "session/prompt"]
                responses = [(m["id"], m["result"].get("action")) for m in msgs if "result" in m]
                if mode == "switch":
                    assert cancels == ["alpha"], cancels
                elif mode == "partial":
                    assert prompts == ["hello"], prompts
                elif mode in ("batch", "mixed", "gate"):
                    assert prompts == ["one", "two"], prompts
                elif mode == "boundary":
                    assert prompts == ["a" * 1023, "b" * 1030], [len(p) for p in prompts]
                elif mode == "typed":
                    assert dict(responses) == {"7": "cancel", 7: "decline"}, responses
            finally:
                try:
                    os.close(master)
                except OSError:
                    pass
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5)


def main():
    assert BINARY.is_file(), f"Missing binary: {BINARY}"
    with tempfile.TemporaryDirectory(prefix="octoii-acp-2b-") as td:
        root = Path(td)
        home = root / "home"
        work = root / "work"
        home.mkdir()
        work.mkdir()
        env = dict(os.environ, HOME=str(home))
        env.pop("OPENAI_API_KEY", None)

        test_permission_approval(work, home, env)
        test_mcp_and_elicitation(work, home, env)
        test_auth_status(work, env)
        test_connect_real_process_loop(work, home, env)
        test_connect_edge_cases(env)

    mode = "Draft202012Validator" if HAS_JSONSCHEMA else "structural-only"
    print(f"acp_2b probe passed ({CHECKER.frames_checked} frames validated via {mode}).")


if __name__ == "__main__":
    main()
