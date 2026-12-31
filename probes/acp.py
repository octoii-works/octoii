"""End-to-end ACP v2 stdio probe against the built `octoii --acp` binary.

Exercises initialize/version-gating, session lifecycle, config options, title
persistence, non-blocking prompt, built-in tools, idempotency, active-turn
steering & config updates, cancellation, resume/replay, list, and delete
against a local loopback HTTP Responses server (zero external network traffic),
and validates every wire frame against packages/acp/schemas/acp-v2.schema.json.
"""
import base64
import http.server
import json
import os
from pathlib import Path
import queue
import re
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
RFC3339_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z$")


class SchemaChecker:
    """Validates every outbound/inbound ACP v2 payload against official $defs."""

    def __init__(self):
        self.validators = {}
        if HAS_JSONSCHEMA:
            for name in (
                "InitializeRequest", "InitializeResponse", "Error",
                "NewSessionRequest", "NewSessionResponse",
                "ResumeSessionRequest", "ResumeSessionResponse",
                "ListSessionsRequest", "ListSessionsResponse",
                "CloseSessionRequest", "CloseSessionResponse",
                "DeleteSessionRequest", "DeleteSessionResponse",
                "SessionOptionsRequest", "SessionOptionsResponse",
                "SetSessionConfigOptionRequest", "SetSessionConfigOptionResponse",
                "SetSessionTitleRequest", "SetSessionTitleResponse",
                "PromptRequest", "PromptResponse",
                "CancelSessionNotification", "CancelToolCallRequest", "CancelToolCallResponse",
                "UpdateSessionNotification",
            ):
                doc = {"$schema": SCHEMA.get("$schema", "https://json-schema.org/draft/2020-12/schema"),
                       "$defs": DEFS, "$ref": f"#/$defs/{name}"}
                self.validators[name] = Draft202012Validator(doc)

    def _match_type(self, value, expected):
        if isinstance(expected, list):
            return any(self._match_type(value, t) for t in expected)
        if expected == "null":
            return value is None
        if expected == "boolean":
            return isinstance(value, bool)
        if expected == "integer":
            return isinstance(value, int) and not isinstance(value, bool)
        if expected == "number":
            return isinstance(value, (int, float)) and not isinstance(value, bool)
        if expected == "string":
            return isinstance(value, str)
        if expected == "array":
            return isinstance(value, list)
        if expected == "object":
            return isinstance(value, dict)
        return True

    def _validate_node(self, value, node, path="$"):
        if "$ref" in node:
            ref = node["$ref"]
            assert ref.startswith("#/$defs/"), ref
            self._validate_node(value, DEFS[ref.split("/")[-1]], path)
        if "type" in node and not self._match_type(value, node["type"]):
            raise AssertionError(f"{path}: expected type {node['type']}, got {type(value).__name__} ({value!r})")
        if "const" in node and value != node["const"]:
            raise AssertionError(f"{path}: expected const {node['const']!r}, got {value!r}")
        if "enum" in node and value not in node["enum"]:
            raise AssertionError(f"{path}: expected enum {node['enum']!r}, got {value!r}")
        if "allOf" in node:
            for sub in node["allOf"]:
                self._validate_node(value, sub, path)
        if "anyOf" in node:
            errs = []
            for sub in node["anyOf"]:
                try:
                    self._validate_node(value, sub, path)
                    errs = None
                    break
                except AssertionError as e:
                    errs.append(str(e))
            if errs is not None:
                raise AssertionError(f"{path}: failed all anyOf branches: {errs[:3]}")
        if "oneOf" in node:
            matches = 0
            errs = []
            for sub in node["oneOf"]:
                try:
                    self._validate_node(value, sub, path)
                    matches += 1
                except AssertionError as e:
                    errs.append(str(e))
            if matches != 1:
                raise AssertionError(f"{path}: expected exactly 1 oneOf match, got {matches}: {errs[:3]}")
        if "not" in node:
            matched = True
            try:
                self._validate_node(value, node["not"], path)
            except AssertionError:
                matched = False
            if matched:
                raise AssertionError(f"{path}: matched forbidden `not` schema")
        if "if" in node and "then" in node:
            cond = True
            try:
                self._validate_node(value, node["if"], path)
            except AssertionError:
                cond = False
            if cond:
                self._validate_node(value, node["then"], path)
        if isinstance(value, dict):
            for req in node.get("required", []):
                if req not in value:
                    raise AssertionError(f"{path}: missing required key {req!r} in {list(value.keys())}")
            props = node.get("properties", {})
            for k, v in value.items():
                if k in props:
                    self._validate_node(v, props[k], f"{path}.{k}")
                elif node.get("additionalProperties") is False:
                    raise AssertionError(f"{path}: unexpected additional property {k!r}")
        elif isinstance(value, list) and "items" in node:
            for i, elem in enumerate(value):
                self._validate_node(elem, node["items"], f"{path}[{i}]")

    def check(self, def_name, payload):
        if def_name in self.validators:
            self.validators[def_name].validate(payload)
        else:
            self._validate_node(payload, DEFS[def_name], def_name)
        # Always perform core structural checks even when jsonschema is absent.
        assert isinstance(payload, dict), (def_name, payload)
        if def_name == "InitializeResponse":
            assert payload["protocolVersion"] == 2
            assert isinstance(payload["info"]["name"], str) and isinstance(payload["info"]["version"], str)
            caps = payload.get("capabilities", {})
            sess = caps.get("session", {})
            assert sess.get("prompt", {}).get("image") == {}
            assert sess.get("delete") == {} and sess.get("options") == {} and sess.get("title") == {}
            for unadvertised in ("additionalDirectories", "systemPrompt"):
                assert unadvertised not in sess, (unadvertised, sess)
            assert sess.get("mcp") == {"stdio": {}, "http": {}}, sess
            assert caps.get("auth") == {"status": {}}, caps
        elif def_name == "Error":
            assert isinstance(payload["code"], int) and isinstance(payload["message"], str)
            if payload["code"] == -32022:
                assert isinstance(payload.get("data", {}).get("requested"), int)
                assert payload["data"]["supported"] == [2]
        elif def_name == "UpdateSessionNotification":
            assert isinstance(payload["sessionId"], str)
            upd = payload["update"]
            tag = upd["sessionUpdate"]
            if tag == "state_update":
                assert upd["state"] in ("running", "idle", "requires_action", "unknown")
                if upd["state"] == "idle" and "stopReason" in upd and upd["stopReason"] is not None:
                    assert upd["stopReason"] in ("end_turn", "max_tokens", "max_turn_requests", "refusal", "cancelled", "error")
                    if upd["stopReason"] == "error":
                        assert isinstance(upd.get("error", {}).get("code"), int)
            elif tag == "tool_call_update":
                assert isinstance(upd["toolCallId"], str)
            elif tag == "session_info_update":
                if upd.get("updatedAt") is not None:
                    assert RFC3339_RE.match(upd["updatedAt"]), upd
        elif def_name == "ListSessionsResponse":
            for s in payload["sessions"]:
                assert isinstance(s["sessionId"], str) and isinstance(s["cwd"], str)
                if s.get("updatedAt") is not None:
                    assert RFC3339_RE.match(s["updatedAt"]), s


