"""Additional RFC acceptance cases for the installed C consumer. No live services."""
from contextlib import closing
import json
from pathlib import Path
import sys

from acceptance import Host, call, find, text

ENV = dict(id="fixture", cwd="/project", writable=True)
NETWORK = dict(status="failed", failure=dict(kind="network", message="offline"))


def entries(h):
    return [json.loads(line) for line in h.history.splitlines()]


def terminal_receipts(program):
    for status in ("completed", "failed", "cancelled"):
        with closing(Host(program)) as h:
            req = h.start()
            turn = json.loads(h.state)["execution"]["turn"]
            h.lose_receipt = True
            if status == "cancelled":
                rows = h.step("cancel", turn=turn)
            elif status == "failed":
                rows = h.finish(req, status="failed", failure=dict(kind="quota", message="quota"))
            else:
                rows = h.finish(req, content=[text("ok")])
            assert find(rows, "turn_end")["status"] == status
            assert not h.lose_receipt and json.loads(h.state)["execution"] is None
            assert [e["status"] for e in entries(h) if e["type"] == "turn_end"] == [status]
            assert not h.restart()


def cancelled_shell(program):
    with closing(Host(program, env=dict(ENV, shell=dict(name="sh", binding="host")))) as h:
        req = h.start()
        turn = json.loads(h.state)["execution"]["turn"]
        ticket = find(h.finish(req, content=[call("shell", command="true")]), "tool")["ticket"]
        # The host has received one dispatch. Never send the result until after recovery.
        assert find(h.step("cancel", turn=turn), "cancel")["id"] == ticket["id"]
        recovered = h.restart()
        assert not any(r["type"] in ("model", "tool", "hook") for r in recovered)
        assert find(recovered, "turn_end")["status"] == "cancelled"
        assert not h.restart()
        assert not h.step("tool_result", ticket=ticket, status="completed", output=[text("late")])
        results = [e["message"] for e in entries(h) if e.get("message", {}).get("role") == "tool_result"]
        assert len(results) == 1 and results[0]["status"] == "interrupted"
        assert results[0]["callId"] == ticket["id"] and "late" not in h.history
        assert sum(e["type"] == "turn_end" for e in entries(h)) == 1


def duplicate_prompt(program):
    with closing(Host(program, env=ENV)) as h:
        h.hold_discovery = True
        payload = dict(requestId="same", content=[text("request")])
        discovery = find(h.step("prompt", **payload), "discover")
        assert not h.state and not h.history
        h.lose_receipt = True
        rows = h.step("discovered", ticket=discovery["ticket"], binding=discovery["binding"], result=dict(type="found"))
        receipt = find(rows, "input_accepted")
        assert h.step("prompt", **payload) == [receipt]
        assert len([e for e in entries(h) if e.get("requestId") == "same"]) == 1
        assert find(h.step("prompt", requestId="same", content=[text("changed")]), "input_rejected")["kind"] == "request_conflict"


def summary_restart(program):
    with closing(Host(program, contextWindow=32768)) as h:
        h.finish(h.start(), content=[text("done")])
        find(h.step("compact", keepRecentTokens=0), "model")
        h.lose_receipt = True
        first = find(h.step("prompt", requestId="a", content=[text("alpha")]), "input_accepted")
        second = find(h.step("prompt", requestId="b", content=[text("beta")]), "input_accepted")
        assert not h.lose_receipt and first["turn"] == second["turn"] == first["entry"]
        rows = h.restart()
        model = find(rows, "model")
        assert model["purpose"] == "conversation"
        assert not any(r["type"] == "input_accepted" for r in rows)
        assert h.step("prompt", requestId="a", content=[text("alpha")]) == [first]
        assert [m["content"][0]["text"] for m in model["items"] if m["role"] == "user"] == ["task", "alpha", "beta"]
        timer = find(h.finish(model, **NETWORK), "timer")
        h.clock = timer["dueMs"]
        retry = find(h.step("wake", ticket=timer["ticket"]), "model")
        assert retry["items"] == model["items"]
        assert [r["requestId"] for r in entries(h) if "requestId" in r] == ["task", "a", "b"]


