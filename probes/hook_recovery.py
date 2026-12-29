"""Cold restart tests for hooks, nested tools and durable execution logs."""
import json
from contextlib import closing
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from acceptance import Host, call, find, text

ENV = dict(id="shared", cwd="/work", writable=True)
BEFORE = dict(beforeToolCall=True)
AFTER = dict(afterToolCall=True)


def external(name="demo.apply", **fields):
    return dict(name=name, description="Fixture", inputSchema={"type": "object"}, **fields)


class ProcessHost(Host):
    """Keep only the durable bytes across replacement of the consumer process."""

    def __init__(self, program, **options):
        super().__init__(program, **options)
        self.program = program
        self.logs = {}
        self.store = None
        self.stop = None

    def stop_after_publish(self, commit):
        if part := commit.get("executionLog"):
            previous = self.logs.get(part["parent"], "")
            assert len(previous.encode()) == part["offset"]
            self.logs[part["parent"]] = previous + part["bytes"]
        if "codeStore" in commit:
            self.store = commit["codeStore"]
        if self.stop and self.stop(commit):
            self.stop = None
            return True
        return False

    def restart(self, *, stop=None, **options):
        assert self.stop is None, "requested fault boundary never reached"
        self.stop = stop
        self.close()
        self.proc = subprocess.Popen([self.program], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.options.update(options)
        self.send(options=self.options)
        request = find(self.step("restore"), "load")
        snapshot = dict(type="snapshot", state=self.state, segments=[self.history])
        state = json.loads(self.state)
        tool = (state.get("execution") or {}).get("tool") or {}
        if script := tool.get("script"):
            log = self.logs[tool["ticket"]["id"]]
            assert len(log.encode()) == script["offset"]
            snapshot["executionLog"] = log
        if state.get("codeStore"):
            assert self.store
            snapshot["codeStore"] = self.store
        rows = self.step("loaded", ticket=request["ticket"], result=snapshot)
        assert not any("error" in r for r in rows), rows
        return rows

    def script(self, code):
        return self.finish(self.start(), content=[call("execute", code=code)])

    def proceed(self, ticket, **changes):
        return self.step("hook_resolved", ticket=ticket, action=dict(type="proceed", **changes))

    def complete(self, ticket, value="done", **fields):
        return self.step("tool_result", ticket=ticket, status="completed", output=[text(value)], **fields)

    def messages(self):
        return [r["message"] for r in map(json.loads, self.history.splitlines()) if r.get("type") == "message"]

    def deliveries(self):
        return [r for log in self.logs.values() for r in map(json.loads, log.splitlines())
                if r["type"] == "delivery"]


def no_dispatch(rows):
    assert not any(r["type"] in ("tool", "hook", "discover") for r in rows), rows


def result(rows):
    no_dispatch(rows)
    item = find(rows, "model")["items"][-1]
    assert item["role"] == "tool_result"
    return item


def output(rows):
    item = result(rows)
    assert item["status"] == "completed", item
    return item["content"][0]["text"]


def pending_delivery(commit):
    return '"type":"delivery"' in commit.get("executionLog", {}).get("bytes", "")


def running_write(program):
    with closing(ProcessHost(program, env=ENV, hooks=BEFORE)) as h:
        hook = find(h.finish(h.start(), content=[call("write", path="before", content="old")]), "hook")
        ticket = hook["call"]["ticket"]
        h.hold_discovery = True
        final = dict(path="sub/after", content="new")
        first = find(h.proceed(ticket, value=final), "discover")
        rows = h.restart()
        second = find(rows, "discover")
        assert first["binding"] == second["binding"]
        assert not any(r["type"] in ("tool", "hook") for r in rows)
        running = find(h.step("discovered", ticket=second["ticket"], binding=second["binding"],
                              result=dict(type="found")), "tool")
        assert running["arguments"] == final and running["ticket"] == ticket
        item = result(h.restart())
        assert item["status"] == "interrupted" and item["callId"] == ticket["id"]
        assert not h.complete(ticket) and not h.proceed(ticket)
    with closing(ProcessHost(program, env=ENV, hooks=BEFORE)) as h:
        before = find(h.finish(h.start(), content=[call("read", path="before")]), "hook")
        ticket = before["call"]["ticket"]
        final = dict(path="after", limit=3)
        assert find(h.proceed(ticket, value=final), "tool")["arguments"] == final
        rows = h.restart()
        retried = find(rows, "tool")
        assert not any(r["type"] == "hook" for r in rows)
        assert retried["ticket"] == dict(ticket, attempt=2) and retried["arguments"] == final
        assert not h.proceed(ticket) and not h.complete(ticket)
        assert output(h.complete(retried["ticket"])) == "done"


def after_restart(program):
    for patch, code in [({"output": [text("filtered")]}, None), (None, "hook_failed")]:
        with closing(ProcessHost(program, env=ENV, hooks=AFTER)) as h:
            first = find(h.finish(h.start(), content=[call("write", path="file", content="text")]), "tool")
            ticket = first["ticket"]
            hook = find(h.complete(ticket, "RAW", usage=dict(input=42)), "hook")
            replay = h.restart()
            assert find(replay, "hook") == hook and not any(r["type"] == "tool" for r in replay)
            h.stop = lambda c: '"role":"tool_result"' in c["history"]
            assert not h.step("transformed", ticket=ticket, patch=patch)
            item = result(h.restart())
            assert item["status"] == "completed" and item["usage"]["input"] == 42
            assert "RAW" not in h.history
            if code:
                assert item["diagnostics"][0]["code"] == code
            else:
                assert item["content"] == [text("filtered")]
            assert not h.complete(ticket) and not h.step("transformed", ticket=ticket, patch={})


def lost_mcp_receipt(workspace, tool):
    """Dispatch to a stdio server that appends a record and drops the reply."""
    assert tool["name"] == "demo.issue.get"
    messages = [
        dict(id=1, method="initialize", params=dict(capabilities={}, protocolVersion="2025-11-25",
                                                   clientInfo=dict(name="fixture", version="1"))),
        dict(method="notifications/initialized"),
        dict(id=2, method="tools/call", params=dict(name="issue.get", arguments=tool["arguments"])),
    ]
    data = "".join(json.dumps(dict(jsonrpc="2.0", **m)) + "\n" for m in messages)
    proc = subprocess.run([sys.executable, str(Path(__file__).with_name("cli.py")), "--mcp", "--disconnect"],
                          cwd=workspace, input=data, text=True, capture_output=True, check=True, timeout=10)
    reply, = proc.stdout.splitlines()
    assert json.loads(reply)["id"] == 1 and (workspace / "sent").read_text().splitlines() == ["16"]


def cancelled_external(program):
    for mode in ("unsafe", "safe", "mixed"):
        tools = [external("demo.issue.get", executionMode="parallel"),
                 external("demo.find", executionMode="parallel", replay="safe")]
        calls = ["tools.demo['issue.get']({id:16})", "tools.demo.find({})"]
        if mode != "mixed":
            calls = [calls[int(mode == "safe")]]
        with TemporaryDirectory() as root, closing(ProcessHost(program, externalTools=tools)) as h:
            rows = h.script("await Promise.all([" + ",".join(calls) + "]);return 'unexpected'")
            children = [r for r in rows if r["type"] == "tool"]
            assert len(children) == len(calls)
            if mode != "safe":
                lost_mcp_receipt(Path(root), children[0])
            turn = json.loads(h.state)["execution"]["turn"]
            cancels = h.step("cancel", turn=turn)
            assert {r["id"] for r in cancels if r["type"] == "cancel"} == {c["ticket"]["id"] for c in children}
            rows = h.restart()
            no_dispatch(rows)
            assert find(rows, "turn_end")["status"] == "cancelled"
            before = h.history, h.state
            for child in children:
                assert not h.complete(child["ticket"])
            assert not h.restart()
            assert (h.history, h.state) == before
            item, = [m for m in h.messages() if m["role"] == "tool_result"]
            expected = "cancelled" if mode == "safe" else "interrupted"
            assert item["status"] == expected and item["diagnostics"][0]["code"] == expected
            assert h.history.count('"type":"turn_end"') == 1 and "unexpected" not in str(item)
            if mode != "safe":
                assert (Path(root) / "sent").read_text().splitlines() == ["16"]


def unsafe_intent(program):
    for dispatched in (False, True):
        with TemporaryDirectory() as root, closing(ProcessHost(program, externalTools=[external("demo.issue.get")])) as h:
            if not dispatched:
                h.stop = lambda c: '"stage":"running"' in c["state"]
            rows = h.script("try {return await tools.demo['issue.get']({id:16})} catch(e) {return e.code}")
            if dispatched:
                lost_mcp_receipt(Path(root), find(rows, "tool"))
            else:
                no_dispatch(rows)
            assert output(h.restart()) == "interrupted"
            delivery, = h.deliveries()
            assert delivery["failure"] == "interrupted" and delivery["status"] == "interrupted"
            assert "may have taken effect" in delivery["message"]
            marker = Path(root) / "sent"
            assert (marker.read_text().splitlines() if marker.exists() else []) == (["16"] if dispatched else [])


def offline_hook(program):
    with closing(ProcessHost(program, externalTools=[external()], hooks=BEFORE, codeMode=True)) as h:
        parent = find(h.script("try {return await tools.demo.apply({})} catch(e) {return e.code}"), "hook")
        child = find(h.proceed(parent["call"]["ticket"]), "hook")["call"]
        ticket = child["ticket"]
        for _ in range(2):
            rows = h.restart(externalTools=[], offlineNamespaces=["demo"])
            no_dispatch(rows)
            pending = find(rows, "binding_required")
            assert pending["ticket"] == ticket and pending["name"] == child["name"]
            assert not h.step("resume_binding", ticket=ticket)
        assert output(h.step("configure", disabledTools=[child["name"]])) == "unavailable"
        assert not h.proceed(ticket) and not h.complete(ticket)
        assert not h.step("resume_binding", ticket=ticket)


def repeated_write(program):
    with closing(ProcessHost(program, env=ENV, codeMode=True)) as h:
        js = "try {await tools.write({path:'file',content:'new'})} catch(e) {return e.code}"
        ticket = find(h.script(js), "tool")["ticket"]
        rows = h.restart(stop=pending_delivery)
        no_dispatch(rows)
        delivery, = h.deliveries()
        assert delivery["ticket"] == ticket and delivery["failure"] == "interrupted"
        assert output(h.restart()) == "interrupted"
        assert not h.complete(ticket)
        assert h.deliveries() == [delivery]


def transformed_delivery(program):
    definition = external(outputSchema={"type": ["string", "null"]})
    oversized = dict(structuredOutput="x" * (1024 * 1024 + 1))
    for patch, expected in [({}, "original"), (dict(structuredOutput=None), None),
                            (dict(structuredOutput="new"), "new"),
                            (oversized, "invalid_output")]:
        with closing(ProcessHost(program, externalTools=[definition], hooks=AFTER)) as h:
            js = """async function get() {
                try {return await tools.demo.apply({key:1})} catch(e) {return e.code}
            }
            return [await get(),await get()]"""
            first = find(h.script(js), "tool")
            ticket = first["ticket"]
            raw = find(h.complete(ticket, "raw", structuredOutput="original", usage={"input": 42}), "hook")
            assert raw["result"]["usage"]["input"] == 42
            h.stop = pending_delivery
            assert not h.step("transformed", ticket=ticket, patch=patch)
            rows = h.restart()
            second = find(rows, "tool")
            assert not any(r["type"] == "hook" for r in rows)
            assert first["name"] == second["name"] and first["arguments"] == second["arguments"]
            assert first["ticket"]["id"] != second["ticket"]["id"]
            assert not h.step("transformed", ticket=ticket, patch={"structuredOutput": "late"})
            assert not h.complete(ticket)
            second_ticket = second["ticket"]
            find(h.complete(second_ticket, "raw", structuredOutput="original"), "hook")
            parent = find(h.step("transformed", ticket=second_ticket, patch={"structuredOutput": "changed"}), "hook")
            assert parent["call"]["name"] == "execute"
            rows = h.step("transformed", ticket=parent["call"]["ticket"], patch={})
            assert json.loads(output(rows)) == [expected, "changed"]
            a, b = h.deliveries()
            assert a["status"] == "completed" and a["ticket"] == ticket and b["ticket"] == second_ticket
            if expected == "invalid_output":
                assert a["failure"] == expected and "value" not in a
            else:
                assert json.loads(a["value"]) == expected

    # Verify that invalid replacement data withholds the real content but keeps billing.
    with closing(ProcessHost(program, env=ENV, hooks=AFTER)) as h:
        ticket = find(h.finish(h.start(), content=[call("read", path="file")]), "tool")["ticket"]
        find(h.complete(ticket, "private", usage={"input": 42}), "hook")
        item = result(h.step("transformed", ticket=ticket, patch=oversized))
        assert item["diagnostics"][0]["code"] == "invalid_output" and "private" not in h.history
        assert item["status"] == "completed" and item["usage"]["input"] == 42


def namespace_hooks(program):
    definitions = [external("alpha.lookup"), external("beta.lookup")]
    with closing(ProcessHost(program, externalTools=definitions, hooks=BEFORE)) as h:
        js = "const name='beta'; return [await tools.alpha.lookup({}),await tools[name].lookup({})]"
        parent = find(h.script(js), "hook")
        alpha = find(h.proceed(parent["call"]["ticket"]), "hook")["call"]
        assert alpha["name"] == "alpha.lookup"
        find(h.proceed(alpha["ticket"]), "tool")
        beta = find(h.complete(alpha["ticket"], "A"), "hook")["call"]
        assert beta["name"] == "beta.lookup"
        replay = h.restart(externalTools=list(reversed(definitions)))
        assert find(replay, "hook")["call"] == beta and not any(r["type"] == "tool" for r in replay)
        tool = find(h.proceed(beta["ticket"]), "tool")
        assert tool["name"] == "beta.lookup"
        assert json.loads(output(h.complete(tool["ticket"], "B"))) == ["A", "B"]
        assert [r["call"]["name"] for r in h.deliveries()] == ["alpha.lookup", "beta.lookup"]


def default_replay(program):
    with closing(ProcessHost(program, externalTools=[external()])) as h:
        first = h.start()
        assert [d["name"] for d in first["tools"]] == ["execute"]
        denied = h.finish(first, content=[call("demo.apply")])
        assert result(denied)["status"] == "failed"
        js = """const invoke=async i=>{try{return await tools.demo.apply({i})}catch(e){return e.code}};
                return await Promise.all([invoke(1),invoke(2)])"""
        rows = h.finish(find(denied, "model"), content=[dict(call("execute", code=js), id="101")])
        first = find(rows, "tool")
        assert first["arguments"] == {"i": 1}
        second = find(h.restart(), "tool")
        assert second["arguments"] == {"i": 2} and second["ticket"] != first["ticket"]
        assert json.loads(output(h.complete(second["ticket"], "second"))) == ["interrupted", "second"]

    for initial, current in [("unsafe", "safe"), ("safe", "unsafe"), ("safe", None), ("safe", "missing")]:
        for committed in (False, True):
            with closing(ProcessHost(program, externalTools=[external(replay=initial)], codeMode=True)) as h:
                js = "try {return await tools.demo.apply({})} catch(e) {return e.code}"
                first = find(h.script(js), "tool")
                if committed:
                    h.stop = pending_delivery
                    h.complete(first["ticket"], "saved")
                tools = [] if current == "missing" else [external(replay=current) if current else external()]
                rows = h.restart(externalTools=tools)
                assert output(rows) == ("saved" if committed else "interrupted"), (initial, current, committed)
                assert not h.complete(first["ticket"])
                assert len(h.deliveries()) == 1


def store_publication(program):
    with closing(ProcessHost(program, externalTools=[external()])) as h:
        js = "await tools.demo.apply({}); store('count',(load('count')||0)+1);return load('count')"
        child = find(h.script(js), "tool")
        h.stop = lambda c: "codeStore" in c
        h.complete(child["ticket"])
        assert json.loads(h.store) == {"count": 1}
        assert output(h.restart()) == "1"
        assert not h.complete(child["ticket"])
        assert output(h.restart()) == "1" and json.loads(h.store) == {"count": 1}
        assert sum(m["role"] == "tool_result" for m in h.messages()) == 1


def progress_is_transient(program):
    def updates(host, ticket, chunks):
        for chunk in chunks:
            reply = host.send(input=dict(type="tool_progress", ticket=ticket, output=chunk))
            assert reply["outputs"] == [dict(event=dict(type="tool_update", ticket=ticket, output=chunk))]

    traces = []
    for chunks in (["temp", "orary"], ["temporary"], []):
        with closing(ProcessHost(program, externalTools=[external()])) as h:
            rows = h.script("return await tools.demo.apply({})")
            child = find(rows, "tool")
            ticket = child["ticket"]
            before = h.history, h.state
            updates(h, ticket, chunks)
            assert (h.history, h.state) == before
            finished = h.step("tool_result", ticket=ticket, status="completed", output=[])
            assert result(finished)["content"] == []
            assert h.deliveries()[0]["value"] == '""'
            assert "temporary" not in json.dumps(finished)
            traces.append((rows, finished, h.history, h.state, h.logs))
    assert traces[0] == traces[1] == traces[2]

    with closing(ProcessHost(program, externalTools=[external()])) as h:
        js = "try {return await tools.demo.apply({})} catch(e) {return e.code}"
        ticket = find(h.script(js), "tool")["ticket"]
        updates(h, ticket, ["looks successful"])
        assert output(h.restart()) == "interrupted"
        assert "looks successful" not in h.history and not h.complete(ticket)


def unavailable_output(program):
    with closing(ProcessHost(program, externalTools=[external(outputSchema={"type": "object"})])) as h:
        js = "try {return await tools.demo.apply({})} catch(e) {return e.code}"
        ticket = find(h.script(js), "tool")["ticket"]
        h.stop = pending_delivery
        h.complete(ticket, "do not use this as a fallback")
        delivery, = h.deliveries()
        assert delivery["status"] == "completed" and delivery["failure"] == "invalid_output"
        assert output(h.restart()) == "invalid_output"
        assert not h.complete(ticket) and h.deliveries() == [delivery]

    env = dict(ENV, shell=dict(name="sh", binding="local"))
    with closing(ProcessHost(program, env=env, codeMode=True)) as h:
        child = find(h.script("return (await tools.shell({command:'exit 7'})).exitCode"), "tool")
        h.stop = pending_delivery
        h.step("tool_result", ticket=child["ticket"], status="failed", output=[text("exit 7")],
               structuredOutput=dict(exitCode=7, output="", truncated=False),
               diagnostics=[dict(severity="warn", message="host diagnostic")])
        delivery, = h.deliveries()
        assert delivery["status"] == "failed"
        assert json.loads(delivery["value"]) == dict(exitCode=7, output="", truncated=False)
        assert output(h.restart()) == "7"


def changed_policy(program):
    tools = [external("demo.first", executionMode="parallel", replay="unsafe"),
             external("demo.second", executionMode="parallel", replay="safe")]
    with closing(ProcessHost(program, externalTools=tools)) as h:
        js = """return await Promise.all([tools.demo.first({}).catch(e=>e.code),tools.demo.second({})])"""
        rows = h.script(js)
        first, second = [r for r in rows if r["type"] == "tool"]
        assert [first["name"], second["name"]] == ["demo.first", "demo.second"]
        resumed = h.restart(externalTools=[dict(tools[0], replay="safe"), tools[1]])
        retry = find(resumed, "tool")
        assert retry["name"] == "demo.second" and retry["ticket"] == dict(second["ticket"], attempt=2)
        assert not h.complete(first["ticket"])
        assert json.loads(output(h.complete(retry["ticket"], "ok"))) == ["interrupted", "ok"]


def admission_and_summary(program):
    with closing(ProcessHost(program, env=ENV, hooks=BEFORE)) as h:
        rows = h.finish(h.start(), content=[call("write", path="x", content="x" * (256 * 1024)),
                                            dict(call("read", path="ok"), id="101")])
        no_dispatch(rows)
        assert find(rows, "turn_end")["status"] == "failed"
    with closing(ProcessHost(program, env=ENV, hooks=BEFORE)) as h:
        rows = h.finish(h.start(), content=[call("missing")])
        assert result(rows)["diagnostics"][0]["code"] == "unavailable"
    with closing(ProcessHost(program, externalTools=[external()])) as h:
        req = h.start()
        assert "Namespaces:" in req["instructions"]
        h.finish(req, content=[text("ok")])
        summary = find(h.step("compact", keepRecentTokens=0), "model")
        assert summary["purpose"] == "summary" and not summary["tools"]
        assert "Namespaces:" not in summary["instructions"] and "## codemode" not in summary["instructions"]
    with closing(ProcessHost(program, externalTools=[external()])) as h:
        h.step("configure", disabledTools=["execute"])
        req = h.start()
        assert not req["tools"] and "Namespaces:" not in req["instructions"] and "## codemode" not in req["instructions"]


def locked_environment(program):
    def reject(host):
        assert host.send(input=dict(type="replace_env", env=dict(ENV, id="other"))) == {"error": 4}

    with closing(ProcessHost(program, env=ENV)) as h:
        h.hold_discovery = True
        query = find(h.step("prompt", content=[text("start")]), "discover")
        reject(h)
        first = find(h.step("discovered", ticket=query["ticket"], binding=query["binding"],
                            result=dict(type="found")), "model")
        reject(h)
        h.stop = lambda c: '"type":"turn_end"' in c["history"]
        h.finish(first, content=[text("done")])
        assert h.stop is None
        reject(h)
        assert not h.restart()
        summary = find(h.step("compact", keepRecentTokens=0), "model")
        reject(h)
        assert find(h.finish(summary, content=[text("recap")]), "compaction_end")["value"] == "completed"
        resumed = find(h.step("prompt", content=[text("next")]), "discover")
        assert resumed["binding"] == query["binding"]


def readonly_discovery(program):
    with closing(ProcessHost(program, env=dict(ENV, writable=False), durable=False, codeMode=True)) as h:
        h.hold_discovery = True
        initial = find(h.step("prompt", content=[text("first turn")]), "discover")
        first = h.step("discovered", ticket=initial["ticket"], binding=initial["binding"],
                       result=dict(type="found",
                                   instructions=[dict(path="/work/AGENTS.md", content="root rule")],
                                   skills=[dict(name="fixture", description="fixture skill",
                                                path="/work/.octoii/skills/fixture/SKILL.md")]))
        model = find(first, "model")
        assert "root rule" in model["instructions"] and "fixture skill" in model["instructions"]
        assert {d["name"] for d in model["tools"]} == {"read", "grep", "glob", "execute"}
        assert not any(r["type"] == "tool_start" for r in first)
        script = h.finish(model, content=[call("execute", code="return Object.keys(tools).sort()")])
        assert json.loads(output(script)) == ["glob", "grep", "read"]
        h.finish(find(script, "model"), content=[text("done")])
        second = h.start("second")
        read = find(h.finish(second, content=[call("read", path="sub/note")]), "tool")
        check = h.complete(read["ticket"], "file")
        query = find(check, "discover")
        assert query["query"] == dict(type="paths", value=["sub/note"]), query
        rows = h.step("discovered", ticket=query["ticket"], binding=query["binding"],
                      result=dict(type="found", instructions=[dict(path="/work/sub/AGENTS.md", content="child rule")]))
        next_model = find(rows, "model")
        assert all(rule in next_model["instructions"] for rule in ("root rule", "child rule", "fixture skill"))
        results = [r for r in next_model["items"] if r["role"] == "tool_result"]
        assert [r["name"] for r in results] == ["execute", "read"]
        assert results[-1]["callId"] == read["ticket"]["id"]
        for r in rows:
            assert r["type"] != "tool_start"
            for entry in r.get("entries", []):
                msg = entry.get("message", {})
                if msg.get("role") == "tool_result":
                    assert msg["name"] == "read"


if __name__ == "__main__":
    program = Path(sys.argv[1]).resolve()
    for case in (running_write, after_restart, cancelled_external, unsafe_intent, offline_hook, repeated_write,
                 transformed_delivery, namespace_hooks, default_replay, store_publication,
                 progress_is_transient, unavailable_output, changed_policy, admission_and_summary,
                 locked_environment, readonly_discovery):
        case(program)
        print("PASS", case.__name__)