CHECKER = SchemaChecker()


class Paused:
    def __init__(self, reply):
        self.reply = reply
        self.started = threading.Event()
        self.release = threading.Event()


def sse_reply(text):
    msg = {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}
    events = [
        {"type": "response.output_item.added", "output_index": 0,
         "item": {"type": "message", "role": "assistant", "content": []}},
        {"type": "response.content_part.added", "output_index": 0, "content_index": 0,
         "part": {"type": "output_text", "text": ""}},
        {"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": text[:4]},
        {"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": text[4:]},
        {"type": "response.output_item.done", "output_index": 0, "item": msg},
        {"type": "response.completed", "response": {"status": "completed", "output": [msg],
                                                    "usage": {"input_tokens": 18, "output_tokens": 7}}},
    ]
    return "".join(f"data: {json.dumps(e)}\n\n" for e in events).encode()


def tool_call_reply(call_id, name, arguments):
    item = {"type": "function_call", "call_id": call_id, "name": name, "arguments": json.dumps(arguments)}
    events = [
        {"type": "response.output_item.added", "output_index": 0, "item": item},
        {"type": "response.output_item.done", "output_index": 0, "item": item},
        {"type": "response.completed", "response": {"status": "completed", "output": [item],
                                                    "usage": {"input_tokens": 12, "output_tokens": 6}}},
    ]
    return "".join(f"data: {json.dumps(e)}\n\n" for e in events).encode()


class MockModelServer:
    def __init__(self):
        self.answers = []
        self.requests = []
        self.lock = threading.Lock()
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length))
                with parent.lock:
                    parent.requests.append(body)
                    item = parent.answers.pop(0) if parent.answers else sse_reply("ok")
                if isinstance(item, Paused):
                    item.started.set()
                    item.release.wait(10)
                    payload = item.reply
                else:
                    payload = item
                try:
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                except BrokenPipeError:
                    pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_port
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


class AcpSessionClient:
    def __init__(self, proc):
        self.proc = proc
        self.next_id = 1
        self.messages = queue.Queue()
        self.notifications = []
        self.reader = threading.Thread(target=self._read_loop, daemon=True)
        self.reader.start()

    def _read_loop(self):
        for raw in self.proc.stdout:
            line = raw.decode("utf-8")
            assert line.endswith("\n"), f"Non-LF frame: {line!r}"
            msg = json.loads(line)
            assert msg.get("jsonrpc") == "2.0", msg
            if "method" in msg and "id" not in msg:
                if msg["method"] == "session/update":
                    CHECKER.check("UpdateSessionNotification", msg["params"])
                self.notifications.append(msg)
            self.messages.put(msg)

    def send(self, obj):
        raw = json.dumps(obj, separators=(",", ":")) + "\n"
        self.proc.stdin.write(raw.encode("utf-8"))
        self.proc.stdin.flush()

    def request(self, method, params=None, req_def=None, resp_def=None):
        rid = self.next_id
        self.next_id += 1
        if req_def and params is not None:
            CHECKER.check(req_def, params)
        frame = {"jsonrpc": "2.0", "id": rid, "method": method}
        if params is not None:
            frame["params"] = params
        self.send(frame)
        seen_before_resp = []
        deadline = time.monotonic() + 15.0
        while True:
            remaining = max(0.05, deadline - time.monotonic())
            msg = self.messages.get(timeout=remaining)
            if "id" in msg and msg["id"] == rid:
                if "error" in msg:
                    CHECKER.check("Error", msg["error"])
                    return {"error": msg["error"], "updates": seen_before_resp}
                if resp_def:
                    CHECKER.check(resp_def, msg["result"])
                return {"result": msg["result"], "updates": seen_before_resp}
            if msg.get("method") == "session/update":
                seen_before_resp.append(msg["params"]["update"])

    def notify(self, method, params=None, req_def=None):
        if req_def and params is not None:
            CHECKER.check(req_def, params)
        frame = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            frame["params"] = params
        self.send(frame)

    def wait_idle(self, session_id, timeout=15.0):
        collected = []
        deadline = time.monotonic() + timeout
        while True:
            remaining = max(0.05, deadline - time.monotonic())
            msg = self.messages.get(timeout=remaining)
            if msg.get("method") == "session/update" and msg["params"]["sessionId"] == session_id:
                upd = msg["params"]["update"]
                collected.append(upd)
                if upd["sessionUpdate"] == "state_update" and upd["state"] == "idle":
                    return upd, collected