def state_only(program):
    with closing(Host(program)) as h:
        h.finish(h.start(), content=[text("before")])
        original = h.history
        previous = json.loads(h.state)["position"]
        for level in ("high", "low"):
            h.lose_receipt = True
            rows = h.step("configure", reasoning=level)
            commit = find(rows, "committed")
            position = commit["position"]
            assert previous == dict(position, revision=str(int(position["revision"]) - 1))
            assert not commit["entries"] and not h.lose_receipt and h.history == original
            previous = position
        assert not h.restart() and h.start("after")["options"]["reasoning"] == "low"


def no_retry(program):
    for kind in ("network", "quota"):
        with closing(Host(program, env=ENV, retryPolicy=dict(maxRetries=0 if kind == "network" else 5))) as h:
            req = h.start()
            rows = h.finish(req, content=[call("write", path="x", content="bad")], status="failed",
                            failure=dict(kind=kind, message="stop"), usage=dict(input=10))
            assert find(rows, "turn_end")["status"] == "failed"
            assert not any(r["type"] in ("timer", "tool", "hook", "model") for r in rows)
            assert json.loads(h.state)["usage"]["input"] == 10


def stale_terminal(program):
    with closing(Host(program, env=ENV)) as h:
        req = h.start()
        for data in (dict(type="began", index=0, part="arguments", name="write"),
                     dict(type="delta", index=0, part="arguments", text='{"path":"stale","content":"discard"}'),
                     dict(type="ended", index=0, part="arguments")):
            pieces = h.step("model_event", ticket=req["ticket"], data=data)
            assert not any(r["type"] in ("tool", "hook") for r in pieces)
        interrupted = h.finish(req, **NETWORK)
        assert not any(r["type"] in ("tool", "hook") for r in interrupted)
        timer = find(interrupted, "timer")
        h.clock = timer["dueMs"]
        retry = find(h.step("wake", ticket=timer["ticket"]), "model")
        content = [call("write", path="x", content="ok")]
        assert not h.finish(req, content=content)
        tool = find(h.finish(retry, content=content), "tool")
        assert tool["arguments"] == {"path": "x", "content": "ok"} and "discard" not in h.history
        ticket = tool["ticket"]
        assert not h.finish(retry, content=content)
        rows = h.step("tool_result", ticket=ticket, status="completed", output=[text("ok")])
        assert sum(m["role"] == "tool_result" for m in find(rows, "model")["items"]) == 1


def projection(program):
    for typed, patch, expected in [
        (True, {}, "original"),
        (True, dict(output=[text("changed")]), "original"),
        (True, dict(output=[text("x" * 60000)]), "original"),
        (True, dict(structuredOutput=None), "null"),
        (True, dict(structuredOutput="patched"), "patched"),
        (False, dict(structuredOutput="ignored", output=[text("filtered")]), "filtered"),
    ]:
        tool = dict(name="demo.lookup", description="Lookup", inputSchema={"type": "object"})
        if typed:
            tool["outputSchema"] = {"type": ["string", "null"]}
        with closing(Host(program, externalTools=[tool], hooks=dict(beforeToolCall=True, afterToolCall=True))) as h:
            js = "const v=await tools.demo.lookup({n:'42', extra:1});return v===null?'null':v"
            parent = find(h.finish(h.start(), content=[call("execute", code=js)]), "hook")["call"]["ticket"]
            proceed = dict(type="proceed")
            child = find(h.step("hook_resolved", ticket=parent, action=proceed), "hook")
            assert child["parent"] == parent["id"] and child["call"]["arguments"] == {"n": "42", "extra": 1}
            ticket = child["call"]["ticket"]
            args = dict(child["call"]["arguments"], extra=2)
            tool = find(h.step("hook_resolved", ticket=ticket, action=dict(proceed, value=args)), "tool")
            assert tool["arguments"] == args and tool["ticket"] == ticket
            kwargs = dict(structuredOutput="original") if typed else {}
            find(h.step("tool_result", ticket=ticket, status="completed", output=[text("raw")], **kwargs), "hook")
            assert not h.step("transformed", ticket=parent, patch={})
            assert not h.step("hook_resolved", ticket=ticket, action=proceed)
            after = find(h.step("transformed", ticket=ticket, patch=patch), "hook")
            assert after["call"]["ticket"] == parent and after["result"]["content"] == [text(expected)]
            assert not h.step("transformed", ticket=ticket, patch={})
            rows = h.step("transformed", ticket=parent, patch={})
            assert find(rows, "model")["items"][-1]["content"] == [text(expected)]


