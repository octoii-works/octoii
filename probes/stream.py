"""Exercise SSE with live backpressure, arbitrary frame boundaries and interrupted tools."""
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import select
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread, Event


def frame(obj):
    data = json.dumps(obj, ensure_ascii=False) if isinstance(obj, dict) else obj
    return ("data: " + data + "\r\n\r\n").encode()


def response(ty, **kwargs):
    return frame(dict(type="response." + ty, **kwargs))


def chat(delta, finish=None):
    return frame(dict(choices=[dict(index=0, delta=delta, finish_reason=finish)]))


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert req["stream"] is True
        if self.path.endswith("/chat/completions"):
            assert req["stream_options"]["include_usage"] is True
        self.server.requests += 1
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()

        def send(data):
            self.wfile.write(b"%X\r\n" % len(data) + data + b"\r\n")
            self.wfile.flush()

        live = req["model"] == "live"
        if self.path == "/v1/responses":
            if live:
                msg = dict(id="m", type="message", role="assistant", content=[])
                part = dict(type="output_text", text="")
                args = dict(output_index=0, content_index=0, item_id="m")
                start = (response("output_item.added", output_index=0, item=msg) +
                         response("content_part.added", part=part, **args) +
                         response("output_text.delta", delta="你好", **args))
                part["text"] = "你好!"
                msg["content"] = [part]
                end = (response("output_text.done", text=part["text"], **args) +
                       response("output_item.done", item=msg, output_index=0) +
                       response("completed", response=dict(status="completed", output=[msg])))
            else:
                call = dict(type="function_call", id="item1", call_id="x", name="write", arguments="")
                args = json.dumps(dict(path="note", content="x", version=0))
                start = (response("output_item.added", output_index=0, item=call) +
                         response("function_call_arguments.delta", output_index=0, delta=args))
                call["arguments"] = args
                end = response("output_item.done", output_index=0, item=call)
                if req["model"] == "incomplete":
                    end += response("incomplete", response=dict(status="incomplete", usage=dict(input_tokens=9)))
                if req["model"] == "duplicate":
                    terminal = response("completed", response=dict(status="completed", output=[call]))
                    end += terminal + terminal
                if req["model"] == "conflict":
                    call["arguments"] = "{}"
                    end += response("completed", response=dict(status="completed", output=[call]))
        elif live:
            start = chat(dict(content="你好"))
            end = chat(dict(content="!")) + chat({}, "stop") + frame("[DONE]")
        else:
            start = chat(dict(tool_calls=[dict(index=0, id="x", type="function", function=dict(
                name="write", arguments=json.dumps(dict(path="note", content="x", version=0))))]))
            end = chat({}, "tool_calls")
        try:
            for byte in start:
                send(bytes([byte]))
            if live:
                assert self.server.progress.wait(6), "CLI withheld the first delta"
            send(end)
            self.wfile.write(b"0\r\n\r\n")
        except (ConnectionResetError, BrokenPipeError):
            pass


def scenario(exe, server, home, proto, model):
    server.progress = Event()
    server.requests = 0
    path = Path(home, ".octoii")
    path.mkdir(exist_ok=True)
    provider = dict(protocol=proto, contextWindow=128000, baseUrl=f"http://127.0.0.1:{server.server_port}/v1")
    (path / "config.json").write_text(json.dumps(dict(model="local/"+model, providers=dict(local=provider))))
    with subprocess.Popen([exe, "-p", "--json", "hello"], env=dict(HOME=home), cwd=home,
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          bufsize=0) as proc:
        try:
            events = []
            while True:
                assert select.select([proc.stdout], [], [], 10)[0], "missing output"
                line = proc.stdout.readline()
                if not line:
                    break
                event = json.loads(line)
                events.append(event)
                if event["type"] == "progress":
                    server.progress.set()
            code = proc.wait(timeout=5)
            assert events and events[-1]["type"] == "result", (events, proc.stderr.read())
            assert [r["seq"] for r in events] == [str(i+1) for i in range(len(events))]
            if model == "live":
                assert server.progress.is_set() and code == 0 and events[-1]["text"] == "你好!", events
            else:
                assert code == 2 and events[-1]["status"] == "failed", events
                expected = {"conflict": "SnapshotMismatch", "duplicate": "StreamClosed"}
                assert events[-1]["code"] == expected.get(model, "Interrupted"), events
                assert not Path(home, "note").exists()
            assert server.requests == (3 if model == "truncated" else 1)
            print(proto, model, "OK")
        finally:
            if proc.poll() is None:
                proc.kill()


if __name__ == "__main__":
    exe = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()
    with TemporaryDirectory() as home, HTTPServer(("127.0.0.1", 0), Endpoint) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            for proto in ("responses", "completions"):
                for model in ("live", "truncated"):
                    scenario(exe, server, home, proto, model)
            for model in ("conflict", "incomplete", "duplicate"):
                scenario(exe, server, home, "responses", model)
        finally:
            server.shutdown()
            thread.join()
