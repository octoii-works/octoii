"""Compare built-in tools through the native harness, Code Mode and cold restarts."""
from contextlib import closing
import json
from pathlib import Path
import sys

from acceptance import Host, call, find, text
from hook_recovery import ProcessHost


def tool(host, name, **arguments):
    invocation = dict(ticket=dict(id="9", attempt=1), name=name, arguments=arguments)
    return execute(host, invocation)


def execute(host, invocation):
    host.proc.stdin.write("@" + json.dumps(dict(file="fixture", call=invocation)) + "\n")
    host.proc.stdin.flush()
    result = json.loads(host.proc.stdout.readline())
    assert result["status"] == "completed", (invocation, result)
    return result


def posix_target(binary):
    env = dict(id="posix", cwd="/project", home="/home/test", writable=True, pathStyle="posix")
    with closing(Host(binary, env=env)) as host:
        # Backslashes and drive designators are ordinary characters on this target.
        names = [r"C:\work\one", r"\\server\share\two", r"~\three", "four"]
        for name in names:
            write = tool(host, "write", path="src/" + name, content=name)
            assert write["details"]["path"] == "/project/src/" + name
            assert tool(host, "read", path="src/" + name)["output"] == name
        tool(host, "write", path="src-neighbor/file", content="outside")
        found = tool(host, "glob", path="src", pattern="*")["structuredOutput"]
        assert found == dict(paths=sorted("/project/src/" + name for name in names)), found
        assert tool(host, "read", path="src/../config")["output"] == "fixture"
        assert tool(host, "write", path="~/x", content="home")["details"]["path"] == "/home/test/x"
        assert tool(host, "read", path="/home/test/x")["output"] == "home"


def windows_target(binary):
    env = dict(id="windows", cwd=r"C:\work", home=r"D:\home", writable=True, pathStyle="windows")
    with closing(Host(binary, env=env)) as host:
        for name, path in [
            ("relative.txt", r"C:\work\relative.txt"),
            (r"~\home.txt", r"D:\home\home.txt"),
            (r"E:\data\drive.txt", r"E:\data\drive.txt"),
            (r"\\host\share\unc.txt", r"\\host\share\unc.txt"),
        ]:
            write = tool(host, "write", path=name, content="before")
            assert write["details"]["path"] == path
            edit = tool(host, "edit", path=path, edits=[dict(old="before", new="after")])
            assert edit["structuredOutput"] == 1
            assert tool(host, "read", path=name)["output"] == "after"
            hits = tool(host, "grep", pattern="after", path=name, include="*.txt")["structuredOutput"]
            hit, = hits["matches"]
            assert hit["path"] == path and hit["text"] == "after"


ENV = dict(id="fixture", cwd="/project", writable=True, shell=dict(name="sh", binding="local"))
CASES = {
    "read": (dict(path="config"), dict(path="config", offset=0), dict(text="fixture")),
    "glob": (dict(pattern="*"), dict(pattern="*", limit=201), dict(paths=["/project/config"])),
    "grep": (dict(pattern="fix"), dict(pattern=""), dict(matches=[
        dict(path="/project/config", text="fixture", line=1, truncated=False)])),
    "write": (dict(path="config", content="new"), dict(path="config"), 3),
    "edit": (dict(path="config", edits=[dict(old="fixture", new="new")]), dict(path="config", edits=[]), 1),
    "shell": (dict(command="printf fixture"), dict(command="printf fixture", timeout=0),
              dict(output="fixture", exitCode=0, truncated=False)),
}


RETURNS = {
    "read": "{ text: string, nextOffset?: number } | Image",
    "glob": "{ paths: string[], nextOffset?: number }",
    "grep": "{ matches: unknown[], nextOffset?: number }",
    "write": "number",
    "edit": "number",
    "shell": "{ output: string, exitCode?: number, truncated: boolean, fullOutputPath?: string }",
}


def dispatch(host, name, args, scripted, count=1):
    request = host.start()
    definition, = [d for d in request["tools"] if d["name"] == name]
    assert f"- tools.{name}(...) -> {RETURNS[name]}" in request["instructions"].splitlines()
    safe = name in ("read", "grep", "glob")
    assert definition["executionMode"] == ("parallel" if safe else "sequential")
    assert definition["replay"] == ("safe" if safe else "unsafe")
    if scripted:
        expression = f"tools.{name}({json.dumps(args)})"
        if count == 2:
            expression = f"Promise.all([{expression},{expression}])"
        js = "try {return {value: await " + expression + "}} catch (e) {return {failure:e.code}}"
        calls = [call("execute", code=js)]
    else:
        calls = [dict(call(name, **args), id=str(i + 100)) for i in range(count)]
    rows = host.finish(request, content=calls)
    tools = [row for row in rows if row["type"] == "tool"]
    for item in tools:
        assert item["name"] == name and item["arguments"] == args
    return rows, tools


def result(rows):
    results = [item for item in find(rows, "model")["items"] if item["role"] == "tool_result"]
    only, = results
    return only


def parity(binary):
    for name, (valid, invalid, expected) in CASES.items():
        safe = name in ("read", "grep", "glob")
        for scripted in (False, True):
            with closing(ProcessHost(binary, env=ENV, codeMode=True)) as h:
                rows, tools = dispatch(h, name, invalid, scripted)
                assert not tools
                rejected = result(rows)
                if scripted:
                    assert json.loads(rejected["content"][0]["text"]) == dict(failure="invalid_arguments")
                else:
                    assert rejected["status"] == "failed" and rejected["diagnostics"][0]["code"] == "invalid_arguments"

            with closing(ProcessHost(binary, env=ENV, codeMode=True)) as h:
                _, tools = dispatch(h, name, valid, scripted, count=2)
                assert len(tools) == (2 if safe else 1), (name, scripted, tools)

            with closing(ProcessHost(binary, env=ENV, codeMode=True)) as h:
                _, (invocation,) = dispatch(h, name, valid, scripted)
                ticket = invocation["ticket"]
                reply = execute(h, {k: v for k, v in invocation.items() if k != "type"})
                assert type(reply["structuredOutput"]) is type(expected)
                assert reply["structuredOutput"] == expected
                assert reply["file"] == ("new" if name in ("edit", "write") else "fixture")
                rows = h.complete(ticket, reply["output"], structuredOutput=reply["structuredOutput"])
                delivered = result(rows)
                assert delivered["status"] == "completed"
                if scripted:
                    assert json.loads(delivered["content"][0]["text"]) == dict(value=expected)
                else:
                    assert delivered["content"] == [text(reply["output"])]

            with closing(ProcessHost(binary, env=ENV, codeMode=True)) as h:
                _, (invocation,) = dispatch(h, name, valid, scripted)
                # Force a durable boundary even for provisional read-only calls.
                h.step("prompt", content=[text("continue")])
                rows = h.restart()
                if safe:
                    assert find(rows, "tool") == dict(invocation, ticket=dict(invocation["ticket"], attempt=2))
                else:
                    assert not any(r["type"] == "tool" for r in rows)
                    stopped = result(rows)
                    if scripted:
                        assert json.loads(stopped["content"][0]["text"]) == dict(failure="interrupted")
                    else:
                        assert stopped["status"] == "interrupted"
                assert not h.complete(invocation["ticket"])
        print("PASS", name, "admission, scheduling, delivery and replay")


if __name__ == "__main__":
    program = Path(sys.argv[1]).resolve()
    for scenario in (posix_target, windows_target):
        scenario(program)
        print("PASS", sys.platform, scenario.__name__)
    parity(program)