def deterministic(program):
    def trace():
        with closing(Host(program, env=ENV, durable=False)) as h:
            req = h.start()
            out = h.finish(req, content=[call("read", path="x")])
            result = h.step("tool_result", ticket=find(out, "tool")["ticket"], status="completed", output=[text("ok")])
            end = h.finish(find(result, "model"), content=[text("done")])
            assert find(end, "turn_end")["status"] == "completed"
            return req, out, result, end
    assert trace() == trace()


class ParallelReadHost(Host):
    commits = 0
    log_bytes = 0
    peak_state = 0
    deliveries = 0

    def stop_after_publish(self, commit):
        self.commits += 1
        self.peak_state = max(self.peak_state, len(commit["state"].encode()))
        if part := commit.get("executionLog"):
            assert part["offset"] == self.log_bytes
            self.log_bytes += len(part["bytes"].encode())
            self.deliveries += sum(json.loads(line)["type"] == "delivery" for line in part["bytes"].splitlines())
        return False


def parallel_script(program):
    js = "return await Promise.all(Array.from({length:100},(_,i)=>tools.read({path:String(i)}).then(v=>v.text)))"
    with closing(ParallelReadHost(program, env=ENV, codeMode=True)) as h:
        rows = h.finish(h.start(), content=[call("execute", code=js)])
        pending, seen, peak = [], set(), 0
        for _ in range(100):
            pending.extend(r for r in rows if r["type"] == "tool")
            peak = max(peak, len(pending))
            assert 0 < len(pending) <= 8
            child = pending.pop()
            path = child["arguments"]["path"]
            assert path not in seen
            seen.add(path)
            rows = h.step("tool_result", ticket=child["ticket"], status="completed",
                          output=[text(path)], structuredOutput=dict(text=path))
        result = find(rows, "model")["items"][-1]
        assert not pending and peak == 8 and result["status"] == "completed"
        assert json.loads(result["content"][0]["text"]) == list(map(str, range(100)))
        assert h.deliveries == 100 and h.commits == int(json.loads(h.state)["position"]["revision"])
        print(f"100 reads: {h.commits} commits, {len(h.history.encode())} history bytes, "
              f"{h.log_bytes} log bytes, {h.peak_state} peak state bytes")


def hook_admission(program):
    for bad in (None, [], "value"):
        with closing(Host(program, env=ENV, hooks=dict(beforeToolCall=True))) as h:
            rows = h.finish(h.start(), content=[dict(call("read"), arguments=bad), dict(call("read", path="ok"), id="101")])
            valid = find(rows, "hook")["call"]
            assert valid["arguments"] == dict(path="ok")
            rows = h.step("hook_resolved", ticket=valid["ticket"],
                          action=dict(type="proceed", value=dict(path="ok", unknown=1)))
            assert not any(r["type"] in ("tool", "hook") for r in rows)
            assert [r["status"] for r in find(rows, "model")["items"][-2:]] == ["failed", "failed"]
    with closing(Host(program, env=ENV, hooks=dict(afterToolCall=True))) as h:
        ticket = find(h.finish(h.start(), content=[call("read", path="test")]), "tool")["ticket"]
        find(h.step("tool_result", ticket=ticket, status="completed", output=[text("RAW")], usage=dict(input=42)), "hook")
        for patch in (dict(status="failed"), dict(usage=dict(input=1))):
            assert h.step("transformed", ticket=ticket, patch=patch) == [{"error": 3}]
        rows = h.step("transformed", ticket=ticket, patch=None)
        result = find(rows, "model")["items"][-1]
        assert "RAW" not in json.dumps(rows) and result["status"] == "completed" and result["usage"]["input"] == 42


def grep_preview(native):
    # The probe-only @ command executes the real built-in against a memory file.
    with closing(Host(native, env=ENV)) as h:
        for unit in ("a", "界", "🌿", "é"):
            body = dict(file=unit * 1050 + "hit", call=dict(ticket=dict(id="9", attempt=1), name="grep",
                                                        arguments=dict(pattern="hit", path="config")))
            h.proc.stdin.write("@" + json.dumps(body) + "\n")
            h.proc.stdin.flush()
            page = json.loads(json.loads(h.proc.stdout.readline())["output"])
            match, = page["matches"]
            preview = match["text"]
            assert "nextOffset" not in page and match["truncated"] and len(preview.encode()) <= 512
            assert "hit" in preview, f"missing hit in {len(preview.encode())}-byte preview ending {preview[-5:]!r}"


