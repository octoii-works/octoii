"""Run CLI restart scenarios against an isolated loopback Responses server."""
import json
import os
from pathlib import Path
import pty
import re
import select
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from http.server import BaseHTTPRequestHandler, HTTPServer


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        assert self.path == "/v1/responses"
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        history = body["input"]
        self.server.requests.append(history)
        if len(self.server.requests) == 1:
            target = json.dumps(self.server.target)
            if self.server.mode == "rules":
                (self.server.workspace / "AGENTS.md").write_text("No file changes.")
            version = {
                "invalid": '"0"',
                "conflict": '(r.structuredContent.version === "00000000000000000000000000000001" ? "00000000000000000000000000000002" : "00000000000000000000000000000001")',
            }.get(self.server.mode, "r.structuredContent.version")
            code = f"""const path = {target};
                const r = await tools.read({{path}});
                await tools.edit({{path,version:{version},old:'before',new:'after'}});
                return r.structuredContent.text;"""
            if self.server.mode == "subtree":
                code = """await tools.write({path:"child/nested/first.txt",condition:"missing",content:"forbidden"})"""
            item = dict(type="function_call", name="execute", call_id="external",
                        arguments=json.dumps(dict(code=code)))
        elif self.server.mode == "subtree" and len(self.server.requests) == 2:
            item = dict(type="function_call", name="write", call_id="sibling",
                        arguments=json.dumps(dict(path="sibling/out.txt", condition="missing", content="allowed")))
        else:
            item = dict(type="message", role="assistant",
                        content=[dict(type="output_text", text="done")])
        data = json.dumps(dict(status="completed", output=[item])).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def terminal_edit(exe, home):
    master, slave = pty.openpty()
    try:
        with subprocess.Popen([exe, "change note"], cwd=home, env=dict(HOME=home),
                              stdin=slave, stdout=slave, stderr=slave) as process:
            try:
                output = b""
                while b" > " not in output:
                    assert select.select([master], [], [], 10)[0], output
                    output += os.read(master, 8192)
                assert b"- before" in output and b"+ after" in output, output
                assert b"execute" in output and b"calls" in output, output
                os.write(master, b"\x0f")
                detail = b""
                while b"arguments:" not in detail:
                    assert select.select([master], [], [], 5)[0], detail
                    detail += os.read(master, 8192)
                assert b"Details on" in detail and b"note.txt" in detail, detail
                os.write(master, b"/exit\n")
                assert process.wait(timeout=10) == 0
            finally:
                if process.poll() is None:
                    process.kill()
    finally:
        os.close(master)
        os.close(slave)


def scenario(server, exe, home, mode):
    workspace = Path(home)
    server.requests = []
    settings = workspace / ".octoii"
    settings.mkdir()
    provider = dict(contextWindow=128000, protocol="responses", baseUrl=f"http://127.0.0.1:{server.server_port}/v1")
    (settings / "config.json").write_text(json.dumps(dict(
        providers=dict(local=provider), model="local/demo")))
    server.mode = mode
    server.workspace = workspace
    note = workspace / "note.txt"
    server.target = "note.txt"
    if mode == "subtree":
        (workspace / "child").mkdir()
        (workspace / "child/nested").mkdir()
        (workspace / "child/nested/AGENTS.md").write_text("Consult the maintainer.")
        (workspace / "sibling").mkdir()
        (workspace / "AGENTS.md").write_text("Writing is allowed.")
        (workspace / "child/AGENTS.md").write_text("No child writes.")
    if mode == "outside":
        (workspace / "project").mkdir()
        server.target = str(note)
    if mode == "terminal":
        note.write_text("before")
        terminal_edit(exe, home)
        assert note.read_text() == "after"
        print("terminal edit and tool details OK")
        return
    note.write_text("before")

    def run(*args, data="", status=0, cwd=home):
        result = subprocess.run([exe, "-p", "--json", *args], input=data, text=True,
                                capture_output=True, cwd=cwd, env=dict(HOME=home), timeout=10)
        assert result.returncode == status, result
        events = [json.loads(line) for line in result.stdout.splitlines()]
        assert [e["type"] for e in events] in (["result"], ["started", "result"]), events
        return events[-1]

    result = run("change note", data="context", cwd=workspace / "project" if mode == "outside" else home)
    assert result["status"] == "completed", result
    if mode == "subtree":
        first, second, third = server.requests
        assert "No child writes." not in first[0]["content"]
        assert "Writing is allowed." in second[0]["content"]
        assert 'subtree, overriding conflicting parent rules there: "child"' in second[0]["content"]
        assert 'there: "child/nested"' in second[0]["content"]
        assert "Consult the maintainer." in second[0]["content"]
        assert "No child writes." in second[0]["content"]
        assert json.loads(second[-1]["output"])["outcome"] == "failed"
        assert not (workspace / "child/nested/first.txt").exists()
        assert json.loads(third[-1]["output"])["outcome"] == "ok"
        assert (workspace / "sibling/out.txt").read_text() == "allowed"
        print("scoped first script write and independent sibling OK")
        return
    tid = result["threadId"]
    assert len(server.requests) == 2
    output = json.loads(server.requests[1][-1]["output"])
    if mode in ("rules", "conflict", "invalid"):
        assert note.read_text() == "before" and output["outcome"] == "failed", output
        if mode == "rules":
            assert "No file changes." in server.requests[-1][0]["content"]
        elif mode == "invalid":
            assert any(tok in output["text"] for tok in ("InvalidVersion", "UnexpectedToken")), output
        else:
            assert "VersionConflict" in output["text"], output
        print(mode, "precondition OK")
        return
    assert note.read_text() == "after" and json.loads(output["text"]) == "before", output
    if mode == "outside":
        print("absolute path outside current directory OK")
        return

    def image_input(enabled):
        provider["imageInput"] = enabled
        (settings / "config.json").write_text(json.dumps(dict(
            providers=dict(local=provider), model="local/demo")))

    assert run("-r", "00000000000000000000000000000000", status=2)["status"] == "failed"
    other = workspace / "other"
    other.mkdir()
    assert run("-c", status=2, cwd=other)["code"] == "NoThreads"
    result = run("-c", "next")
    assert result["threadId"] == tid and result["turnId"] == "2", result
    users = [m["content"] for m in server.requests[-1] if m.get("role") == "user"]
    assert [p["text"] for p in users[0]] == ["change note", "context"]
    assert users[1] == "next"
    image_input(False)
    assert run("-r", tid, "-m", "local/other", "switched")["turnId"] == "3"
    image_input(True)
    assert run("-c", "again")["turnId"] == "4"
    print("restart", mode, "OK")
    if mode == "edit":
        branch = interactive(exe, home, tid)
        assert run("-r", branch, "follow-up")["threadId"] == branch
        assert "branch only" in str(server.requests[-1])
        assert "next prompt" in str(server.requests[-1])
        assert run("-r", tid, "parent only")["threadId"] == tid
        assert "branch only" not in str(server.requests[-1])
        assert "next prompt" in str(server.requests[-1])
        assert note.read_text() == "after"
        print("fork isolation across processes OK")


