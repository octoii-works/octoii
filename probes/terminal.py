"""Exercise the real terminal against a loopback service holding open requests."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
from tempfile import TemporaryDirectory
import termios
import fcntl
import struct
from threading import Event, Thread
import time


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        messages = body["input"]
        self.server.requests.append(messages)
        last = next(m["content"] for m in reversed(messages) if m["role"] == "user")
        if last == "stream":
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            item = dict(type="message", id="a", role="assistant", content=[])
            frames = [
                dict(type="response.output_item.added", output_index=0, item=item),
                dict(type="response.content_part.added", output_index=0, item_id="a",
                     content_index=0, part=dict(type="output_text", text="")),
                dict(type="response.output_text.delta", output_index=0, item_id="a",
                     content_index=0, delta="streaming now"),
            ]
            for frame in frames:
                self.wfile.write(("data: " + json.dumps(frame) + "\n\n").encode())
            self.wfile.flush()
            self.server.release.wait(timeout=15)
            return
        if last.startswith("hold"):
            self.server.pending.set()
            if not self.server.release.wait(timeout=15):
                return
        text = "answer\x1b]0;unsafe\x07"
        data = json.dumps(dict(status="completed", output=[dict(
            type="message", role="assistant", content=[dict(type="output_text", text=text)])])).encode()
        try:
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            pass


def run(exe, server, home):
    folder = Path(home, ".octoii")
    folder.mkdir()
    provider = dict(protocol="responses", contextWindow=32768, baseUrl=f"http://127.0.0.1:{server.server_port}/v1")
    (folder / "config.json").write_text(json.dumps(dict(model="local/chat", providers=dict(local=provider))))
    master, slave = pty.openpty()
    def mode():
        state = termios.tcgetattr(slave)
        state[3] &= ~getattr(termios, "PENDIN", 0)
        return state

    initial = mode()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 10, 48, 0, 0))
    send = lambda data: os.write(master, data)
    prompt = b" > "

    def expect(marker, timeout=10):
        deadline = time.monotonic() + timeout
        buf = b""
        while marker not in buf:
            assert select.select([master], [], [], max(0, deadline-time.monotonic()))[0], buf
            buf += os.read(master, 16384)
        assert b"\x1b]0;unsafe" not in buf
        return buf

    try:
        with subprocess.Popen([exe], cwd=home, stdin=slave, stdout=slave, stderr=slave, env=dict(HOME=home)) as proc:
            try:
                expect(prompt)
                send(b"/cont\t\r")
                assert b"tokens" in expect(prompt)
                send(b"\x1b[200~/exit\nsecond\x1b[201~\r")
                assert b"answer" in expect(prompt)
                assert server.requests[-1][-1]["content"] == "/exit\nsecond"
                send("a中".encode() + b"\x1b[D\x7fb\x1b[F\x1b[13;2ufinal\r")
                expect(prompt)
                assert server.requests[-1][-1]["content"] == "b中\nfinal"
                send(b"\x1b[A\r")
                expect(prompt)
                assert server.requests[-1][-1]["content"] == "b中\nfinal"
                send(b"\x0f")
                expect(b"Details on")
                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 8, 15, 0, 0))
                expect(b"\x1b[2K> ")
                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 12, 64, 0, 0))
                expect(prompt)
                send(b"hold guide\r")
                assert server.pending.wait(8)
                send(b"adjust scope\r")
                expect(b"Guidance queued.")
                server.release.set()
                expect(prompt)
                assert [m["content"] for m in server.requests[-1] if m["role"]=="user"][-2:] == [
                    "hold guide", "adjust scope"]
                for i, key in enumerate([b"\x1b", b"\x03"]):
                    server.release = Event()
                    server.pending = Event()
                    send(f"hold {i}\r".encode())
                    assert server.pending.wait(8)
                    send(b"draft\x03")
                    assert proc.poll() is None
                    send(key)
                    try:
                        assert b"Cancelled." in expect(prompt, 4)
                    finally:
                        server.release.set()
                server.release = Event()
                send(b"stream\r")
                expect(b"streaming now")
                send(b"\x1b")
                try:
                    assert b"Cancelled." in expect(prompt, 4)
                finally:
                    server.release.set()
                send(b"\x04")
                assert proc.wait(timeout=5)==0
                assert mode() == initial
            finally:
                if proc.poll() is None:
                    proc.kill()
    finally:
        os.close(master)
        os.close(slave)
    count=len(server.requests)
    resumed=subprocess.run([exe,"-c","-p","--json"],env=dict(HOME=home),cwd=home,
                           input="",text=True,capture_output=True,timeout=10)
    assert json.loads(resumed.stdout.splitlines()[-1])["code"] == "MissingTask", resumed
    assert len(server.requests)==count
    print("terminal editing, resize, literal paste, steering, streaming cancel and idle restore OK")


if __name__ == "__main__":
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()
    with TemporaryDirectory() as directory, ThreadingHTTPServer(("127.0.0.1", 0), Endpoint) as server:
        server.requests = []
        server.pending = Event()
        server.release = Event()
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            run(binary, server, directory)
        finally:
            server.release.set()
            server.shutdown()
            thread.join()