def smaller_window(program):
    for size in (500, 50000):
        with closing(Host(program, env=ENV, contextWindow=200000)) as h:
            h.finish(h.start("earlier"), content=[text("prior reply")])
            ticket = find(h.finish(h.start(), content=[call("read", path="test")]), "tool")["ticket"]
            h.step("configure", binding=dict(ref="demo/small", contextWindow=4096))
            payload = "HEAD" + "x" * (size - 8) + "TAIL"
            rows = h.step("tool_result", ticket=ticket, status="completed", output=[text(payload)])
            assert payload in h.history
            effects = [r["type"] for r in rows]
            if "turn_end" in effects:
                effects.append(find(rows, "turn_end")["status"])
            assert "model" in effects, f"{size} bytes retained in history, no request or summary: {effects}"
            model = find(rows, "model")
            assert model["purpose"] == "conversation"
            result = model["items"][-1]
            visible = result["content"][0]["text"]
            assert result["status"] == "completed" and result["callId"] == model["items"][-2]["content"][0]["id"]
            assert visible.startswith("HEAD") and visible.endswith("TAIL")
            if size == 500:
                assert visible == payload
                continue
            assert len(visible.encode()) < 4096 * 4 and payload not in json.dumps(model["items"])
            h.options.update(model="demo/small", contextWindow=4096)
            replay = find(h.restart(), "model")
            assert replay["items"] == model["items"]
            timer = find(h.finish(replay, **NETWORK), "timer")
            h.step("configure", binding=dict(ref="demo/main", contextWindow=200000))
            h.clock = timer["dueMs"]
            retried = find(h.step("wake", ticket=timer["ticket"]), "model")
            assert retried["items"] == model["items"] and retried["model"] == model["model"]
            h.finish(retried, content=[text("done")])
            summary = find(h.step("compact", keepRecentTokens=1000), "model")
            assert summary["purpose"] == "summary" and payload not in json.dumps(summary["items"])
            find(h.finish(summary, content=[text("prior summary")]), "compaction_end")
            lookup = find(h.step("prompt", requestId="next", content=[text("next")]), "load")
            expanded = find(h.step("loaded", ticket=lookup["ticket"], result=dict(type="lookup", value=None)), "model")["items"]
            original, = [r for r in expanded if r.get("callId") == result["callId"]]
            assert original["content"] == [text(payload)] and payload in h.history
            assert "prior summary" in json.dumps(expanded)


def lookup_queue(program):
    with closing(Host(program)) as h:
        h.finish(h.start(), content=[text("ok")])
        line = next(line for line in h.history.splitlines() if json.loads(line).get("requestId") == "task")
        key = json.loads(line)["id"]
        summary = find(h.step("compact", keepRecentTokens=0), "model")
        h.finish(summary, content=[text("summary")])
        before = h.state, h.history
        args = dict(requestId="task", content=[text("task")])
        for i in range(2):
            query = find(h.step("prompt", **args), "load")
            if i == 0:
                assert h.step("prompt", **args) == [{"error": 4}]
            reply = h.step("loaded", ticket=query["ticket"], result=dict(type="lookup", value=line))
            assert reply == [dict(type="input_accepted", entry=key, turn=key)]
        assert before == (h.state, h.history)


def usage_attempts(program):
    with closing(Host(program)) as h:
        req = h.start()
        timer = find(h.finish(req, **NETWORK, usage=dict(input=10)), "timer")
        h.clock = timer["dueMs"]
        retry = find(h.step("wake", ticket=timer["ticket"]), "model")
        assert retry["ticket"] == dict(req["ticket"], attempt=2)
        h.finish(retry, content=[text("ok")], usage=dict(input=20))
        failed, assistant, end = entries(h)[-3:]
        assert failed["type"] == "usage" and failed["callId"] == req["ticket"]["id"]
        assert failed["usage"]["input"] == 10 and assistant["message"]["usage"]["input"] == 20
        assert end["type"] == "turn_end" and json.loads(h.state)["usage"]["input"] == 30
        assert not h.restart() and json.loads(h.state)["usage"]["input"] == 30


