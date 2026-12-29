"""Build an isolated 100,000-row prefix and exercise the native window reader."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


def line(**fields):
    return json.dumps(fields, separators=(",", ":")).encode() + b"\n"


def build(root):
    thread_id = "00000000022b70008000000000000309"
    directory = root / thread_id
    history = directory / "history"
    history.mkdir(parents=True)
    part = 1
    segment = bytearray()
    rows = 0
    for turn in range(33333):
        user = str(turn * 6 + 1)
        stamp = 33333 - turn
        prompt = line(id=user, timestamp=stamp, type="message", turn=user,
                      message={"role": "user", "content": [{"type": "text", "text": "x" * 2200}]})
        if turn == 0:
            prompt += line(id="2", timestamp=stamp, type="message",
                           message={"role": "system", "content": "Fixture instructions"})
        answer = line(id=str(turn * 6 + 4), timestamp=stamp, type="message", turn=user,
                      message={"role": "assistant", "model": "probe/fixture", "stopReason": "stop",
                               "content": [{"type": "text", "text": "OK"}]})
        answer += line(id=str(turn * 6 + 5), timestamp=stamp, type="turn_end", turn=user, status="completed")
        for commit in (prompt, answer):
            rows += commit.count(b"\n")
            if len(segment) + len(commit) > 8 * 1024 * 1024:
                (history / f"{part:06d}.jsonl").write_bytes(segment)
                segment.clear()
                part += 1
            segment.extend(commit)
    assert rows == 100000 and part >= 10
    (history / f"{part:06d}.jsonl").write_bytes(segment)
    start = {"segment": part, "offset": str(len(segment))}
    body = line(id="200001", timestamp=2, type="message", turn="200001",
                message={"role": "user", "content": [{"type": "text", "text": "retained"}]})
    body += line(id="200004", timestamp=1, type="message", turn="200001",
                 message={"role": "assistant", "model": "probe/fixture", "stopReason": "stop",
                          "content": [{"type": "text", "text": "last"}]})
    body += line(id="200005", timestamp=1, type="turn_end", turn="200001", status="completed")
    marker = {"segment": part + 1, "offset": str(len(body))}
    body += line(id="200010", timestamp=3, type="compaction", summary="Prior work", **{"from": start})
    (history / f"{part + 1:06d}.jsonl").write_bytes(body)
    state = dict(version=1, id=thread_id, position=dict(segment=part + 1, offset=str(len(body)), revision="66670"),
                 nextId="200012", updatedAt=3, config={"revision": "0"}, compaction=marker,
                 usage={"incompleteTokens": True, "incompleteCost": True}, codeStore=None, execution=None)
    return directory, state, len(body)


def run(binary, root, valid):
    env = {**os.environ, "OCTOII_WINDOW_DIR": str(root), "OCTOII_WINDOW_MODE": "restore"}
    with tempfile.TemporaryFile() as log:
        with subprocess.Popen([binary], env=env, stdout=log, stderr=log) as proc:
            _, status, usage = os.wait4(proc.pid, 0)
            proc.returncode = os.waitstatus_to_exitcode(status)
        log.seek(0)
        output = log.read().decode()
    if valid:
        assert proc.returncode == 0, output
        match = re.search(r"restore (\d+) us, (\d+) active history bytes, (\d+) rows", output)
        assert match, output
        rss = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
        print(output.strip(), rss, "peak RSS bytes")
        return int(match[2])
    assert proc.returncode > 0 and "error: Corrupt" in output, output


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", nargs="?", type=Path, default=Path("zig-out/bin/octoii-window"))
    exe = parser.parse_args().binary.resolve()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        directory, state, size = build(root)
        path = directory / "state.json"
        path.write_bytes(line(**state))
        assert run(exe, root, True) == size
        # Demonstrate that the covered prefix is not opened during window restore.
        (directory / "history/000001.jsonl").rename(root / "offline")
        assert run(exe, root, True) == size
        for offset in ("0", "1", state["position"]["offset"]):
            state["compaction"]["offset"] = offset
            saved = line(**state)
            path.write_bytes(saved)
            run(exe, root, False)
            assert path.read_bytes() == saved
        print("PASS 100000 covered rows, old segment boundary and three invalid pointers")
