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
        self.options = dict(id="00000000000070008000000000000001", model="demo/main", durable=options.pop("durable", True), **options)
        self.clock = 0
        self.hold_discovery = False
        self.lose_receipt = False
        self.reject_output = False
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
        if tag == "loaded":
            del item["timestamp"]
        rows = []
        for _ in range(30):
            response = self.send(input=item)
            if "error" in response:
                return rows + [response]
            actions = []
            for row in response["outputs"]:
                if "event" in row:
                    rows.append(row["event"])
                elif row["effect"]["type"] == "commit" or (row["effect"]["type"] == "discover" and not self.hold_discovery):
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
                if self.reject_output and any(f["kind"] == "output" for f in action["attachments"]):
                    self.reject_output = False
                    item = dict(type="commit_failed", ticket=action["ticket"], kind="output_unavailable")
                    continue
                assert action["position"]["segment"] == 1
                assert action.get("expected") == (self.state and json.loads(self.state)["position"])
                self.history += action["history"]
                assert int(action["position"]["offset"]) == len(self.history.encode())
                self.state = action["state"]
                if self.stop_after_publish(action):
                    return rows
                receipt = dict(expected=action.get("expected"), position=action["position"], ticket=action["ticket"])
                item = dict(type="committed", **receipt)
                if self.lose_receipt:
                    self.lose_receipt = False
                    reply = self.send(input=dict(type="commit_failed", ticket=action["ticket"], kind="unknown"))
                    request, = reply["outputs"]
                    load = request["effect"]
                    assert load["type"] == "load" and load["verify"]["history"] == action["history"]
                    assert load["verify"]["state"] == action["state"]
                    assert not self.send(input=item)["outputs"]
                    item = dict(type="loaded", ticket=load["ticket"], result=dict(type="verified", **receipt))
        raise AssertionError("unexpected commit loop")

    def stop_after_publish(self, commit):
        """Fault-injection point between durable publication and acknowledgement."""
        return False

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
        if not reply["outputs"]:
            return []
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
    external = [dict(name="demo.find", description="Find", inputSchema={"type": "object"})]
    for mode in ("resume", "disable", "withdraw"):
        h = Host(program, hooks={"beforeToolCall": True}, externalTools=external)
        try:
            script = call("execute", code="try {return await tools.demo.find({})} catch(e) {return e.code}")
            parent = find(h.finish(h.start(), content=[script]), "hook")
            proceed = dict(type="proceed")
            ticket = find(h.step("hook_resolved", ticket=parent["call"]["ticket"], action=proceed), "hook")["call"]["ticket"]
            change = dict(type="replace_bindings", externalTools=[], offlineNamespaces=["demo"])
            assert not h.send(input=change)["outputs"]
            rows = h.step("hook_resolved", ticket=ticket, action=dict(type="proceed", value={"id": 42}))
            assert find(rows, "binding_required")["ticket"] == ticket
            assert not any(row["type"] in ("tool", "model", "turn_end") for row in rows)
            assert not h.step("resume_binding", ticket=ticket)
            if mode == "disable":
                rows = h.step("configure", disabledTools=["demo.find"])
            else:
                change.update(externalTools=external if mode == "resume" else [], offlineNamespaces=[])
                assert not h.send(input=change)["outputs"]
                rows = h.step("resume_binding", ticket=ticket)
            if mode == "resume":
                assert not any(row["type"] == "hook" for row in rows)
                tool = find(rows, "tool")
                assert tool["ticket"] == ticket and tool["arguments"] == {"id": 42}
            else:
                assert "unavailable" in json.dumps(find(rows, "model")["items"][-1])
            assert not h.step("resume_binding", ticket=ticket)
            record("binding-" + mode, True, "no duplicate dispatch")
        finally:
            h.close()

    for mode in ("direct", "nested", "discovery", "external", "execute"):
        h = Host(program, env=env, hooks={"beforeToolCall": True},
                 externalTools=[dict(name="demo.find", description="Find", inputSchema={"type": "object"})])
        try:
            target = "demo.find" if mode == "external" else "write"
            js = "try {await tools." + target + "({path:'x',content:'no'})} catch(e) {return e.code}"
            nested = mode in ("nested", "external")
            invocation = call("execute", code=js) if nested or mode == "execute" else call(target, path="x", content="no")
            hook = find(h.finish(h.start(), content=[invocation]), "hook")
            if nested:
                hook = find(h.step("hook_resolved", ticket=hook["call"]["ticket"], action={"type": "proceed"}), "hook")
            ticket = hook["call"]["ticket"]
            if mode == "discovery":
                h.hold_discovery = True
                request = find(h.step("hook_resolved", ticket=ticket, action={"type": "proceed"}), "discover")
                ticket = request["ticket"]
            if mode == "execute":
                target = "execute"
            h.lose_receipt = True
            rows = h.step("configure", disabledTools=[target])
            assert find(rows, "cancel")["id"] == ticket["id"]
            assert not any(r["type"] in ("tool", "hook", "discover") for r in rows)
            assert json.loads(h.state)["config"]["disabledTools"] == [target]
            req = find(rows, "model")
            assert target not in [d["name"] for d in req["tools"]]
            if mode == "discovery":
                assert not h.step("discovered", ticket=ticket, binding=request["binding"], result={"type": "found"})
            else:
                assert not h.step("hook_resolved", ticket=ticket, action={"type": "proceed"})
            assert "unavailable" in json.dumps(req["items"][-1])
            h.step("configure", clear=["disabledTools"])
            assert not h.step("hook_resolved", ticket=hook["call"]["ticket"], action={"type": "proceed"})
            h.finish(req, content=[text("done")])
            record("disable-" + mode, "write" in [d["name"] for d in h.start("again")["tools"]],
                   [r["type"] for r in rows])
        finally:
            h.close()

    h = Host(program, env=env, hooks={"beforeToolCall": True})
    try:
        calls = [call("read", path="a"), dict(call("glob", pattern="*"), id="101"), dict(call("read", path="b"), id="102")]
        hooks = [r["call"] for r in h.finish(h.start(), content=calls) if r["type"] == "hook"]
        rows = h.step("configure", disabledTools=["read"])
        assert [r["id"] for r in rows if r["type"] == "cancel"] == [c["ticket"]["id"] for c in hooks if c["name"] == "read"]
        assert not any(r["type"] in ("tool", "hook") for r in rows)
        remaining = find(h.restart(), "hook")
        assert remaining["call"] == hooks[1]
        ticket = remaining["call"]["ticket"]
        find(h.step("hook_resolved", ticket=ticket, action={"type": "proceed"}), "tool")
        model = find(h.step("tool_result", ticket=ticket, status="completed", output=[text("one")]), "model")
        statuses = [m["status"] for m in model["items"] if m["role"] == "tool_result"]
        record("disable-parallel-restore", statuses == ["failed", "completed", "failed"], statuses)
    finally:
        h.close()

    h = Host(program, env=env)
    try:
        model = h.start()
        h.step("configure", disabledTools=["write"])
        retry = find(h.restart(), "model")
        assert retry["tools"] == model["tools"]
        rows = h.finish(retry, content=[call("write", path="x", content="no")])
        assert not any(r["type"] == "tool" for r in rows)
        after = find(rows, "model")
        record("disable-retry", "write" not in [d["name"] for d in after["tools"]], after["configRevision"])
    finally:
        h.close()

    # Crash after the configuration reached storage but before local cancellation.
    h = Host(program, env=env, hooks={"beforeToolCall": True})
    try:
        pending = find(h.finish(h.start(), content=[call("write", path="x", content="no")]), "hook")
        action, = h.send(input=dict(type="configure", disabledTools=["write"], timestamp=9))["outputs"]
        proposal = action["effect"]
        assert proposal["type"] == "commit" and proposal["history"] == ""
        h.state = proposal["state"]
        replay = h.restart()
        assert not any(row["type"] in ("tool", "hook", "discover") for row in replay)
        assert not h.step("hook_resolved", ticket=pending["call"]["ticket"], action={"type": "proceed"})
        record("disable-before-receipt", "unavailable" in json.dumps(find(replay, "model")["items"][-1]),
               [row["type"] for row in replay])
    finally:
        h.close()

    h = Host(program, env=env, hooks={"afterToolCall": True})
    try:
        tool = find(h.finish(h.start(), content=[call("read", path="data")]), "tool")
        ticket = tool["ticket"]
        hook = find(h.step("tool_result", ticket=ticket, status="completed", output=[text("raw")]), "hook")
        assert hook["phase"] == "after"
        changed = h.step("configure", disabledTools=["read"])
        assert [r["type"] for r in changed] == ["committed"]
        assert find(h.restart(), "hook")["phase"] == "after"
        model = find(h.step("transformed", ticket=ticket, patch={"output": [text("filtered")]}), "model")
        result_message = model["items"][-1]
        record("disable-after", result_message["status"] == "completed" and
               result_message["content"] == [text("filtered")] and "read" not in [d["name"] for d in model["tools"]],
               result_message["status"])
    finally:
        h.close()

    h = Host(program, env=env, codeMode=True, disabledTools=["write"])
    try:
        h.step("configure", disabledTools=["read", "execute"])
        model = h.start()
        assert not {"read", "write", "execute"}.intersection(d["name"] for d in model["tools"])
        h.finish(model, content=[text("OK")])
        h.step("configure", disabledTools=[])
        model = h.start("again")
        names = [d["name"] for d in model["tools"]]
        record("host-disabled", "write" not in names and "read" in names and "execute" in names, names)
    finally:
        h.close()

    h = Host(program, modelOptions={"reasoning": "medium", "maxOutputTokens": 900})
    try:
        model = h.start()
        original = h.state
        invalid = h.step("configure", reasoning="high", clear=["reasoning"])
        assert invalid == [{"error": 3}] and h.state == original
        h.lose_receipt = True
        rows = h.step("configure", reasoning="high", reserveTokens=4000, keepRecentTokens=0)
        assert find(rows, "committed")["entries"] == []
        state = json.loads(h.state)
        assert state["config"] == {"revision": "1", "reasoning": "high", "reserveTokens": 4000, "keepRecentTokens": 0}
        assert state["execution"]["configRevision"] == "0"
        h.options["modelOptions"] = {"reasoning": "low", "maxOutputTokens": 500}
        retry = find(h.restart(), "model")
        assert retry["configRevision"] == "0" and retry["options"] == model["options"]
        h.finish(retry, content=[text("ok")])
        next_model = h.start("next")
        assert next_model["options"] == {"reasoning": "high", "maxOutputTokens": 500}
        h.step("configure", clear=["reasoning", "reserveTokens", "keepRecentTokens"])
        h.finish(next_model, content=[text("ok")])
        restored = h.start("restored")
        record("configure-restore", restored["options"]["reasoning"] == "low" and
               restored["configRevision"] == "2", restored["options"])
    finally:
        h.close()

    for case in ("ok", "mismatch", "refusal", "invalid", "incomplete"):
        h = Host(program, env=env, hooks={"beforeToolCall": True})
        try:
            model = h.start()

            def fragment(tag, **fields):
                return h.step("model_event", ticket=model["ticket"], data=dict(type=tag, **fields))

            part = "refusal" if case == "refusal" else "text"
            fragment("began", index=1, part="arguments", name="read")
            fragment("began", index=0, part=part)
            assert not fragment("delta", index=1, part="arguments", text='{"path":')
            fragment("ended", index=0, part=part, snapshot="visible")
            raw = '{"path":' if case == "invalid" else '{"path":"a"}'
            assert not fragment("ended", index=1, part="arguments", snapshot=raw)
            args = call("read", path="b" if case == "mismatch" else "a")
            rows = h.finish(model, status="incomplete" if case == "incomplete" else "completed",
                            content=[text("visible"), args])
            if case == "ok":
                ok = find(rows, "hook")["call"]["arguments"] == {"path": "a"}
            else:
                ok = find(rows, "turn_end")["status"] == "failed" and not any(r["type"] in ("hook", "tool") for r in rows)
            record("arguments-" + case, ok, [r["type"] for r in rows])
        finally:
            h.close()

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

    for name in ("read", "write"):
        h = Host(program, env=env, hooks={"afterToolCall": True})
        try:
            model = h.start()
            turn = json.loads(h.state)["execution"]["turn"]
            h.hold_discovery = True
            if name == "read":
                tool = find(h.finish(model, content=[call("read", path="a")]), "tool")
                rows = h.step("tool_result", ticket=tool["ticket"], status="completed", output=[text("RAW_FIXTURE")])
            else:
                rows = h.finish(model, content=[call("write", path="a", content="x")])
            request = find(rows, "discover")
            h.lose_receipt = True
            rows = h.step("cancel", turn=turn)
            revoked = find(rows, "cancel")
            late = h.step("discovered", binding=request["binding"], ticket=request["ticket"], result={"type": "found"})
            record("cancel-" + name + "-discovery", revoked["id"] == request["ticket"]["id"] and not late and
                   "RAW_FIXTURE" not in h.history and not any(r["type"] in ("tool", "hook") for r in rows),
                   [r["type"] for r in rows])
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

    h = Host(program, env=env, hooks={"afterToolCall": True})
    try:
        model = h.start()
        turn = json.loads(h.state)["execution"]["turn"]
        calls = [call("read", path="a"), dict(call("read", path="b"), id="101")]
        tools = [r["ticket"] for r in h.finish(model, content=calls) if r["type"] == "tool"]
        first, second = tools
        raw = dict(status="completed", output=[text("RAW_FIXTURE")], details={"note": "RAW_FIXTURE"},
                   structuredOutput={"value": "RAW_FIXTURE"}, usage={"input": 42})
        find(h.step("tool_result", ticket=first, **raw), "hook")
        cancels = h.step("cancel", turn=turn)
        ids = [r["id"] for r in cancels if r["type"] == "cancel"]
        assert not h.step("cancel", turn=turn)
        assert not h.step("transformed", ticket=first, patch={})
        rows = h.step("tool_result", ticket=second, **raw)
        assert find(rows, "turn_end")["status"] == "cancelled"
        assert not h.restart()
        request = h.start("after-cancel")
        results = [m for m in request["items"] if m["role"] == "tool_result"]
        record("parallel-cancel-restore", ids == [first["id"], second["id"]] and len(results) == 2 and
               "RAW_FIXTURE" not in json.dumps(request) and "RAW_FIXTURE" not in h.history and
               all(m["status"] == "completed" and m["usage"]["input"] == 42 and
                   m["diagnostics"][0]["code"] == "hook_failed" for m in results), ids)
    finally:
        h.close()

    h = Host(program, env=env, hooks={"afterToolCall": True})
    try:
        ticket = find(h.finish(h.start(), content=[call("read", path="a")]), "tool")["ticket"]
        find(h.step("tool_result", ticket=ticket, **raw), "hook")
        find(h.restart(), "hook")
        rows = h.step("transformed", ticket=ticket, patch=None)
        result_message = find(rows, "model")["items"][-1]
        record("failed-transform-restore", "RAW_FIXTURE" not in json.dumps(rows) and
               result_message["status"] == "completed" and result_message["usage"]["input"] == 42 and
               result_message["diagnostics"][0]["code"] == "hook_failed", result_message["status"])
    finally:
        h.close()

    h = Host(program, env=env)
    try:
        model = h.start()
        schemas = {tool["name"]: tool["inputSchema"] for tool in model["tools"]}
        limit = schemas["read"]["properties"]["limit"]
        assert schemas["read"]["required"] == ["path"]
        assert limit["minimum"] == 1 and limit["maximum"] == 2000
        assert schemas["read"]["properties"]["offset"]["minimum"] == 1
        for name in ("glob", "grep"):
            props = schemas[name]["properties"]
            assert props["offset"]["minimum"] == 0 and props["limit"]["type"] == "integer"
            assert props["limit"]["minimum"] == 1 and props["limit"]["maximum"] == 200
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

    h = Host(program, env=env)
    try:
        model = h.start()
        for name, args in (("read", dict(path="a", offset=0)), ("read", dict(path="a", limit=2001)),
                           ("glob", dict(pattern="*", limit=None)), ("grep", dict(pattern="x", limit=201))):
            rows = h.finish(model, content=[call(name, **args)])
            assert not any(r["type"] == "tool" for r in rows)
            model = find(rows, "model")
            assert model["items"][-1]["diagnostics"][0]["code"] == "invalid_arguments"
        accepted = find(h.finish(model, content=[call("read", path="a", offset=1, limit=2000)]), "tool")
        record("page-bounds", accepted["arguments"]["limit"] == 2000, accepted["arguments"])
    finally:
        h.close()

    failure = dict(status="failed", failure=dict(kind="network", message="offline"))
    h = Host(program)
    try:
        model = h.start()
        h.lose_receipt = True
        rows = h.finish(model, **failure)
        timer = find(rows, "timer")
        totals = json.loads(h.state)["usage"]
        assert totals["incompleteTokens"] and totals["incompleteCost"]
        record("unknown-retry-usage", *usage(rows, "failed"))
        turn = json.loads(h.state)["execution"]["turn"]
        rows = h.step("cancel", turn=turn)
        assert not h.step("wake", ticket=timer["ticket"])
        attempts = [r["status"] for r in map(json.loads, h.history.splitlines()) if r["type"] == "usage"]
        record("cancel-conversation-timer", attempts == ["failed"] and json.loads(h.state)["usage"] == totals,
               attempts)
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
                find(h.step("configure", binding=dict(ref="demo/small", contextWindow=8192)), "committed")
                h.finish(summary, content=[text("OLD_MODEL_SUMMARY")])
                record(case, "OLD_MODEL_SUMMARY" not in h.history, json.loads(h.state)["compaction"])
            else:
                h.finish(summary, content=[text("summary")])
                query = find(h.step("prompt", requestId="task", content=[text("task")]), "load")
                result_error = {"type": "failed"}
                wrong = dict(query["ticket"], attempt=query["ticket"]["attempt"] + 1)
                assert not h.step("loaded", ticket=wrong, result=result_error)
                rows = h.step("loaded", ticket=query["ticket"], result=result_error)
                assert not h.step("loaded", ticket=query["ticket"], result=result_error)
                again = find(h.step("prompt", requestId="task", content=[text("task")]), "load")
                assert again["ticket"] != query["ticket"]
                found = h.step("loaded", ticket=again["ticket"], result={"type": "lookup", "value": None})
                record(case, len(rows) == 1 and find(rows, "input_rejected")["kind"] == "storage" and
                       find(found, "model")["purpose"] == "conversation", rows)
        finally:
            h.close()
    for switch_back in (False, True):
        h = Host(program, contextWindow=32768)
        try:
            h.finish(h.start(), content=[text("initial")])
            summary = find(h.step("compact", keepRecentTokens=0), "model")
            if switch_back:
                h.step("configure", binding=dict(ref="demo/other", contextWindow=32768))
            h.step("configure", binding=dict(ref="demo/main", contextWindow=32768))
            h.lose_receipt = True
            rows = h.finish(summary, content=[text("CANDIDATE")], usage={"input": 123})
            status = find(rows, "compaction_end")["value"]
            assert json.loads(h.state)["usage"]["input"] == 123
            record("changed-back" if switch_back else "same-summary-binding",
                   ("CANDIDATE" in h.history) != switch_back and
                   status == ("failed" if switch_back else "completed"), status)
        finally:
            h.close()

    for action in ("wake", "cancel", "restart", "invalidate"):
        h = Host(program, contextWindow=32768)
        try:
            h.finish(h.start(), content=[text("answer")])
            summary = find(h.step("compact", keepRecentTokens=0), "model")
            h.lose_receipt = True
            wait = h.finish(summary, **failure)
            timer = find(wait, "timer")
            ticket = timer["ticket"]
            assert ticket == dict(summary["ticket"], attempt=2)
            assert not h.step("wake", ticket=ticket)
            assert not h.finish(summary, content=[text("STALE")])
            assert not h.finish(timer, content=[text("PREMATURE")])
            for key in ("first", "second"):
                find(h.step("prompt", requestId=key, content=[text(key)]), "input_accepted")
            if action == "invalidate":
                find(h.step("configure", binding=dict(ref="demo/small", contextWindow=8192)), "committed")
            h.clock = timer["dueMs"] - 1
            if action == "cancel":
                rows = h.step("cancel_compaction", id=summary["ticket"]["id"])
                assert find(rows, "cancel")["attempt"] == 2
                assert not h.step("cancel_compaction", id=summary["ticket"]["id"])
            elif action == "restart":
                rows = h.restart()
                assert not any(r["type"] in ("timer", "input_accepted", "compaction_start") for r in rows)
            else:
                h.lose_receipt = True
                rows = h.step("wake", ticket=ticket)
                if action == "wake":
                    retry = find(rows, "model")
                    assert retry["ticket"] == ticket and retry["items"] == summary["items"]
                    assert not any(r["type"] == "compaction_start" for r in rows)
                    assert not h.step("wake", ticket=ticket)
                    h.lose_receipt = True
                    rows = h.finish(retry, content=[text("NEW_SUMMARY")])
                    assert find(rows, "retry_end")["attempt"] == 2
            assert not h.step("wake", ticket=ticket)
            req = find(rows, "model")
            assert req["purpose"] == "conversation"
            if action == "invalidate":
                assert req["model"] == "demo/small"
            attempts = [e["status"] for e in map(json.loads, h.history.splitlines()) if e["type"] == "usage"]
            record("summary-timer-" + action, attempts == (["failed", "completed"] if action == "wake" else ["failed"])
                   and ("NEW_SUMMARY" in h.history) == (action == "wake") and
                   [m["content"][0]["text"] for m in req["items"][-2:]] == ["first", "second"], attempts)
        finally:
            h.close()

    h = Host(program)
    try:
        h.finish(h.start(), content=[text("initial")])
        summary = find(h.step("compact", keepRecentTokens=0), "model")
        timer = find(h.finish(summary, **failure), "timer")
        before = h.history
        cleanup = h.restart()
        assert len(cleanup) == 1 and not find(cleanup, "committed")["entries"]
        assert not h.restart()
        h.clock = timer["dueMs"]
        record("standalone-double-restart", h.history == before and not h.step("wake", ticket=timer["ticket"])
               and json.loads(h.state)["execution"] is None, "no replay or extra usage")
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
        assert before["phase"] == "before" and "parent" not in before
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

    h = Host(program, codeMode=True, outputDirectory="/fixture")
    try:
        h.reject_output = True
        script = "text('HEAD'+'x'.repeat(60000)+'TAIL')"
        rows = h.finish(h.start(), content=[call("execute", code=script)])
        result_message = find(rows, "model")["items"][-1]
        head, marker, tail = result_message["content"]
        record("failed-output-attachment", not h.reject_output and result_message["status"] == "completed"
               and head["text"].startswith("HEAD") and tail["text"].endswith("TAIL")
               and "Could not save" in marker["text"] and "/fixture/" not in h.history
               and result_message["diagnostics"][0]["code"] == "output_unavailable", marker["text"])
    finally:
        h.close()

    for action in ("cancel", "fail"):
        h = Host(program, externalTools=external, hooks={"afterToolCall": True})
        try:
            model = h.start()
            turn = json.loads(h.state)["execution"]["turn"]
            js = "try {return await tools.demo.find({})} catch(e) {return 'caught'}"
            ticket = find(h.finish(model, content=[call("execute", code=js)]), "tool")["ticket"]
            child = find(h.step("tool_result", ticket=ticket, **raw), "hook")
            assert child["phase"] == "after" and child["parent"] != ticket["id"]
            if action == "cancel":
                rows = h.step("cancel", turn=turn)
                assert find(rows, "cancel")["id"] == ticket["id"]
                assert not h.step("transformed", ticket=ticket, patch={})
                record("nested-cancel", "RAW_FIXTURE" not in json.dumps(h.start("next")), ticket)
            else:
                parent = find(h.step("transformed", ticket=ticket, patch=None), "hook")
                assert parent["call"]["ticket"]["id"] == child["parent"] and "parent" not in parent
                rows = h.step("transformed", ticket=parent["call"]["ticket"], patch={})
                content = find(rows, "model")["items"][-1]["content"]
                record("nested-failed-transform", content == [text("caught")] and
                       "RAW_FIXTURE" not in json.dumps(rows), content)
        finally:
            h.close()

    h = Host(program, env=env, hooks={"beforeToolCall": True})
    try:
        rows = h.finish(h.start(), content=[text("No.")], refused=True)
        record("plain-refusal", find(rows, "turn_end")["status"] == "completed" and
               find(rows, "message_end")["message"]["content"] == [text("No.")], "text only")
        rows = h.finish(h.start("second"), content=[call("write", path="a", content="x")], refused=True)
        record("refusal-before-hook", find(rows, "turn_end")["status"] == "failed" and
               not any(r["type"] in ("hook", "tool") for r in rows), [r["type"] for r in rows])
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