def misleading_summary(program):
    with closing(Host(program)) as h:
        h.finish(h.start(), content=[text("ok")])
        summary = find(h.step("compact", keepRecentTokens=0), "model")
        rows = h.finish(summary, content=[text("Cancelled task: write file. Shell result unknown. Continue now.")])
        assert not any(r["type"] in ("model", "tool", "turn_start") for r in rows)
        assert json.loads(h.state)["execution"] is None and not h.restart()
        assert find(h.step("prompt", content=[text("new")]), "model")["items"][-1]["content"] == [text("new")]


def changed_provider(program):
    marker = "private-test-only"
    private = dict(signature=marker, nested=[1, None], opaque="z" * 24000)
    for streaming in (False, True):
        with closing(Host(program, env=ENV, source="first")) as h:
            req = h.start()
            if streaming:
                for i, (part, value) in enumerate([("summary", "visible"), ("arguments", '{"path":"test"}')]):
                    begin = dict(type="began", index=i, part=part)
                    if i == 1:
                        begin["name"] = "read"
                    for data in (begin, dict(type="delta", index=i, part=part, text=value),
                                 dict(type="ended", index=i, part=part)):
                        h.step("model_event", ticket=req["ticket"], data=data)
            content = [dict(type="reasoning", text="visible", providerData=private),
                       dict(call("read", path="test"), providerData=private)]
            initial = h.finish(req, content=content)
            ticket = find(initial, "tool")["ticket"]
            assert marker not in json.dumps(initial)
            h.step("configure", binding=dict(ref="other/two", source="second", contextWindow=4096))
            payload = "HEAD" + ("x" * 49000 if streaming else "ok") + "TAIL"
            rows = h.step("tool_result", ticket=ticket, status="completed", output=[text(payload)])
            assert marker not in json.dumps(rows) and h.history.count(marker) == 2
            original = h.history
            req = find(rows, "model")
            assert req["purpose"] == "conversation" and req["model"] == "other/two"
            h.step("configure", binding=dict(ref="demo/main", source="first", contextWindow=200000))
            h.finish(req, content=[text("ok")])
            again = h.start("back")
            for model in (req, again):
                assert model["items"][1]["content"][1]["id"] == model["items"][2]["callId"] == ticket["id"]
            assert again["model"] == "demo/main"
            assert again["items"][2]["content"] == [text(payload)]
            if streaming:
                assert payload not in json.dumps(req) and "TAIL" in json.dumps(req)
            assert [b["providerData"] for b in again["items"][1]["content"]] == [private, private]
            # The same provider and model on another endpoint cannot take over an active request.
            h.send()
            h.send(options=dict(h.options, source="replacement"))
            load = find(h.step("restore"), "load")
            failed = h.step("loaded", ticket=load["ticket"],
                            result=dict(type="snapshot", state=h.state, segments=[h.history]))
            assert failed == [{"error": 3}], failed
            replay = find(h.restart(), "model")
            assert replay["items"] == again["items"]
            h.step("configure", binding=dict(ref="demo/main", source="replacement", contextWindow=32768))
            h.finish(replay, content=[text("done")])
            replacement = h.start("moved")
            assert marker not in json.dumps(replacement)
            h.finish(replacement, content=[text("done")])
            summary = find(h.step("compact", keepRecentTokens=0), "model")
            assert marker not in json.dumps(summary) and h.history.startswith(original)


def transformed_preview(program):
    failures = []
    for blocks in ([text("x" * 60000)], [text("x\n" * 2101)],
                   [text("HEAD" + "界" * 10000), text("🌿" * 9000 + "TAIL")]):
        with closing(Host(program, env=ENV, hooks=dict(afterToolCall=True))) as h:
            req = h.start()
            ticket = find(h.finish(req, content=[call("read", path="test")]), "tool")["ticket"]
            find(h.step("tool_result", ticket=ticket, status="completed", usage=dict(input=42), output=[text("RAW")]), "hook")
            rows = h.step("transformed", ticket=ticket, patch=dict(output=blocks))
            result = find(rows, "model")["items"][-1]
            visible = "".join(block["text"] for block in result["content"])
            assert "RAW" not in visible and result["status"] == "completed" and result["usage"]["input"] == 42
            if len(blocks) > 1:
                assert visible.startswith("HEAD") and visible.endswith("TAIL")
            if len(visible.encode()) > 50 * 1024 or len(visible.splitlines()) > 2000:
                failures.append((len(visible.encode()), len(visible.splitlines())))
    assert not failures, f"oversized model previews (bytes, lines): {failures}"


