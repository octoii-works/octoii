"""Test native programmatic registration without credentials or a network."""
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory


def frames(text):
    message = dict(type="message", role="assistant", content=[dict(type="output_text", text=text)])
    return [json.dumps(e) for e in (
        dict(type="response.output_item.added", output_index=0, item=message),
        dict(type="response.output_item.done", output_index=0, item=message),
        dict(type="response.completed", response=dict(status="completed", output=[message],
                                                     usage=dict(input_tokens=35, output_tokens=1))),
    )]


def test(exe, home):
    settings = home / ".octoii"
    settings.mkdir()
    config = settings / "config.json"
    config.write_text(json.dumps(dict(model="fixture/chat")))
    record = home / "frames.json"
    record.write_text(json.dumps(frames("first")))

    def run(*args, code=0, version=1):
        result = subprocess.run([exe, "-p", "--json", *args], cwd=home,
                                env=dict(HOME=str(home), FIXTURE_VERSION=str(version)),
                                input="", text=True, capture_output=True, timeout=15)
        assert result.returncode == code, result
        events = [json.loads(line) for line in result.stdout.splitlines()]
        assert [e["seq"] for e in events] == [str(i + 1) for i in range(len(events))]
        assert sum(e["type"] == "result" for e in events) == 1
        last = events[-1]
        assert last["type"] == "result"
        return last

    plain = subprocess.run([exe, "-p", "-m", "fixture/cancel", "stop"], cwd=home,
                           env=dict(HOME=str(home)), input="", text=True, capture_output=True, timeout=15)
    assert plain.returncode == 130 and plain.stdout == "" and plain.stderr == "Cancelled.\n", plain
    cancelled = run("-m", "fixture/cancel", "stop", code=130)
    assert cancelled["status"] == "cancelled" and cancelled["turnId"]
    resumed = run("-r", cancelled["threadId"], "continue")
    assert resumed["status"] == "completed" and resumed["turnId"] != cancelled["turnId"]
    first = run("one")
    assert first["text"] == "first"
    tid = first["threadId"]
    record.write_text(json.dumps(frames("second")))
    second = run("-r", tid, "two")
    assert second["threadId"] == tid and second["text"] == "second"
    assert run("test", code=2, version=0)["code"] == "InvalidBinding"
    config.write_text(json.dumps(dict(model="fixture/chat", providers=dict(fixture=dict(
        protocol="responses", contextWindow=16384, baseUrl="http://127.0.0.1:1")))))
    assert run("test", code=2)["code"] == "DuplicateBinding"
    config.write_text(json.dumps(dict(model="fixture/chat")))
    record.write_text(json.dumps(frames("invalid")[:-1]))
    assert run("test", code=2)["code"] == "Interrupted"
    print("Registered provider, cancellation, restart, conflicts and incomplete responses OK")


if __name__ == "__main__":
    with TemporaryDirectory() as temp:
        test(Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii-registered").resolve(), Path(temp))
