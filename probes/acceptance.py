"""Offline RFC checks against an installed C consumer. Report all mismatches before exiting."""
import argparse
import json
from pathlib import Path
import subprocess


def text(s):
    return {"type": "text", "text": s}


def call(name, **arguments):
    return {"type": "tool_call", "id": "100", "name": name, "arguments": arguments}


class Host:
    def __init__(self, program, **options):
        self.proc = subprocess.Popen([program], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.options = dict(id="00000000000070008000000000000001", model="demo/main", durable=True, **options)
        self.clock = 0
        self.history = ""
        self.state = None
        self.send(options=self.options)

    def send(self, **frame):
        raw = json.dumps(dict(wire=2, storage=1, **frame)) if frame else ""
        self.proc.stdin.write(raw + "\n")
        self.proc.stdin.flush()
        return json.loads(self.proc.stdout.readline())

    def close(self):
        self.proc.stdin.close()
        self.proc.stdout.close()
        assert self.proc.wait(timeout=5) == 0

    def step(self, tag, **fields):
        self.clock += 1
        item = dict(type=tag, timestamp=self.clock, **fields)
        rows = []
        for _ in range(30):
            response = self.send(input=item)
            if "error" in response:
                return rows + [response]
            actions = []
            for row in response["outputs"]:
                if "event" in row:
                    rows.append(row["event"])
                elif row["effect"]["type"] in ("commit", "discover"):
                    actions.append(row["effect"])
                else:
                    rows.append(row["effect"])
            if not actions:
                return rows
            action, = actions
            if action["type"] == "discover":
                item = dict(type="discovered", timestamp=self.clock, binding=action["binding"],
                            ticket=action["ticket"], result={"type": "found"})
            else:
                assert action["position"]["segment"] == 1
                assert action.get("expected") == (self.state and json.loads(self.state)["position"])
                self.history += action["history"]
                assert int(action["position"]["offset"]) == len(self.history.encode())
                self.state = action["state"]
                item = dict(type="committed", expected=action.get("expected"),
                            position=action["position"], ticket=action["ticket"])
        raise AssertionError("unexpected commit loop")

    def start(self, key="task"):
        return find(self.step("prompt", content=[text(key)], requestId=key), "model")

    def finish(self, model, **data):
        return self.step("model_event", ticket=model["ticket"], data=dict(type="finished", **data))

    def restart(self):
        self.send()
        self.send(options=self.options)
        load = find(self.step("restore"), "load")
        reply = self.send(input=dict(type="loaded", ticket=load["ticket"],
                                     result=dict(type="snapshot", state=self.state, segments=[self.history])))
        if "error" in reply:
            raise AssertionError(reply)
        c, = reply["outputs"]
        commit = c["effect"]
        assert commit["type"] == "commit"
        self.history += commit["history"]
        self.state = commit["state"]
        result = self.send(input=dict(type="committed", ticket=commit["ticket"],
                                      expected=commit["expected"], position=commit["position"]))
        return [r.get("event", r.get("effect")) for r in result["outputs"]]


def find(rows, tag):
    found = [r for r in rows if r.get("type") == tag]
    assert len(found) == 1, (tag, [r.get("type", r.get("error")) for r in rows])
    return found[0]


def usage(rows, status):
    entries = [entry for row in rows if row.get("type") == "committed" for entry in row["entries"]]
    actual = [(r["type"], r.get("status")) for r in entries]
    return actual.count(("usage", status)) == 1, actual


def check(program):
    result = []

    def record(label, ok, detail):
        result.append(ok)
        print("PASS" if ok else "GAP", label, json.dumps(detail, ensure_ascii=True))

    env = dict(id="fixture", cwd="/project", writable=True)
    h = Host(program, env=env, hooks={"beforeToolCall": True})
    try:
        model = h.start()
        turn = json.loads(h.state)["execution"]["turn"]
        hook = find(h.finish(model, content=[call("write", path="a", content="x")]), "hook")
        ticket = hook["call"]["ticket"]
        cancelled = h.step("cancel", turn=turn)
        record("cancel-before-hook", any(r.get("type") == "cancel" and r["id"] == ticket["id"]
                                        for r in cancelled), [r["type"] for r in cancelled])
        h.start("second")
        late = h.step("hook_resolved", ticket=ticket, action={"type": "proceed"})
        late += h.step("cancel", turn=turn)
        record("stale-turn", not late, late)
    finally:
        h.close()

    h = Host(program, env=env, hooks={"afterToolCall": True})
    try:
        model = h.start()
        turn = json.loads(h.state)["execution"]["turn"]
        tool = find(h.finish(model, content=[call("read", path="a")]), "tool")
        find(h.step("tool_result", ticket=tool["ticket"], status="completed",
                    output=[text("RAW_FIXTURE")]), "hook")
        h.step("cancel", turn=turn)
        next_model = h.start("next")
        raw = "RAW_FIXTURE" in json.dumps(next_model)
        record("cancel-after-hook", not raw, {"untransformedInNextRequest": raw})
    finally:
        h.close()

    h = Host(program, env=env)
    try:
        model = h.start()
        spec = next(tool for tool in model["tools"] if tool["name"] == "read")
        limit = spec["inputSchema"]["properties"]["limit"]
        reply = h.finish(model, content=[call("read", path="a", limit=None)])
        dispatched = any(r.get("type") == "tool" for r in reply)
        record("nullable-schema", ("null" in limit["type"]) == dispatched,
               {"schema": limit["type"], "nullDispatched": dispatched})
        for attempt in range(1, 6):
            assert find(reply, "tool")["ticket"]["attempt"] == attempt
            reply = h.restart()
        record("five-read-restarts", "restart_limit" in json.dumps(reply) and
               not any(r["type"] == "tool" for r in reply), [r["type"] for r in reply])
    finally:
        h.close()

    failure = dict(status="failed", failure=dict(kind="network", message="offline"))
    h = Host(program)
    try:
        model = h.start()
        rows = h.finish(model, **failure)
        find(rows, "timer")
        record("unknown-retry-usage", *usage(rows, "failed"))
    finally:
        h.close()
    h = Host(program)
    try:
        h.start()
        rows = h.restart()
        record("restore-usage", *usage(rows, "interrupted"))
    finally:
        h.close()
    h = Host(program)
    try:
        h.start()
        rows = h.step("cancel", turn=json.loads(h.state)["execution"]["turn"])
        record("cancel-usage", *usage(rows, "cancelled"))
    finally:
        h.close()

    for case in ("summary-backoff", "stale-summary", "lookup-failure"):
        h = Host(program, contextWindow=32768)
        try:
            h.finish(h.start(), content=[text("answer")])
            summary = find(h.step("compact", keepRecentTokens=0), "model")
            assert summary["purpose"] == "summary"
            if case == "summary-backoff":
                rows = h.finish(summary, **failure)
                record(case, any(r["type"] == "timer" for r in rows), [r["type"] for r in rows])
            elif case == "stale-summary":
                find(h.step("select_model", binding=dict(ref="demo/small", contextWindow=8192)), "committed")
                h.finish(summary, content=[text("OLD_MODEL_SUMMARY")])
                record(case, "OLD_MODEL_SUMMARY" not in h.history, json.loads(h.state)["compaction"])
            else:
                h.finish(summary, content=[text("summary")])
                query = find(h.step("prompt", requestId="task", content=[text("task")]), "load")
                reply = h.send(input=dict(type="loaded", ticket=query["ticket"], result={"type": "failed"}))
                record(case, "input_rejected" in json.dumps(reply), reply)
        finally:
            h.close()
    for action, code in (("skip", "skipped"), ("failed", "hook_failed")):
        h = Host(program, env=env, hooks={"beforeToolCall": True, "afterToolCall": True})
        try:
            hook = find(h.finish(h.start(), content=[call("edit", path="a", edits=[])]), "hook")
            rows = h.step("hook_resolved", ticket=hook["call"]["ticket"], action={"type": action, "value": "blocked"})
            message = find(rows, "model")["items"][-1]
            record("pre-" + action, message["status"] == "failed" and
                   message["diagnostics"][0]["code"] == code and
                   not any(r["type"] in ("tool", "hook") for r in rows), message["diagnostics"][0]["code"])
        finally:
            h.close()

    h = Host(program, env=env, hooks={"beforeToolCall": True, "afterToolCall": True})
    try:
        before = find(h.finish(h.start(), content=[call("read", path="a", limit="42")]), "hook")
        ticket = before["call"]["ticket"]
        decision = {"ticket": ticket, "action": {"type": "proceed", "value": {"path": "a", "limit": 42}}}
        tool = find(h.step("hook_resolved", **decision), "tool")
        record("repair", tool["ticket"] == ticket and tool["arguments"]["limit"] == 42, tool["arguments"])
        find(h.step("tool_result", ticket=ticket, status="completed", output=[text("original")]), "hook")
        late = h.step("hook_resolved", **decision)
        rows = h.step("transformed", ticket=ticket, patch={"output": [text("final")]})
        record("hook-phase", not late and find(rows, "model")["items"][-1]["content"] == [text("final")], late)
    finally:
        h.close()

    h = Host(program)
    try:
        model = h.start()
        rows = h.finish(model, content=[text("answer")])
        assert find(rows, "turn_end")["status"] == "completed"
        summary = find(h.step("compact", keepRecentTokens=0), "model")
        rows = h.finish(summary, status="failed", failure={"kind": "quota", "message": "no credit"},
                        usage={"input": 123})
        commits = find(rows, "committed")["entries"]
        record("summary-quota", len(commits) == 1 and commits[0]["type"] == "usage" and
               commits[0]["usage"]["input"] == 123 and json.loads(h.state)["usage"]["input"] == 123 and
               not any(r["type"] == "turn_end" for r in rows), [e["type"] for e in commits])
    finally:
        h.close()

    external = [dict(name=n, description="Use demo.find", inputSchema={"type": "object"})
                for n in ("demo.abc", "demo.find")]
    for case, js, expected, status in [
        ("microtasks", "for(let i=0;i<2000;i++) await Promise.resolve(); return 2000", "2000", "completed"),
        ("null", "return null", "null", "completed"),
        ("undefined", "return undefined", None, "completed"),
        ("cycle", "const a={}; a.a=a; return a", None, "failed"),
        ("search", "const m=search('demo.find').matches[0]; return [m.name,!!m.path,!!m.signature,!!m.description]",
         '["demo.find",true,true,true]', "completed"),
        ("recursive", "return await tools.execute({code:'return 0'})", None, "failed"),
    ]:
        h = Host(program, externalTools=external)
        try:
            rows = h.finish(h.start(), content=[call("execute", code=js)])
            message = find(rows, "model")["items"][-1]
            output = message["content"]
            record(case, message["status"] == status and output == ([] if expected is None else [text(expected)])
                   and not any(r["type"] in ("tool", "timer") for r in rows), [message["status"], output])
        finally:
            h.close()

    h = Host(program, externalTools=external)
    try:
        rows = h.finish(h.start(), content=[call("demo.find")])
        result_message = find(rows, "model")["items"][-1]
        record("direct-external", result_message["status"] == "failed" and
               not any(r["type"] == "tool" for r in rows), result_message["status"])
    finally:
        h.close()

    # Record emitted effects only. No tool is actually executed.
    for label, flags in (("incomplete-call", {"status": "incomplete"}),
                         ("refusal-with-call", {"refused": True})):
        h = Host(program, env=env)
        try:
            rows = h.finish(h.start(), content=[text("No."), call("write", path="a", content="x")], **flags)
            emitted = [r["name"] for r in rows if r.get("type") == "tool"]
            record(label, not emitted, {"emitted": emitted})
        finally:
            h.close()

    print(sum(result), "passed,", len(result) - sum(result), "gaps")
    return all(result)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("program", type=Path, nargs="?", default=Path("zig-out/bin/octoii-c-probe"))
    args = parser.parse_args()
    raise SystemExit(0 if check(args.program.resolve()) else 1)