def namespace_delta(program):
    def definition(name, label):
        return dict(name="demo." + name, namespaceDescription=label,
                    description="private tool description", inputSchema={"type": "object"})

    with closing(Host(program, codeMode=True)) as h:
        def check(index, tools, label, changed):
            count = h.history.count('"role":"system"')
            assert not h.send(input=dict(type="replace_bindings", externalTools=tools)).get("error")
            model = h.start("step" + str(index))
            systems = [row["message"] for row in entries(h) if row.get("message", {}).get("role") == "system"]
            assert len(systems) == count + changed
            if changed:
                assert [section["name"] for section in systems[-1]["sections"]] == ["codemode"]
                if count:
                    assert set(systems[-1]) == {"role", "sections"}
            prompt = model["instructions"]
            assert prompt.count("- demo") == int(bool(tools))
            if label:
                assert "- demo: " + label in prompt
            assert "private tool description" not in prompt and "demo.lookup" not in prompt
            assert [tool["name"] for tool in model["tools"]] == ["execute"]
            h.finish(model, content=[text("ok")])

        first = definition("lookup", "First label")
        second = definition("find", "New label")
        check(1, [first], "First label", 1)
        check(2, [dict(first, namespaceDescription="New label")], "New label", 1)
        for invalid in ([first, second], [definition("find", "bad\nlabel")], [definition("find", "界" * 171)]):
            assert "error" in h.send(input=dict(type="replace_bindings", externalTools=invalid))
        check(3, [second, definition("lookup", "New label")], "New label", 0)
        changed_schema = dict(second, inputSchema={"type": "object", "required": ["name"]})
        check(4, [definition("lookup", "New label"), changed_schema], "New label", 0)
        check(5, [second], "New label", 0)
        check(6, [], None, 1)


def namespace_replay(program):
    class ScriptHost(Host):
        log = ""

        def send(self, **frame):
            incoming = frame.get("input", {})
            if incoming.get("type") == "loaded" and incoming["result"]["type"] == "snapshot":
                incoming["result"]["executionLog"] = self.log
            reply = super().send(**frame)
            for output in (reply or {}).get("outputs", []):
                append = output.get("effect", {}).get("executionLog")
                if append:
                    if append["offset"] == 0:
                        self.log = ""
                    assert len(self.log.encode()) == append["offset"]
                    self.log += append["bytes"]
            return reply

    def tool(name):
        return dict(name="demo." + name, namespaceDescription="Lookup", replay="safe",
                    description="Find", inputSchema={"type": "object"})

    old = [tool("find"), tool("lookup")]
    changed = dict(old[1], inputSchema=dict(type="object", properties={"needle": {"type": "string"}}))
    current = [changed, tool("alpha"), old[0]]
    page = 'offset => search({namespace:"demo",offset,limit:1})'
    code = f"const page={page}; const first=page(0); await tools.demo.find({{}}); return [first,page(first.nextOffset)]"
    with closing(ScriptHost(program, externalTools=old)) as h:
        model = h.start()
        first = find(h.finish(model, content=[call("execute", code=code)]), "tool")
        h.options["externalTools"] = current
        retry = find(h.restart(), "tool")
        assert retry["ticket"] == dict(first["ticket"], attempt=2)
        next_model = find(h.step("tool_result", ticket=retry["ticket"], status="completed", output=[text("ok")]), "model")
        assert model["instructions"] == next_model["instructions"] and h.history.count('"role":"system"') == 1
        a, b = json.loads(next_model["items"][-1]["content"][0]["text"])
        assert a["matches"][0]["name"] == "demo.find" and a["nextOffset"] == 1
        assert b["matches"][0]["name"] == "demo.lookup" and "nextOffset" not in b
        assert "needle" not in b["matches"][0]["signature"]
        search = call("execute", code='return search({namespace:"demo"}).matches')
        search["id"] = "101"
        after = find(h.finish(next_model, content=[search]), "model")
        matches = json.loads(after["items"][-1]["content"][0]["text"])
        assert [m["name"] for m in matches] == ["demo.alpha", "demo.find", "demo.lookup"]
        assert "needle" in matches[-1]["signature"] and h.history.count('"role":"system"') == 1


