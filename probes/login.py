"""Exercise local login with a synthetic credential and no network requests."""
import json
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
import termios
from tempfile import TemporaryDirectory


def exercise(exe, home):
    folder = Path(home, ".octoii")
    folder.mkdir()
    url = "https://fixture.invalid/v1"
    provider = dict(protocol="responses", baseUrl=url, contextWindow=32768)
    (folder / "config.json").write_text(json.dumps(dict(model="fixture/demo", providers=dict(fixture=provider))))
    auth = folder / "auth.json"
    key = b"local-probe-value"
    master, slave = pty.openpty()
    def mode():
        state = termios.tcgetattr(slave)
        # Darwin toggles PENDIN while reprocessing queued input on ICANON changes.
        state[3] &= ~getattr(termios, "PENDIN", 0)
        return state

    initial = mode()

    def expect(marker):
        buf = b""
        while marker not in buf:
            assert select.select([master], [], [], 15)[0], buf
            buf += os.read(master, 8192)
        assert key not in buf
        return buf

    try:
        with subprocess.Popen([exe], cwd=home, env=dict(HOME=home),
                              stdin=slave, stdout=slave, stderr=slave) as proc:
            try:
                expect(b" > ")
                editing = mode()
                for data in (b"\x03", key + b"\n"):
                    os.write(master, b"/login\n")
                    assert url.encode() in expect(b"empty cancels): ")
                    assert not termios.tcgetattr(slave)[3] & termios.ECHO
                    os.write(master, data)
                    expect(b" > ")
                    assert mode() == editing
                    if data == b"\x03":
                        assert not auth.exists()
                os.write(master, b"/exit\n")
                assert proc.wait(timeout=10) == 0
                assert mode() == initial
            finally:
                if proc.poll() is None:
                    proc.kill()
    finally:
        os.close(master)
        os.close(slave)
    assert auth.stat().st_mode & 0o077 == 0
    assert json.loads(auth.read_text()) == {"fixture": {"baseUrl": url, "apiKey": key.decode()}}
    for f in (folder / "threads").rglob("*"):
        if f.is_file():
            assert key not in f.read_bytes()
    print("hidden login, cancellation, terminal restoration and secret isolation OK")


if __name__ == "__main__":
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()
    with TemporaryDirectory() as directory:
        exercise(binary, directory)
