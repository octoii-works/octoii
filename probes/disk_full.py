"""Exercise real Linux ENOSPC on an explicitly supplied disposable tmpfs."""
import argparse
import errno
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import struct
import zlib


AFTER_DISPATCH = ("shell", "script")


def check_mount(path):
    # Never allocate a pressure file on an ordinary workstation filesystem.
    if sys.platform != "linux" or not __debug__:
        raise SystemExit("Use Linux with Python assertions enabled")
    if os.geteuid() == 0 or not path.is_mount() or any(path.iterdir()):
        raise SystemExit("Run as a non-root user with a dedicated empty tmpfs mount")
    stat = os.statvfs(path)
    if stat.f_blocks * stat.f_frsize != 512 * 1024 or stat.f_frsize != 4096:
        raise SystemExit("Expected a 512 KiB filesystem with 4 KiB pages")
    lines = Path("/proc/self/mountinfo").read_text().splitlines()
    if not any(line.split()[4] == str(path) and " - tmpfs " in line for line in lines):
        raise SystemExit("Expected Linux tmpfs")


def fill(path):
    with path.open("xb", buffering=0) as f:
        for _ in range(129):
            try:
                f.write(bytes(4096))
            except OSError as e:
                if e.errno == errno.ENOSPC:
                    return
                raise
    raise AssertionError("tmpfs did not enforce the expected limit")


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        server = self.server
        body = self.rfile.read(int(self.headers["Content-Length"]))
        server.requests.append(body)
        if len(server.requests) == 1 and server.case not in AFTER_DISPATCH:
            server.ready.set()
            if not server.release.wait(20):
                return
        if server.case == "blob" and b"function_call_output" not in body:
            item = dict(type="function_call", name="read", arguments=json.dumps(dict(path="test.png")))
        elif server.case in ("intent", *AFTER_DISPATCH) and b"function_call_output" not in body:
            if server.case == "script":
                code = "await tools.shell({command:'sh ./once.sh'}); return 'done'"
                item = dict(type="function_call", name="execute", arguments=json.dumps(dict(code=code)))
            else:
                item = dict(type="function_call", name="shell", arguments=json.dumps(dict(command="sh ./once.sh" + (" " * 6000 if server.case == "intent" else ""))))
        else:
            text = dict(history="h" * 5500, blob="b" * 32000).get(server.case, "done")
            item = dict(type="message", role="assistant", content=[dict(type="output_text", text=text)])
        data = json.dumps(dict(status="completed", output=[item])).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def run(exe, server, home, work, case):
    server.requests = []
    server.case = case
    server.ready = threading.Event()
    server.release = threading.Event()
    conf = home / ".octoii"
    conf.mkdir()
    provider = dict(protocol="responses", contextWindow=128000,
                    baseUrl=f"http://127.0.0.1:{server.server_port}/v1")
    (conf / "config.json").write_text(json.dumps(dict(model="local/check", providers=dict(local=provider))))
    if case == "blob":
        def chunk(tag, data):
            return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))
        header = struct.pack(">IIBBBBB", 64, 64, 8, 2, 0, 0, 0)
        pixels = zlib.compress(bytes(64 * (1 + 64 * 3)), level=0)
        (work / "test.png").write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) +
                                      chunk(b"IDAT", pixels) + chunk(b"IEND", b""))
    marker = work / "count"
    release = work / "release"
    (work / "once.sh").write_text("head -c 9000 /dev/zero | tr '\\000' x\necho run >> count\nwhile [ ! -f release ]; do sleep 0.02; done\n")
    command = [exe, "--shell", "-p", "--json"]
    opts = dict(cwd=work, env=dict(HOME=str(home), PATH="/bin:/usr/bin"), stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    pressure = home / "pressure"
    with subprocess.Popen([*command, "start"], **opts) as child:
        try:
            if case in AFTER_DISPATCH:
                limit = time.monotonic() + 15
                while not marker.exists():
                    assert child.poll() is None and time.monotonic() < limit, "command not dispatched"
                    time.sleep(0.02)
            else:
                assert server.ready.wait(15), "model request missing"
            segment, = conf.glob("threads/*/*/journal/*.jsonl")
            directory = segment.parent.parent
            prefix = segment.read_bytes()
            fill(pressure)
            if case == "blob":
                # Permit one page of the image blob before the failure.
                os.truncate(pressure, pressure.stat().st_size - 4096)
            release.touch()
            server.release.set()
            out, err = child.communicate(timeout=15)
        finally:
            release.touch()
            server.release.set()
            if child.poll() is None:
                child.kill()
            pressure.unlink(missing_ok=True)

    events = [json.loads(line) for line in out.splitlines()]
    assert child.returncode == 2 and events[-1]["status"] == "failed", (child.returncode, out[:400], err[:300])
    assert events[-1]["code"] == "NoSpaceLeft", events[-1]
    assert sum(row["type"] == "result" for row in events) == 1
    assert len(server.requests) == 1
    assert marker.exists() == (case in AFTER_DISPATCH)
    tail = segment.read_bytes()
    assert tail.startswith(prefix)
    if case == "history":
        assert len(tail) > len(prefix) and not tail.endswith(b"\n")
    elif case == "blob":
        assert tail == prefix and (directory / "blobs/pending.tmp").stat().st_size == 4096
    else:
        assert tail == prefix or not tail.endswith(b"\n")

    for attempt in range(2):
        resumed = subprocess.run([*command, "-r", directory.name], timeout=15, **opts)
        result = json.loads(resumed.stdout.splitlines()[-1])
        if case in AFTER_DISPATCH:
            assert resumed.returncode == 3 and result["status"] == "waiting", result
            assert len(server.requests) == 1 and segment.read_bytes() == prefix
        elif attempt == 0:
            assert resumed.returncode == 0 and result["status"] == "completed", result.get("code")
            assert server.requests[0] == server.requests[1]
        else:
            assert resumed.returncode == 2 and result["code"] == "MissingTask", result
    if case in ("intent", *AFTER_DISPATCH):
        assert marker.read_text() == "run\n"
    assert len(server.requests) == dict(shell=1, script=1, intent=3, blob=3).get(case, 2)
    lines = [ev for row in segment.read_text().splitlines() for ev in json.loads(row)["events"]]
    assert [int(row["seq"]) for row in lines] == list(range(1, len(lines) + 1))
    assert sum("input_accepted" in row["data"] for row in lines) == 1
    print(case, "ENOSPC and two restarts OK", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mount", type=Path)
    parser.add_argument("--exe", type=Path, default=Path("zig-out/bin/octoii"))
    args = parser.parse_args()
    mount = args.mount.resolve(strict=True)
    check_mount(mount)
    if Path(tempfile.gettempdir()).stat().st_dev == mount.stat().st_dev:
        raise SystemExit("Use a separate filesystem for the workspace")
    with HTTPServer(("127.0.0.1", 0), Endpoint) as server:
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        try:
            for case in ("intent", "history", "blob", *AFTER_DISPATCH):
                with tempfile.TemporaryDirectory(dir=mount) as home, tempfile.TemporaryDirectory() as work:
                    run(args.exe.resolve(), server, Path(home), Path(work), case)
        finally:
            server.shutdown()
            worker.join()


if __name__ == "__main__":
    main()