def interactive(exe, home, tid):
    master, slave = pty.openpty()
    path = Path(home, ".octoii/config.json")
    initial = path.read_text()

    def expect(marker):
        buf = b""
        while marker not in buf:
            assert select.select([master], [], [], 5)[0], buf
            buf += os.read(master, 8192)
        return buf

    try:
        with subprocess.Popen([exe, "-r", tid], cwd=home, env=dict(HOME=home),
                              stdin=slave, stdout=slave, stderr=slave) as process:
            try:
                expect(b" > ")
                os.write(master, b"/context\n")
                context = expect(b" > ")
                context = re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", context)
                assert b" measured + " in context and b" estimated)" in context, context
                assert len([line for line in context.splitlines() if line and not line.endswith(b"> ")]) == 3, context
                path.write_text("{")
                os.write(master, b"/reload\n")
                assert b"user config at $" in expect(b" > ")
                path.write_text('{"compaction":{"threshold":"80"}}')
                os.write(master, b"/reload\n")
                diagnostic = expect(b" > ")
                assert b"unchanged" in diagnostic and b"user config at compaction.threshold" in diagnostic, diagnostic
                os.write(master, b"/model\n")
                assert b"local/demo" in expect(b" > ")
                path.write_text(initial)
                os.write(master, b"/model local/alt\n")
                assert b"loaded" in expect(b" > ")
                os.write(master, b"/model\n")
                assert b"local/alt" in expect(b" > ")
                os.write(master, b"next prompt\n")
                assert b"done" in expect(b" > ")
                os.write(master, b"/fork\n")
                fork = expect(b" > ")
                match = re.search(rb"Forked ([0-9a-f]{32}) from ([0-9a-f]{32})", fork)
                assert match and match[2].decode() == tid and match[1] != match[2], fork
                branch = match[1].decode()
                os.write(master, b"branch only\n")
                assert b"done" in expect(b" > ")
                os.write(master, b"/new\n")
                assert tid.encode() not in expect(b" > ")
                os.write(master, b"/exit\n")
                assert process.wait(timeout=10) == 0
            finally:
                if process.poll() is None:
                    process.kill()
    finally:
        os.close(master)
        os.close(slave)
    print("interactive reload and model switch OK")
    return branch


if __name__ == "__main__":
    exe = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()
    with HTTPServer(("127.0.0.1", 0), Endpoint) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            for mode in ("edit", "terminal", "outside", "conflict", "invalid", "rules", "subtree"):
                with TemporaryDirectory() as home:
                    scenario(server, exe, home, mode)
        finally:
            server.shutdown()
            thread.join()
