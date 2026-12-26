"""Exercise the built CLI against a local, credential-free model endpoint."""
import json
import re
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from http.server import BaseHTTPRequestHandler, HTTPServer


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        assert "Authorization" not in self.headers
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(body)
        responses = self.path == "/v1/responses"
        assert responses or self.path == "/v1/chat/completions"
        history = body["input" if responses else "messages"]
        code = "return 6 * 7"
        if body["model"] == "workspace":
            code = """const [r, g, s] = await Promise.all([
                tools.read({path:"fixture.txt"}),
                tools.glob({pattern:"*.txt"}),
                tools.grep({pattern:"product"})]);
                if(g.structuredContent.matches.length !== 1 ||
                   s.structuredContent.matches.length !== 1) throw Error("search");
                return Number(r.structuredContent.text.split("=")[1]);"""
        if body["model"] == "skill":
            system = history[0]["content"]
            assert "Fixture skill" in system and "body-marker" not in system, system
            path, = re.findall(r'Fixture skill at (".*?SKILL.md")', system)
            assert json.loads(path) == ".octoii/skills/check/SKILL.md"
            code = """const path = %s;
                const body = await tools.read({path});
                const ref = await tools.read({path:path.replace("SKILL.md","example.txt")});
                if(!body.structuredContent.text.includes("body-marker")) throw Error("body");
                return Number(ref.structuredContent.text);""" % path
        args = json.dumps({"code": code})
        call = dict(name="execute", arguments=args)
        if body["model"] == "broken":
            reply = dict(status="incomplete", output=[])
        elif len(self.server.requests) == 1:
            if responses:
                assert body["store"] is False
                reply = dict(status="completed", output=[
                    dict(type="function_call", call_id="test", **call)])
            else:
                reply = dict(choices=[dict(finish_reason="tool_calls", message=dict(
                    role="assistant", tool_calls=[dict(id="test", type="function", function=call)]))])
        else:
            if responses:
                assert history[-1]["call_id"] == history[-2]["call_id"]
                assert json.loads(history[-1]["output"])["text"] == "42"
                reply = dict(status="completed", output=[dict(
                    type="message", role="assistant", content=[dict(type="output_text", text="done")])])
            else:
                assert history[-1]["tool_call_id"] == history[-2]["tool_calls"][0]["id"]
                assert json.loads(history[-1]["content"])["text"] == "42"
                reply = dict(choices=[dict(finish_reason="stop", message=dict(role="assistant", content="done"))])
        data = json.dumps(reply).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def test(server, home, exe):
    folder = Path(home, ".octoii")
    folder.mkdir()
    Path(home, "fixture.txt").write_text("product=42")
    Path(home, "AGENTS.md").write_text("Fixture instruction.")
    skill = folder / "skills/check"
    skill.mkdir(parents=True)
    (skill / "SKILL.md").write_text("---\nname: check\ndescription: Fixture skill\n---\nbody-marker")
    (skill / "example.txt").write_text("42")
    for protocol, model in [("responses", "demo"), ("completions", "demo"), ("responses", "workspace"), ("responses", "skill"), ("responses", "broken")]:
        server.requests = []
        provider = dict(contextWindow=128000, protocol=protocol, baseUrl=f"http://127.0.0.1:{server.server_port}/v1")
        (folder / "config.json").write_text(json.dumps(dict(
            providers=dict(local=provider), model="local/" + model)))
        result = subprocess.run([exe, "-p", "--json", "task"], input="diff", text=True,
                                capture_output=True, cwd=home, env=dict(HOME=home), timeout=20)
        rows = [json.loads(line) for line in result.stdout.splitlines()]
        assert rows and rows[-1]["type"] == "result", result
        assert [r["seq"] for r in rows] == [str(i+1) for i in range(len(rows))]
        assert sum(r["type"] == "result" for r in rows) == 1
        if model == "broken":
            assert result.returncode and rows[-1]["code"] == "Interrupted", result
            assert len(server.requests) == 1
        else:
            assert not result.returncode and rows[-1]["text"] == "done", result
            assert len(server.requests) == 2
            key = "input" if protocol == "responses" else "messages"
            assert "Fixture instruction." in server.requests[0][key][0]["content"]
            content = next(m for m in server.requests[0][key] if m.get("role") == "user")["content"]
            assert [block["text"] for block in content] == ["task", "diff"]
        print(protocol, model, "OK")


if __name__ == "__main__":
    exe = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()
    with TemporaryDirectory() as home, HTTPServer(("127.0.0.1", 0), Endpoint) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            test(server, home, exe)
        finally:
            server.shutdown()
            thread.join()
