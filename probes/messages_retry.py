"""Exercise Messages over loopback with a real CLI process and durable retries."""
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time

binary = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()


def frames(mode):
    yield dict(type="message_start", message=dict(role="assistant", usage=dict(
        input_tokens=12, cache_read_input_tokens=5, cache_creation_input_tokens=3, output_tokens=1)))
    yield dict(type="content_block_start", index=0, content_block=dict(
        type="tool_use", id="fixture", name="shell", input={}))
    for part in ('{"command":', '"echo called >> effects"}'):
        yield dict(type="content_block_delta", index=0, delta=dict(type="input_json_delta", partial_json=part))
    yield dict(type="content_block_stop", index=0)
    if mode == "disconnect":
        return
    if mode == "error":
        yield dict(type="error", error=dict(type="api_error", message="stopped"))
        return
    yield dict(type="message_delta", delta=dict(stop_reason=mode), usage=dict(output_tokens=4))
    yield dict(type="message_stop")


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        data = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.requests.append((self.path, data))
        if len(self.server.requests) == 1:
            body = "".join("data: " + json.dumps(frame) + "\n\n" for frame in frames(self.server.mode))
            mime = "text/event-stream"
        else:
            body = json.dumps(dict(role="assistant", content=[dict(type="text", text="done")],
                                   stop_reason="end_turn", usage=dict(input_tokens=7, output_tokens=2,
                                   cache_read_input_tokens=2, cache_creation_input_tokens=1)))
            mime = "application/json"
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body.encode())))
        self.end_headers()
        self.wfile.write(body.encode())


def run(server, mode):
    server.requests = []
    server.mode = mode
    with tempfile.TemporaryDirectory() as root:
        workspace = Path(root) / "workspace"
        home = Path(root) / "home"
        workspace.mkdir()
        user = home / ".octoii"
        user.mkdir(parents=True, mode=0o700)
        options = dict(cwd=workspace, env={**os.environ, "HOME": str(home)},
                       stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        url = f"http://127.0.0.1:{server.server_port}/v1"
        provider = dict(protocol="messages", baseUrl=url, auth="none",
                        models={"one": dict(contextWindow=8192), "two": dict(contextWindow=16384)})

        def configure(model, endpoint=url):
            config = dict(model="local/" + model, providers=dict(local=dict(provider, baseUrl=endpoint)))
            (user / "config.json").write_text(json.dumps(config))

        def invoke(*args, status=0):
            proc = subprocess.run([binary, "-p", "--json", "--shell", *args], timeout=20, **options)
            assert proc.returncode == status, (mode, proc.returncode, proc.stdout, proc.stderr)
            rows = [json.loads(line) for line in proc.stdout.splitlines()]
            assert rows[-1]["type"] == "result"
            return rows

        if mode == "disconnect":
            # Listing connection presets must work before the home has any model configuration.
            presets = subprocess.run([binary, "--list-providers"], check=True, timeout=5, **options)
            lines = [line.split("\t") for line in presets.stdout.splitlines()]
            assert {line[0] for line in lines} == {"openai", "openrouter", "anthropic", "deepseek"}
            assert all(len(line) == 3 and line[2].startswith("https://") for line in lines)
            assert not (user / "threads").exists()
            configure("one")
            proc = subprocess.Popen([binary, "-p", "--json", "--shell", "run"], **options)
            try:
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    assert proc.poll() is None, proc.communicate()
                    paths = list((user / "threads").glob("*/state.json"))
                    if paths:
                        path, = paths
                        state = json.loads(path.read_text())
                        if (state.get("execution") or {}).get("retryAt") is not None:
                            break
                    time.sleep(0.01)
                else:
                    raise AssertionError("no retry was committed")
            finally:
                if proc.poll() is None:
                    proc.kill()
                proc.communicate(timeout=5)
            assert len(server.requests) == 1
            assert state["execution"]["ticket"]["attempt"] == 2
            saved = path.read_bytes()
            configure("two", url + "/replacement")
            refused = invoke("-r", path.parent.name, status=2)
            assert refused[-1]["code"] == "BindingMismatch", refused
            assert path.read_bytes() == saved and len(server.requests) == 1
            configure("two")
            rows = invoke("-r", path.parent.name)
            assert len(server.requests) == 2 and server.requests[0] == server.requests[1]
            assert json.loads(server.requests[0][1])["max_tokens"] == 2048
            totals = json.loads(path.read_text())["usage"]
            assert [totals[k] for k in ("input", "cacheRead", "cacheWrite", "output")] == [19, 7, 4, 3], totals
            invoke("-r", path.parent.name, "next")
            new = json.loads(server.requests[-1][1])
            assert new["max_tokens"] == 4096 and new["model"] == "two"
        else:
            configure("one")
            rows = invoke("run", status=0 if mode == "tool_use" else 2)
            assert len(server.requests) == (2 if mode == "tool_use" else 1)
        assert all(path == "/v1/messages" for path, _ in server.requests)
        count = int(mode == "tool_use")
        effect = workspace / "effects"
        assert (effect.read_text().splitlines() if effect.exists() else []) == ["called"] * count
        assert sum(row.get("text") == "Running tool" for row in rows) == count
        print("PASS", mode)


with ThreadingHTTPServer(("127.0.0.1", 0), Endpoint) as endpoint:
    threading.Thread(target=endpoint.serve_forever, daemon=True).start()
    for case in ("disconnect", "error", "max_tokens", "tool_use"):
        run(endpoint, case)
    endpoint.shutdown()