def pending_turn_end(program):
    with closing(Host(program)) as h:
        req = h.start()
        old = json.loads(h.state)["execution"]["turn"]
        reply = h.send(input=dict(type="model_event", ticket=req["ticket"], timestamp=2,
                                  data=dict(type="finished", content=[text("done")])))
        commit, = [r["effect"] for r in reply["outputs"] if "effect" in r]
        assert commit["type"] == "commit" and '"type":"turn_end"' in commit["history"]
        queued = dict(requestId="later", content=[text("queued")])
        assert h.step("prompt", **queued) == [{"error": 4}]
        h.history += commit["history"]
        h.state = commit["state"]
        receipt = dict(type="committed", ticket=commit["ticket"], expected=commit["expected"],
                       position=commit["position"])
        ended = h.send(input=receipt)["outputs"]
        assert not any("effect" in r for r in ended)
        assert sum(r["event"]["type"] == "turn_end" for r in ended) == 1
        assert not h.send(input=receipt)["outputs"]
        rows = h.step("prompt", **queued)
        new = find(rows, "input_accepted")["turn"]
        assert new != old and find(rows, "turn_start")["value"] == new
        assert find(rows, "model")["items"][-1]["content"] == queued["content"]
        assert not h.send(input=receipt)["outputs"]
        assert h.step("prompt", **queued) == [find(rows, "input_accepted")]


def reversed_reads(program):
    for published in (False, True):
        with closing(Host(program, env=ENV, hooks=dict(beforeToolCall=True))) as h:
            calls = [call("read", path="first"), dict(call("read", path="second"), id="101")]
            hooks = [r["call"] for r in h.finish(h.start(), content=calls) if r["type"] == "hook"]
            first, second = [find(h.step("hook_resolved", ticket=r["ticket"], action=dict(type="proceed")), "tool")
                             for r in hooks]
            # Stop exactly at the candidate that first records the second result.
            data = dict(type="tool_result", timestamp=5, ticket=second["ticket"],
                        status="completed", output=[text("second")])
            effect, = h.send(input=data)["outputs"]
            commit = effect["effect"]
            assert commit["type"] == "commit" and not commit["history"]
            slot = json.loads(commit["state"])["execution"]["reads"]["slots"][1]
            assert slot["result"]["content"] == data["output"]
            if published:
                h.state = commit["state"]
            replay = h.restart()
            retried = [r for r in replay if r["type"] == "tool"]
            expected = [first] if published else [first, second]
            assert [r["ticket"] for r in retried] == [dict(r["ticket"], attempt=2) for r in expected]
            assert not h.send(input=data)["outputs"]
            if published:
                discover = find(replay, "discover")
                rows = h.step("discovered", ticket=discover["ticket"], binding=discover["binding"],
                              result=dict(type="found"))
                assert not any(r["type"] == "tool" for r in rows)
            for read in reversed(retried):
                rows = h.step("tool_result", ticket=read["ticket"], status="completed",
                              output=[text(read["arguments"]["path"])])
            items = find(rows, "model")["items"]
            results = [r["message"] for r in entries(h) if r.get("message", {}).get("role") == "tool_result"]
            assert results == items[-2:]
            assert [r["callId"] for r in results] == [first["ticket"]["id"], second["ticket"]["id"]]
            assert [r["content"] for r in results] == [[text("first")], [text("second")]]


if __name__ == "__main__":
    program = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/c-host").resolve()
    native = Path(sys.argv[2] if len(sys.argv) > 2 else "zig-out/bin/octoii-native-probe").resolve()
    cases = (terminal_receipts, cancelled_shell, duplicate_prompt, summary_restart, state_only,
             no_retry, stale_terminal, projection, deterministic, parallel_script, hook_admission,
             lookup_queue, usage_attempts, misleading_summary, changed_provider,
             grep_preview, smaller_window, transformed_preview, namespace_delta,
             namespace_replay, pending_turn_end, reversed_reads)
    failures = 0
    for case in cases:
        try:
            case(native if case is grep_preview else program)
        except AssertionError as error:
            print("GAP", case.__name__, str(error))
            failures += 1
        else:
            print("PASS", case.__name__)
    print(len(cases) - failures, "passed,", failures, "gaps")
    raise SystemExit(int(bool(failures)))
