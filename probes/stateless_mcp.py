"""Offline 2026 MCP fixture for the CLI probe. No actual browser navigation."""
import base64
import json
import os
import pty
import select
import subprocess
import sys
import time
from pathlib import Path

VERSION = "2026-07-28"
STATE = " opaque-state-42 /+= "
LABEL = "private-form-value"
URL = "https://example.invalid/path?code=private-url-value"
URI = "fixture://résumé"


def encoded(value):
    return "=?base64?" + base64.b64encode(value.encode()).decode() + "?="


LOG_DATA = "private-mcp-log-text"


def log(level):
    return {"jsonrpc": "2.0", "method": "notifications/message",
            "params": {"level": level, "logger": "private-logger", "data": {"secret": LOG_DATA}}}


def form(message):
    return {"method": "elicitation/create", "params": {
        "message": message,
        "requestedSchema": {"type": "object", "properties": {"label": {"type": "string"}}, "required": ["label"]},
    }}


class Fixture:
    def __init__(self, scenario="normal"):
        self.scenario = scenario
        self.methods = []
        self.ids = []
        self.calls = []
        self.completed = 0
        self.interactive = False
        self.lists = 0

    def reply(self, request, headers=None):
        method = request["method"]
        self.methods.append(method)
        assert request["jsonrpc"] == "2.0" and request["id"] not in self.ids
        self.ids.append(request["id"])
        params = request["params"].copy()
        meta = params.pop("_meta")
        assert meta["io.modelcontextprotocol/protocolVersion"] == VERSION
        assert meta["io.modelcontextprotocol/clientInfo"]["name"] == "octoii"
        caps = meta["io.modelcontextprotocol/clientCapabilities"]
        if method == "server/discover":
            self.interactive = "elicitation" in caps
        assert ("elicitation" in caps) == self.interactive
        has_roots = "roots" in caps
        if has_roots:
            assert caps["roots"] == {}
            if method in ("tools/call", "resources/read"):
                assert meta["io.modelcontextprotocol/logLevel"] == "warning"
            else:
                assert "io.modelcontextprotocol/logLevel" not in meta
        else:
            assert "io.modelcontextprotocol/logLevel" not in meta
        if headers is not None:
            assert headers["Mcp-Method"] == method
            assert headers["MCP-Protocol-Version"] == VERSION
            assert "Mcp-Session-Id" not in headers
            if method == "tools/call":
                assert headers["Mcp-Name"] == "pick"
                assert headers["Mcp-Param-Region"] == encoded(" a ")
                assert headers["Mcp-Param-Count"] == "17"
                assert "Mcp-Param-Extra" not in headers
            elif method == "resources/read":
                assert headers["Mcp-Name"] == encoded(URI)
            else:
                assert "Mcp-Name" not in headers
        result = {"resultType": "complete"}
        if method == "server/discover":
            assert len(self.ids) == 1
            if self.scenario == "unsupported":
                return {"jsonrpc": "2.0", "id": request["id"], "error": {
                    "code": -32022, "message": "Unsupported protocol version",
                    "data": {"supported": ["2099-01-01"], "requested": VERSION}}}
            result.update(supportedVersions=[VERSION], capabilities={
                "tools": {"listChanged": self.scenario == "normal"}, "resources": {}, "logging": {}})
        elif method == "subscriptions/listen":
            assert params == {"notifications": {"toolsListChanged": True}}
            sid = request["id"]
            meta = {"io.modelcontextprotocol/subscriptionId": sid}
            return [
                log("emergency"),
                {"jsonrpc": "2.0", "method": "notifications/subscriptions/acknowledged",
                 "params": {"_meta": meta, "notifications": params["notifications"]}},
                {"jsonrpc": "2.0", "method": "notifications/tools/list_changed", "params": {"_meta": meta}},
                {"jsonrpc": "2.0", "id": sid, "result": {"resultType": "complete", "_meta": meta}},
            ]
        elif method == "tools/list":
            self.lists += 1
            result["tools"] = [{"name": "pick", "inputSchema": {"type": "object", "properties": {
                "area": {"type": "object", "properties": {"region": {"type": "string", "x-mcp-header": "Region"}}},
                "count": {"type": "integer", "x-mcp-header": "Count"},
                "extra": {"type": "boolean", "x-mcp-header": "Extra"},
            }}}]
            if self.lists > 1:
                result["tools"].append({"name": "extra", "inputSchema": {"type": "object"}})
            if headers is not None:
                result["tools"].append({"name": "bad", "inputSchema": {"type": "object", "properties": {
                    "invalid": {"type": "number", "x-mcp-header": "bad"}}}})
        else:
            assert method in ("tools/call", "resources/read")
            self.calls.append(method)
            if self.interactive:
                assert meta["progressToken"] == request["id"]
            state = params.pop("requestState", None)
            answers = params.pop("inputResponses", None)
            if method == "tools/call":
                assert params == {"name": "pick", "arguments": {"area": {"region": " a "}, "count": 17}}
                if self.scenario == "roots":
                    assert has_roots and not self.interactive
                    if answers is None:
                        result = {"resultType": "input_required", "inputRequests": {"dir": {"method": "roots/list"}}}
                    else:
                        assert answers == {"dir": {"roots": [{"uri": self.expected_root}]}}
                        result["content"] = [{"type": "text", "text": "checked root"}]
                elif self.scenario in ("drop", "loop"):
                    assert answers is None and state == (None if len(self.calls) == 1 else STATE)
                    if len(self.calls) > 1 and self.scenario == "drop":
                        self.completed += 1
                        return None
                    result = {"resultType": "input_required", "requestState": STATE}
                elif self.scenario == "malformed":
                    result = {"resultType": "complete", "inputRequests": {"x": form("Invalid")}}
                elif state is None and answers is None:
                    result = {"resultType": "input_required", "requestState": STATE,
                              "inputRequests": {"first": form("First input"), "second": form("Optional input")}}
                    if has_roots:
                        result["inputRequests"]["dir"] = {"method": "roots/list", "params": {}}
                elif state == STATE:
                    if has_roots:
                        root = self.expected_root if headers is not None else Path.cwd().as_uri()
                        assert answers.pop("dir") == {"roots": [{"uri": root}]}
                    assert answers == {"first": {"action": "accept", "content": {"label": LABEL}},
                                       "second": {"action": "decline"}}
                    result = {"resultType": "input_required", "requestState": ""}
                elif state == "":
                    assert answers is None
                    result = {"resultType": "input_required", "inputRequests": {"again": form("Last input")}}
                else:
                    assert state is None and answers == {"again": {"action": "cancel"}}
                    self.completed += 1
                    result["content"] = [{"type": "text", "text": "finished once"}]
            else:
                assert params == {"uri": URI}
                if state is None:
                    question = form("Resource input")
                    if "url" in caps.get("elicitation", {}):
                        question = {"method": "elicitation/create", "params": {
                            "mode": "url", "message": "Continue", "url": URL}}
                    result = {"resultType": "input_required", "requestState": STATE,
                              "inputRequests": {"resource": question}}
                else:
                    assert state == STATE and answers == {"resource": {"action": "decline"}}
                    self.completed += 1
                    result["contents"] = [{"uri": URI, "text": "resource result"}]
        response = {"jsonrpc": "2.0", "id": request["id"], "result": result}
        if has_roots and method == "tools/call":
            return [log("info"), log("error"), response]
        return response


