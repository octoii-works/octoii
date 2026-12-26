"""Opt-in live CLI smoke test. Uses the configured provider and incurs usage."""
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
from tempfile import TemporaryDirectory


def turn(exe, workspace, *args):
    proc = subprocess.run(
        [exe, "-p", "--json", *args],
        cwd=workspace, env={"HOME": os.environ["HOME"], "PATH": os.defpath},
        input="", text=True, capture_output=True, timeout=150,
    )
    events = [json.loads(line) for line in proc.stdout.splitlines()]
    if not events or events[-1]["type"] != "result":
        raise RuntimeError("Missing final result")
    result = events[-1]
    if proc.returncode or result["status"] != "completed":
        raise RuntimeError(result.get("code", "Incomplete turn"))
    assert [event["seq"] for event in events] == [str(i + 1) for i in range(len(events))]
    assert sum(event["type"] == "result" for event in events) == 1
    return result


def main():
    exe = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()
    with TemporaryDirectory() as folder:
        workspace = Path(folder)
        token = secrets.token_hex(4)
        (workspace / "source.txt").write_text(f"project={token}\ncolor=purpel\n")
        first = turn(
            exe, workspace,
            "Read source.txt, edit only the typo purpel to purple, read back the file "
            "and write a new result.txt with the corrected contents. Only access these "
            "two files in the current directory. Reply with the project identifier.",
        )
        for path in ("source.txt", "result.txt"):
            assert (workspace / path).read_text().strip() == f"project={token}\ncolor=purple", path
        second = turn(
            exe, workspace, "-r", first["threadId"],
            "Without using any tools, return only the project identifier from the previous turn.",
        )
        assert second["threadId"] == first["threadId"]
        assert second["turnId"] != first["turnId"] and token in second["text"]
        print("Live model edit, write and cross-process recall OK")


if __name__ == "__main__":
    main()