def main():
    model_server = MockModelServer()
    try:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            work = home / "workspace"
            work.mkdir()
            octoii_dir = home / ".octoii"
            octoii_dir.mkdir(mode=0o700)
            (octoii_dir / "config.json").write_text(json.dumps({
                "model": "local/alpha",
                "providers": {
                    "local": {
                        "protocol": "responses",
                        "baseUrl": f"http://127.0.0.1:{model_server.port}/v1",
                        "auth": "none",
                        "models": {
                            "alpha": {"contextWindow": 32768, "input": ["text", "image"], "reasoning": True},
                            "beta": {"contextWindow": 65536, "input": ["text", "image"], "reasoning": True},
                            "plain": {"contextWindow": 32768, "input": ["text", "image"], "reasoning": False},
                            "chat": {"contextWindow": 32768, "tools": False},
                        },
                    }
                },
            }))

            proc = subprocess.Popen(
                [str(BINARY), "--acp"],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                cwd=str(work),
                env={"HOME": str(home), "PATH": os.environ.get("PATH", "/usr/bin:/bin")},
            )
            client = AcpSessionClient(proc)

            # 1. Pre-initialize rejection (-32600)
            pre = client.request("session/new", {"cwd": str(work)})
            assert pre["error"]["code"] == -32600, pre

            # 2. Protocol version != 2 rejection (-32022 + required data)
            bad_ver = client.request("initialize", {
                "protocolVersion": 1,
                "info": {"name": "acp-probe", "version": "1.0.0"},
            })
            assert bad_ver["error"]["code"] == -32022, bad_ver
            assert bad_ver["error"]["data"] == {"requested": 1, "supported": [2]}, bad_ver

            # 3. Valid initialize (v2)
            init = client.request("initialize", {
                "protocolVersion": 2,
                "info": {"name": "acp-probe", "version": "1.0.0"},
            }, req_def="InitializeRequest", resp_def="InitializeResponse")
            assert init["result"]["protocolVersion"] == 2

            # 4. session/list rejects relative cwd; session/new validates cwd & configOptions
            rel_list = client.request("session/list", {"cwd": "relative/dir"})
            assert rel_list["error"]["code"] == -32602, rel_list

            bad_cwd = client.request("session/new", {"cwd": "relative/path"})
            assert bad_cwd["error"]["code"] == -32602, bad_cwd

            dup_cfg = client.request("session/new", {
                "cwd": str(work),
                "configOptions": [
                    {"configId": "model", "type": "id", "value": "local/beta"},
                    {"configId": "model", "type": "id", "value": "local/beta"},
                ],
            })
            assert dup_cfg["error"]["code"] == -32602, dup_cfg

            created = client.request("session/new", {
                "cwd": str(work),
                "configOptions": [
                    {"configId": "future_option", "type": "id", "value": "ignored"},
                    {"configId": "model", "type": "id", "value": "local/alpha"},
                ],
            }, req_def="NewSessionRequest", resp_def="NewSessionResponse")
            sid = created["result"]["sessionId"]
            assert len(sid) == 32
            assert created["result"]["configOptions"][0]["currentValue"] == "local/alpha"

            # 5. session/options & session/set_config_option (filters tools-incompatible models for existing sessions)
            opts = client.request("session/options", {"cwd": str(work), "sessionId": sid},
                                  req_def="SessionOptionsRequest", resp_def="SessionOptionsResponse")
            assert {o["configId"] for o in opts["result"]["configOptions"]} == {"model", "thought_level"}
            assert all(o["value"] != "local/chat" for o in opts["result"]["configOptions"][0]["options"])

            bad_cfg_id = client.request("session/set_config_option", {
                "sessionId": sid, "configId": "nope", "type": "id", "value": "x",
            })
            assert bad_cfg_id["error"]["code"] == -32602, bad_cfg_id
            bad_cfg_val = client.request("session/set_config_option", {
                "sessionId": sid, "configId": "model", "type": "id", "value": "local/missing",
            })
            assert bad_cfg_val["error"]["code"] == -32602, bad_cfg_val

            switched = client.request("session/set_config_option", {
                "sessionId": sid, "configId": "model", "type": "id", "value": "local/beta",
            }, req_def="SetSessionConfigOptionRequest", resp_def="SetSessionConfigOptionResponse")
            assert switched["result"]["configOptions"][0]["currentValue"] == "local/beta"

            # 6. session/set_title (reject control char, accept valid title)
            bad_title = client.request("session/set_title", {"sessionId": sid, "title": "bad\nline"})
            assert bad_title["error"]["code"] == -32602, bad_title
            titled = client.request("session/set_title", {"sessionId": sid, "title": "ACP E2E Session"},
                                    req_def="SetSessionTitleRequest", resp_def="SetSessionTitleResponse")
            assert titled["result"]["title"] == "ACP E2E Session"

            # 7. Non-blocking session/prompt with built-in write + read tools & idempotency
            model_server.answers.extend([
                tool_call_reply("c1", "write", {"path": "note.txt", "content": "hello from acp"}),
                tool_call_reply("c2", "read", {"path": "note.txt"}),
                sse_reply("Saved and verified note.txt."),
            ])
            prompt1 = client.request("session/prompt", {
                "sessionId": sid,
                "prompt": [{"type": "text", "text": "Write and read note.txt"}],
                "idempotencyKey": "idem-key-1",
            }, req_def="PromptRequest", resp_def="PromptResponse")
            first_mid = prompt1["result"]["messageId"]

            idle, updates = client.wait_idle(sid)
            assert idle["stopReason"] == "end_turn", (idle, updates)
            assert (work / "note.txt").read_text() == "hello from acp"
            tags = [u["sessionUpdate"] for u in updates]
            assert "state_update" in tags and "tool_call_update" in tags and "agent_message_chunk" in tags and "agent_message" in tags, tags
            assert model_server.requests[-1]["model"] == "beta"

            # 256-character idempotencyKey rejected with -32602.
            long_key = client.request("session/prompt", {
                "sessionId": sid,
                "prompt": [{"type": "text", "text": "too long key"}],
                "idempotencyKey": "x" * 256,
            })
            assert long_key["error"]["code"] == -32602, long_key

            # Idempotent retry returns exact same messageId; conflicting content returns -32602.
            dup = client.request("session/prompt", {
                "sessionId": sid,
                "prompt": [{"type": "text", "text": "Write and read note.txt"}],
                "idempotencyKey": "idem-key-1",
            }, req_def="PromptRequest", resp_def="PromptResponse")
            assert dup["result"]["messageId"] == first_mid
            conflict = client.request("session/prompt", {
                "sessionId": sid,
                "prompt": [{"type": "text", "text": "Conflicting text"}],
                "idempotencyKey": "idem-key-1",
            })
            assert conflict["error"]["code"] == -32602, conflict

            # 8. Active-turn steering, active-turn config option, tool_call/cancel rejection, and cancellation
            held = Paused(sse_reply("should be cancelled"))
            model_server.answers.append(held)
            client.request("session/prompt", {
                "sessionId": sid,
                "prompt": [{"type": "text", "text": "Start a long turn"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            assert held.started.wait(5), "Model request never started"

            # tool_call/cancel is rejected with -32602 without cancelling the active turn.
            bad_tc_cancel = client.request("tool_call/cancel", {"sessionId": sid, "toolCallId": "bogus"},
                                           req_def="CancelToolCallRequest")
            assert bad_tc_cancel["error"]["code"] == -32602, bad_tc_cancel

            # Config change while running must be accepted.
            live_cfg = client.request("session/set_config_option", {
                "sessionId": sid, "configId": "thought_level", "type": "id", "value": "high",
            }, req_def="SetSessionConfigOptionRequest", resp_def="SetSessionConfigOptionResponse")
            assert live_cfg["result"]["configOptions"][1]["currentValue"] == "high"

            # Steering prompt while running returns immediately with a messageId.
            steer = client.request("session/prompt", {
                "sessionId": sid,
                "prompt": [{"type": "text", "text": "Steered instruction"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            assert steer["result"]["messageId"] != first_mid

            # session/cancel notification -> release hold -> must end idle with stopReason=cancelled.
            client.notify("session/cancel", {"sessionId": sid}, req_def="CancelSessionNotification")
            held.release.set()
            cancelled_idle, _ = client.wait_idle(sid)
            assert cancelled_idle["stopReason"] == "cancelled", cancelled_idle

            # 9. session/close, session/list, session/resume (full & incremental replayFrom)
            client.request("session/close", {"sessionId": sid},
                           req_def="CloseSessionRequest", resp_def="CloseSessionResponse")

            listed = client.request("session/list", {"cwd": str(work)},
                                    req_def="ListSessionsRequest", resp_def="ListSessionsResponse")
            assert len(listed["result"]["sessions"]) == 1
            assert listed["result"]["sessions"][0]["sessionId"] == sid
            assert listed["result"]["sessions"][0]["title"] == "ACP E2E Session"

            # Full replay from start: updates -> replay_complete -> state_update -> response.
            resumed_full = client.request("session/resume", {
                "sessionId": sid, "cwd": str(work), "replayFrom": {"type": "start"},
            }, req_def="ResumeSessionRequest", resp_def="ResumeSessionResponse")
            full_tags = [u["sessionUpdate"] for u in resumed_full["updates"]]
            assert "user_message" in full_tags and "agent_message" in full_tags and "tool_call_update" in full_tags, full_tags
            assert full_tags[-2:] == ["replay_complete", "state_update"], full_tags
            assert resumed_full["updates"][-1]["state"] == "idle"

            # Incremental replay from first_mid is inclusive: cursor entry itself MUST be present.
            client.request("session/close", {"sessionId": sid})
            resumed_inc = client.request("session/resume", {
                "sessionId": sid, "cwd": str(work),
                "replayFrom": {"type": "_message", "messageId": first_mid},
            }, req_def="ResumeSessionRequest", resp_def="ResumeSessionResponse")
            inc_tags = [u["sessionUpdate"] for u in resumed_inc["updates"]]
            assert inc_tags[-2:] == ["replay_complete", "state_update"], inc_tags
            replayed_user_ids = [u.get("messageId") for u in resumed_inc["updates"] if u["sessionUpdate"] == "user_message"]
            assert first_mid in replayed_user_ids, (first_mid, replayed_user_ids)

            # Invalid replayFrom cursor rejected with -32602.
            client.request("session/close", {"sessionId": sid})
            bad_cursor = client.request("session/resume", {
                "sessionId": sid, "cwd": str(work), "replayFrom": {"type": "unsupported_cursor"},
            })
            assert bad_cursor["error"]["code"] == -32602, bad_cursor

            # Image prompt reaches the model with real PNG attachment via ImageResolver.
            img_png = (ROOT / "packages/core/src/codec/fixtures/red.png").read_bytes()
            sid_img = client.request("session/new", {"cwd": str(work)},
                                     req_def="NewSessionRequest", resp_def="NewSessionResponse")["result"]["sessionId"]
            req_before_img = len(model_server.requests)
            model_server.answers.append(sse_reply("Saw red image."))
            img_resp = client.request("session/prompt", {
                "sessionId": sid_img,
                "prompt": [
                    {"type": "text", "text": "What color?"},
                    {"type": "image", "mimeType": "image/png", "data": base64.b64encode(img_png).decode()},
                ],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            assert img_resp["result"]["messageId"]
            img_idle, _ = client.wait_idle(sid_img)
            assert img_idle["stopReason"] == "end_turn", img_idle
            assert len(model_server.requests) == req_before_img + 1
            client.request("session/delete", {"sessionId": sid_img},
                           req_def="DeleteSessionRequest", resp_def="DeleteSessionResponse")

            # Unpublished new -> set_title -> close discards cleanly with zero residue; resume returns -32002.
            early_sid = client.request("session/new", {"cwd": str(work)},
                                       req_def="NewSessionRequest", resp_def="NewSessionResponse")["result"]["sessionId"]
            client.request("session/set_title", {"sessionId": early_sid, "title": "Early"},
                           req_def="SetSessionTitleRequest", resp_def="SetSessionTitleResponse")
            client.request("session/close", {"sessionId": early_sid},
                           req_def="CloseSessionRequest", resp_def="CloseSessionResponse")
            early_resume = client.request("session/resume", {"sessionId": early_sid, "cwd": str(work)},
                                          req_def="ResumeSessionRequest")
            assert early_resume["error"]["code"] == -32002, early_resume

            # Initial configOptions ignores unusable/unknown items, persists valid selections,
            # separates inherited defaults from explicit overrides, enforces supportsReasoning(),
            # and evaluates initial configOptions sequentially ("at that point").
            persisted_new = client.request("session/new", {
                "cwd": str(work),
                "configOptions": [
                    {"configId": "model", "type": "id", "value": "local/beta"},
                    {"configId": "thought_level", "type": "id", "value": "high"},
                    {"configId": "future_flag", "type": "boolean", "value": True},
                ],
            }, req_def="NewSessionRequest", resp_def="NewSessionResponse")
            psid = persisted_new["result"]["sessionId"]
            assert persisted_new["result"]["configOptions"][0]["currentValue"] == "local/beta"
            assert persisted_new["result"]["configOptions"][1]["currentValue"] == "high"
            model_server.answers.append(sse_reply("Persisted config ok."))
            client.request("session/prompt", {
                "sessionId": psid,
                "prompt": [{"type": "text", "text": "check persisted config"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            p_idle, _ = client.wait_idle(psid)
            assert p_idle["stopReason"] == "end_turn", p_idle
            assert model_server.requests[-1]["model"] == "beta"
            assert model_server.requests[-1].get("reasoning") == {"effort": "high"}, model_server.requests[-1]

            # Clearing thought_level back to default must immediately omit reasoning on the next request.
            cleared = client.request("session/set_config_option", {
                "sessionId": psid, "configId": "thought_level", "type": "id", "value": "default",
            }, req_def="SetSessionConfigOptionRequest", resp_def="SetSessionConfigOptionResponse")
            assert cleared["result"]["configOptions"][1]["currentValue"] == "default"
            model_server.answers.append(sse_reply("Cleared reasoning ok."))
            client.request("session/prompt", {
                "sessionId": psid,
                "prompt": [{"type": "text", "text": "check cleared reasoning"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            c_idle, _ = client.wait_idle(psid)
            assert c_idle["stopReason"] == "end_turn", c_idle
            assert model_server.requests[-1]["model"] == "beta"
            assert model_server.requests[-1].get("reasoning") is None, model_server.requests[-1]

            client.request("session/close", {"sessionId": psid},
                           req_def="CloseSessionRequest", resp_def="CloseSessionResponse")

            # Closed persisted session supports session/options and session/set_title.
            closed_opts = client.request("session/options", {"cwd": str(work), "sessionId": psid},
                                         req_def="SessionOptionsRequest", resp_def="SessionOptionsResponse")
            assert closed_opts["result"]["configOptions"][0]["currentValue"] == "local/beta", closed_opts
            assert closed_opts["result"]["configOptions"][1]["currentValue"] == "default", closed_opts
            assert all(o["value"] != "local/chat" for o in closed_opts["result"]["configOptions"][0]["options"])
            closed_title = client.request("session/set_title", {"sessionId": psid, "title": "Closed Renamed"},
                                          req_def="SetSessionTitleRequest", resp_def="SetSessionTitleResponse")
            assert closed_title["result"]["title"] == "Closed Renamed"

            p_resumed = client.request("session/resume", {
                "sessionId": psid, "cwd": str(work),
                "configOptions": [{"configId": "future_opt", "type": "id", "value": "ignored"}],
            }, req_def="ResumeSessionRequest", resp_def="ResumeSessionResponse")
            assert p_resumed["result"]["configOptions"][0]["currentValue"] == "local/beta", p_resumed
            assert p_resumed["result"]["configOptions"][1]["currentValue"] == "default", p_resumed
            client.request("session/delete", {"sessionId": psid},
                           req_def="DeleteSessionRequest", resp_def="DeleteSessionResponse")

            # Non-reasoning model: advertises only "default", rejects "high" (-32602),
            # evaluates [high, beta] vs [beta, high] sequentially, and auto-clears "high" on switch to plain.
            plain_new = client.request("session/new", {
                "cwd": str(work),
                "configOptions": [{"configId": "model", "type": "id", "value": "local/plain"}],
            }, req_def="NewSessionRequest", resp_def="NewSessionResponse")
            plain_sid = plain_new["result"]["sessionId"]
            assert [o["value"] for o in plain_new["result"]["configOptions"][1]["options"]] == ["default"]
            bad_plain_level = client.request("session/set_config_option", {
                "sessionId": plain_sid, "configId": "thought_level", "type": "id", "value": "high",
            })
            assert bad_plain_level["error"]["code"] == -32602, bad_plain_level
            model_server.answers.append(sse_reply("Plain still works."))
            client.request("session/prompt", {
                "sessionId": plain_sid, "prompt": [{"type": "text", "text": "plain check"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            pl_idle, _ = client.wait_idle(plain_sid)
            assert pl_idle["stopReason"] == "end_turn", pl_idle
            assert model_server.requests[-1]["model"] == "plain"
            assert model_server.requests[-1].get("reasoning") is None

            # Sequential evaluation: [high, beta] on plain ignores high -> (beta, default).
            seq1 = client.request("session/resume", {
                "sessionId": plain_sid, "cwd": str(work),
                "configOptions": [
                    {"configId": "thought_level", "type": "id", "value": "high"},
                    {"configId": "model", "type": "id", "value": "local/beta"},
                ],
            }, req_def="ResumeSessionRequest", resp_def="ResumeSessionResponse")
            assert seq1["result"]["configOptions"][0]["currentValue"] == "local/beta"
            assert seq1["result"]["configOptions"][1]["currentValue"] == "default"
            client.request("session/delete", {"sessionId": plain_sid},
                           req_def="DeleteSessionRequest", resp_def="DeleteSessionResponse")

            # Sequential evaluation: [beta, high] on plain applies both -> (beta, high), then switch to plain clears high.
            plain2_sid = client.request("session/new", {
                "cwd": str(work),
                "configOptions": [{"configId": "model", "type": "id", "value": "local/plain"}],
            }, req_def="NewSessionRequest", resp_def="NewSessionResponse")["result"]["sessionId"]
            seq2 = client.request("session/resume", {
                "sessionId": plain2_sid, "cwd": str(work),
                "configOptions": [
                    {"configId": "model", "type": "id", "value": "local/beta"},
                    {"configId": "thought_level", "type": "id", "value": "high"},
                ],
            }, req_def="ResumeSessionRequest", resp_def="ResumeSessionResponse")
            assert seq2["result"]["configOptions"][0]["currentValue"] == "local/beta"
            assert seq2["result"]["configOptions"][1]["currentValue"] == "high"
            to_plain = client.request("session/set_config_option", {
                "sessionId": plain2_sid, "configId": "model", "type": "id", "value": "local/plain",
            }, req_def="SetSessionConfigOptionRequest", resp_def="SetSessionConfigOptionResponse")
            assert to_plain["result"]["configOptions"][0]["currentValue"] == "local/plain"
            assert to_plain["result"]["configOptions"][1]["currentValue"] == "default"
            model_server.answers.append(sse_reply("Switched to plain ok."))
            client.request("session/prompt", {
                "sessionId": plain2_sid, "prompt": [{"type": "text", "text": "plain after switch"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            sw_idle, _ = client.wait_idle(plain2_sid)
            assert sw_idle["stopReason"] == "end_turn", sw_idle
            assert model_server.requests[-1]["model"] == "plain"
            assert model_server.requests[-1].get("reasoning") is None
            client.request("session/delete", {"sessionId": plain2_sid},
                           req_def="DeleteSessionRequest", resp_def="DeleteSessionResponse")

            # 10. session/delete removes session from disk and list.
            client.request("session/delete", {"sessionId": sid},
                           req_def="DeleteSessionRequest", resp_def="DeleteSessionResponse")
            after_del = client.request("session/list", {"cwd": str(work)},
                                       req_def="ListSessionsRequest", resp_def="ListSessionsResponse")
            assert after_del["result"]["sessions"] == []

            # Clean EOF shutdown with exit code 0.
            proc.stdin.close()
            rc = proc.wait(timeout=10)
            stderr_out = proc.stderr.read().decode("utf-8", errors="replace")
            assert rc == 0, f"octoii --acp exited with {rc}: {stderr_out}"

            # 11. Config defaults boundary checks:
            # (a) Root reasoning="low" must allow selecting/switching to non-reasoning plain
            #     while keeping inherited "low" on reasoning-capable models after clearing override.
            cfg_path = home / ".octoii" / "config.json"
            acp_env = {"HOME": str(home), "PATH": os.environ.get("PATH", "/usr/bin:/bin")}
            config_with_low = json.loads(cfg_path.read_text())
            config_with_low["reasoning"] = "low"
            cfg_path.write_text(json.dumps(config_with_low))
            proc_low = subprocess.Popen(
                [str(BINARY), "--acp"],
                cwd=str(work), env=acp_env,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            client_low = AcpSessionClient(proc_low)
            client_low.request("initialize", {
                "protocolVersion": 2, "info": {"name": "acp-probe", "version": "1.0.0"},
            }, req_def="InitializeRequest", resp_def="InitializeResponse")
            low_beta = client_low.request("session/new", {
                "cwd": str(work),
                "configOptions": [
                    {"configId": "model", "type": "id", "value": "local/beta"},
                    {"configId": "thought_level", "type": "id", "value": "high"},
                ],
            }, req_def="NewSessionRequest", resp_def="NewSessionResponse")
            low_sid = low_beta["result"]["sessionId"]
            model_server.answers.append(sse_reply("High over low."))
            client_low.request("session/prompt", {
                "sessionId": low_sid, "prompt": [{"type": "text", "text": "high"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            assert client_low.wait_idle(low_sid)[0]["stopReason"] == "end_turn"
            assert model_server.requests[-1].get("reasoning") == {"effort": "high"}
            cleared_low = client_low.request("session/set_config_option", {
                "sessionId": low_sid, "configId": "thought_level", "type": "id", "value": "default",
            }, req_def="SetSessionConfigOptionRequest", resp_def="SetSessionConfigOptionResponse")
            assert cleared_low["result"]["configOptions"][1]["currentValue"] == "default"
            model_server.answers.append(sse_reply("Inherited low."))
            client_low.request("session/prompt", {
                "sessionId": low_sid, "prompt": [{"type": "text", "text": "inherited"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            assert client_low.wait_idle(low_sid)[0]["stopReason"] == "end_turn"
            assert model_server.requests[-1].get("reasoning") == {"effort": "low"}
            sw_plain = client_low.request("session/set_config_option", {
                "sessionId": low_sid, "configId": "model", "type": "id", "value": "local/plain",
            }, req_def="SetSessionConfigOptionRequest", resp_def="SetSessionConfigOptionResponse")
            assert sw_plain["result"]["configOptions"][0]["currentValue"] == "local/plain"
            assert sw_plain["result"]["configOptions"][1]["currentValue"] == "default"
            assert [o["value"] for o in sw_plain["result"]["configOptions"][1]["options"]] == ["default"]
            model_server.answers.append(sse_reply("Plain under root low."))
            client_low.request("session/prompt", {
                "sessionId": low_sid, "prompt": [{"type": "text", "text": "plain under low"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            assert client_low.wait_idle(low_sid)[0]["stopReason"] == "end_turn"
            assert model_server.requests[-1]["model"] == "plain"
            assert model_server.requests[-1].get("reasoning") is None
            init_plain = client_low.request("session/new", {
                "cwd": str(work),
                "configOptions": [{"configId": "model", "type": "id", "value": "local/plain"}],
            }, req_def="NewSessionRequest", resp_def="NewSessionResponse")
            assert init_plain["result"]["configOptions"][0]["currentValue"] == "local/plain"
            assert init_plain["result"]["configOptions"][1]["currentValue"] == "default"
            assert [o["value"] for o in init_plain["result"]["configOptions"][1]["options"]] == ["default"]
            proc_low.stdin.close()
            assert proc_low.wait(timeout=10) == 0

            # (b) No root default `model` in config.json: session/new with explicit model succeeds.
            config_no_model = json.loads(cfg_path.read_text())
            config_no_model.pop("model", None)
            config_no_model.pop("reasoning", None)
            cfg_path.write_text(json.dumps(config_no_model))
            proc_nom = subprocess.Popen(
                [str(BINARY), "--acp"],
                cwd=str(work), env=acp_env,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            client_nom = AcpSessionClient(proc_nom)
            client_nom.request("initialize", {
                "protocolVersion": 2, "info": {"name": "acp-probe", "version": "1.0.0"},
            }, req_def="InitializeRequest", resp_def="InitializeResponse")
            nom_new = client_nom.request("session/new", {
                "cwd": str(work),
                "configOptions": [
                    {"configId": "model", "type": "id", "value": "local/beta"},
                    {"configId": "thought_level", "type": "id", "value": "high"},
                ],
            }, req_def="NewSessionRequest", resp_def="NewSessionResponse")
            nom_sid = nom_new["result"]["sessionId"]
            assert nom_new["result"]["configOptions"][0]["currentValue"] == "local/beta"
            assert nom_new["result"]["configOptions"][1]["currentValue"] == "high"
            model_server.answers.append(sse_reply("Explicit model without root default."))
            client_nom.request("session/prompt", {
                "sessionId": nom_sid, "prompt": [{"type": "text", "text": "no root model"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            assert client_nom.wait_idle(nom_sid)[0]["stopReason"] == "end_turn"
            assert model_server.requests[-1]["model"] == "beta"
            assert model_server.requests[-1].get("reasoning") == {"effort": "high"}
            proc_nom.stdin.close()
            assert proc_nom.wait(timeout=10) == 0

            # 12. Interrupted crash recovery with configOptions AND capability downgrade on restart.
            config_rec = json.loads(cfg_path.read_text())
            config_rec["model"] = "local/alpha"
            cfg_path.write_text(json.dumps(config_rec))

            proc_crash1 = subprocess.Popen(
                [str(BINARY), "--acp"],
                cwd=str(work), env=acp_env,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            c_crash1 = AcpSessionClient(proc_crash1)
            c_crash1.request("initialize", {
                "protocolVersion": 2, "info": {"name": "acp-probe", "version": "1.0.0"},
            }, req_def="InitializeRequest", resp_def="InitializeResponse")
            crash_sid = c_crash1.request("session/new", {"cwd": str(work)},
                                         req_def="NewSessionRequest", resp_def="NewSessionResponse")["result"]["sessionId"]
            crash_hold = Paused(sse_reply("interrupted"))
            model_server.answers.append(crash_hold)
            c_crash1.request("session/prompt", {
                "sessionId": crash_sid, "prompt": [{"type": "text", "text": "crash me"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            assert crash_hold.started.wait(5)
            proc_crash1.kill()
            proc_crash1.wait(timeout=5)
            crash_hold.release.set()

            req_before_rec = len(model_server.requests)
            proc_rec = subprocess.Popen(
                [str(BINARY), "--acp"],
                cwd=str(work), env=acp_env,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            c_rec = AcpSessionClient(proc_rec)
            c_rec.request("initialize", {
                "protocolVersion": 2, "info": {"name": "acp-probe", "version": "1.0.0"},
            }, req_def="InitializeRequest", resp_def="InitializeResponse")
            model_server.answers.append(sse_reply("recovered alpha"))
            rec_resp = c_rec.request("session/resume", {
                "sessionId": crash_sid,
                "cwd": str(work),
                "replayFrom": {"type": "start"},
                "configOptions": [
                    {"configId": "model", "type": "id", "value": "local/beta"},
                    {"configId": "thought_level", "type": "id", "value": "high"},
                ],
            }, req_def="ResumeSessionRequest", resp_def="ResumeSessionResponse")
            assert rec_resp["result"]["configOptions"][0]["currentValue"] == "local/beta"
            assert rec_resp["result"]["configOptions"][1]["currentValue"] == "high"
            rec_tags = [u["sessionUpdate"] for u in rec_resp["updates"]]
            assert rec_tags[-2:] == ["replay_complete", "state_update"], rec_tags
            assert c_rec.wait_idle(crash_sid)[0]["stopReason"] == "end_turn"
            assert model_server.requests[req_before_rec]["model"] == "alpha"
            assert model_server.requests[req_before_rec].get("reasoning") is None
            model_server.answers.append(sse_reply("next beta high"))
            c_rec.request("session/prompt", {
                "sessionId": crash_sid, "prompt": [{"type": "text", "text": "after recovery"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            assert c_rec.wait_idle(crash_sid)[0]["stopReason"] == "end_turn"
            assert model_server.requests[-1]["model"] == "beta"
            assert model_server.requests[-1].get("reasoning") == {"effort": "high"}
            proc_rec.stdin.close()
            assert proc_rec.wait(timeout=10) == 0

            # Interrupted turn with saved (beta, high), then downgrade beta.reasoning = False before restart.
            proc_dg1 = subprocess.Popen(
                [str(BINARY), "--acp"],
                cwd=str(work), env=acp_env,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            c_dg1 = AcpSessionClient(proc_dg1)
            c_dg1.request("initialize", {
                "protocolVersion": 2, "info": {"name": "acp-probe", "version": "1.0.0"},
            }, req_def="InitializeRequest", resp_def="InitializeResponse")
            dg_sid = c_dg1.request("session/new", {"cwd": str(work)},
                                   req_def="NewSessionRequest", resp_def="NewSessionResponse")["result"]["sessionId"]
            dg_hold = Paused(sse_reply("old"))
            model_server.answers.append(dg_hold)
            c_dg1.request("session/prompt", {
                "sessionId": dg_sid, "prompt": [{"type": "text", "text": "downgrade me"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            assert dg_hold.started.wait(5)
            c_dg1.request("session/resume", {
                "sessionId": dg_sid,
                "cwd": str(work),
                "configOptions": [
                    {"configId": "model", "type": "id", "value": "local/beta"},
                    {"configId": "thought_level", "type": "id", "value": "high"},
                ],
            }, req_def="ResumeSessionRequest", resp_def="ResumeSessionResponse")
            proc_dg1.kill()
            proc_dg1.wait(timeout=5)
            dg_hold.release.set()

            config_dg = json.loads(cfg_path.read_text())
            config_dg["providers"]["local"]["models"]["beta"]["reasoning"] = False
            cfg_path.write_text(json.dumps(config_dg))

            req_before_dg = len(model_server.requests)
            proc_dg2 = subprocess.Popen(
                [str(BINARY), "--acp"],
                cwd=str(work), env=acp_env,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            c_dg2 = AcpSessionClient(proc_dg2)
            c_dg2.request("initialize", {
                "protocolVersion": 2, "info": {"name": "acp-probe", "version": "1.0.0"},
            }, req_def="InitializeRequest", resp_def="InitializeResponse")
            model_server.answers.append(sse_reply("recovered alpha after downgrade"))
            dg_res = c_dg2.request("session/resume", {"sessionId": dg_sid, "cwd": str(work)},
                                   req_def="ResumeSessionRequest", resp_def="ResumeSessionResponse")
            assert dg_res["result"]["configOptions"][0]["currentValue"] == "local/beta"
            assert dg_res["result"]["configOptions"][1]["currentValue"] == "default"
            assert c_dg2.wait_idle(dg_sid)[0]["stopReason"] == "end_turn"
            assert model_server.requests[req_before_dg]["model"] == "alpha"
            model_server.answers.append(sse_reply("beta without reasoning"))
            c_dg2.request("session/prompt", {
                "sessionId": dg_sid, "prompt": [{"type": "text", "text": "post downgrade"}],
            }, req_def="PromptRequest", resp_def="PromptResponse")
            assert c_dg2.wait_idle(dg_sid)[0]["stopReason"] == "end_turn"
            assert model_server.requests[-1]["model"] == "beta"
            assert model_server.requests[-1].get("reasoning") is None
            proc_dg2.stdin.close()
            assert proc_dg2.wait(timeout=10) == 0

            mode = "Draft202012Validator + structural" if HAS_JSONSCHEMA else "structural"
            print(f"ACP PASS ({mode}): initialize(-32022/-32600/v2), new/options/config/title, "
                  "non-blocking prompt+tools+idempotency, active steering+config+cancel, "
                  "close/list/resume(start+_message+replay_complete+state_update), delete, clean EOF")
    finally:
        model_server.close()


if __name__ == "__main__":
    main()