def exercise(binary, settings, workspace, env, server, answers, requests, call, run):
    server.modern = Fixture()
    server.modern.expected_root = workspace.resolve().as_uri()
    (settings / "mcp.json").write_text(json.dumps({"mcpServers": {
        "pipe": {"command": sys.executable, "args": [str(Path(__file__).resolve())],
                 "roots": True, "logLevel": "warning"},
        "web": {"url": f"http://127.0.0.1:{server.server_port}/modern", "roots": True, "logLevel": "warning"},
    }}))
    master, slave = pty.openpty()
    process = subprocess.Popen([binary], env=env, cwd=workspace, stdin=slave, stdout=slave, stderr=slave)
    pending = bytearray()

    def until(*markers):
        deadline = time.monotonic() + 8
        while not any(m in pending for m in markers):
            assert select.select([master], [], [], max(0, deadline - time.monotonic()))[0], (markers, pending)
            pending.extend(os.read(master, 16384))
        end = min(pending.index(m) + len(m) for m in markers if m in pending)
        result = bytes(pending[:end])
        del pending[:end]
        return result

    try:
        assert b"Octoii" in until(b"> ")
        for _ in range(80):
            os.write(master, b"/mcp\n")
            status = until(b"> ")
            if status.count(b"connected  2 tools  resources") == 2:
                break
            time.sleep(0.025)
        else:
            raise AssertionError(status)
        assert server.modern.lists == 2
        for name in ("pipe", "web"):
            code = "return await tools." + name + ".pick({area:{region:' a '},count:17})"
            answers.extend([call("execute", code=code), "done"])
            os.write(master, b"choose label\n")
            assert b"First input" in until(b"MCP form: ")
            os.write(master, (json.dumps({"label": LABEL}) + "\n").encode())
            until(b"MCP send / edit / decline: ")
            os.write(master, b"send\n")
            assert b"Optional input" in until(b"MCP form: ")
            os.write(master, b"decline\n")
            assert b"Last input" in until(b"MCP form: ")
            os.write(master, b"\x1b")
            assert b"done" in until(b"> ")
            assert requests[-1]["input"][-1]["output"] == "finished once"
            args = json.dumps({"server": name, "uri": URI})
            answers.extend([call("execute", code=f"return (await tools.mcp.read_resource({args})).contents[0].text"), "read"])
            os.write(master, b"read resource\n")
            display = until(b"MCP choice: ", b"MCP form: ")
            assert b"private-url-value" not in display
            os.write(master, b"decline\n")
            assert b"read" in until(b"> ")
            assert requests[-1]["input"][-1]["output"] == "resource result"
        assert server.modern.calls == ["tools/call"] * 4 + ["resources/read"] * 2
        assert server.modern.completed == 2
        os.write(master, b"/mcp\n")
        status = until(b"> ")
        assert status.count(b"logs 4 (highest error)") == 2, status
        assert LOG_DATA.encode() not in status and b"private-logger" not in status
        os.write(master, b"/exit\n")
        assert process.wait(timeout=5) == 0
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(slave)
        os.close(master)
    server.modern = Fixture("roots")
    server.modern.expected_root = workspace.resolve().as_uri()
    answers.extend([call("execute", code="return await tools.web.pick({area:{region:' a '},count:17})"), "root"])
    assert run("-p", "headless root") == "root\n"
    assert requests[-1]["input"][-1]["output"] == "checked root"
    server.modern = Fixture()
    server.modern.expected_root = workspace.resolve().as_uri()
    answers.extend([call("execute", code="try { await tools.web.pick({area:{region:' a '},count:17}) } catch(e) {return e.code}"), "headless"])
    assert run("-p", "no answers") == "headless\n"
    assert requests[-1]["input"][-1]["output"] == "input_required"
    assert not server.modern.interactive and server.modern.calls == ["tools/call"]
    assert server.modern.completed == 0
    (settings / "mcp.json").write_text(json.dumps({"mcpServers": {
        "web": {"url": f"http://127.0.0.1:{server.server_port}/modern"},
    }}))
    for scenario, count, message in (("drop", 2, "interrupted"), ("loop", 9, "limit reached"),
                                     ("malformed", 1, "interrupted")):
        server.modern = Fixture(scenario)
        answers.extend([call("execute", code="try { await tools.web.pick({area:{region:' a '},count:17}) } "
                            "catch(e) {return e.code+' '+e.message}"), "bounded"])
        assert run("-p", "stop safely") == "bounded\n"
        assert message in requests[-1]["input"][-1]["output"], requests[-1]["input"][-1]
        assert server.modern.calls == ["tools/call"] * count
        assert server.modern.completed == int(scenario == "drop")
    server.modern = Fixture("unsupported")
    answers.append("unsupported")
    assert run("-p", "check protocol") == "unsupported\n"
    assert server.modern.methods == ["server/discover"]
    for marker in (LABEL, "opaque-state-42", "private-url-value", LOG_DATA, "private-logger", workspace.resolve().as_uri()):
        assert marker not in str(requests)
        for path in (settings / "threads").rglob("*"):
            if path.is_file():
                assert marker.encode() not in path.read_bytes()


if __name__ == "__main__":
    fixture = Fixture()
    for line in sys.stdin:
        request = json.loads(line)
        if request.get("method") == "notifications/cancelled":
            continue
        result = fixture.reply(request)
        for packet in result if isinstance(result, list) else [result]:
            print(json.dumps(packet), flush=True)
