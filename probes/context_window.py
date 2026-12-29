"""Exercise compaction through the public wire, replacing the host at durable boundaries."""
from contextlib import closing
import json
import sys

from acceptance import call, find, text
from hook_recovery import ENV, ProcessHost


def prompt(h, body):
    return find(h.step("prompt", content=[text(body)]), "model")


def compact(h):
    req = find(h.step("compact", keepRecentTokens=0), "model")
    assert req["purpose"] == "summary"
    return req


def mixed_batches(program):
    with closing(ProcessHost(program, env=ENV, codeMode=True)) as h:
        req = h.start()
        for i in range(3):
            if i == 2:
                code = "return await Promise.all([tools.read({path:'x'}),tools.read({path:'y'})])"
                calls = [call("execute", code=code)]
            else:
                calls = [call("read", path="a"), dict(call("read", path="b"), id="101")]
            rows = h.finish(req, content=calls)
            first, last = [r for r in rows if r["type"] == "tool"]
            if i == 2:
                assert not any(r["type"] == "model" for r in h.step("compact", keepRecentTokens=1))
            if i != 1:
                h.step("prompt", content=[text("consumed" if i == 0 else "queued")])
            for tool in [last, first]:
                value = "result-" + tool["arguments"]["path"]
                rows = h.complete(tool["ticket"], value, structuredOutput=dict(text=value))
                if tool is last:
                    assert not any(r["type"] in ("compaction_start", "model") for r in rows)
            req = find(rows, "model")
        assert req["purpose"] == "summary"
        items = req["items"]
        assert [m["role"] for m in items] == ["user", "assistant", "tool_result", "tool_result"] * 2
        for offset, label in [(0, "task"), (4, "consumed")]:
            user, assistant, *results = items[offset:offset+4]
            assert user["content"] == [text(label)]
            assert [m["callId"] for m in results] == [c["id"] for c in assistant["content"]]
            assert [m["content"] for m in results] == [[text("result-a")], [text("result-b")]]
        after = find(h.finish(req, content=[text("recap")]), "model")
        assert after["purpose"] == "conversation"
        summary, assistant, result, guide = after["items"]
        assert "recap" in str(summary)
        parent, = assistant["content"]
        assert parent["name"] == result["name"] == "execute" and parent["id"] == result["callId"]
        assert result["status"] == "completed" and all("result-" + x in str(result) for x in "xy")
        assert guide["content"] == [text("queued")]
        restored = find(h.restart(), "model")
        assert restored["items"] == after["items"]
        assert find(h.finish(restored, content=[text("done")]), "turn_end")["status"] == "completed"


def overflow(program):
    failure = dict(status="failed", failure=dict(kind="context_overflow", message="overflow"))
    for truncated in (False, True):
        with closing(ProcessHost(program, keepRecentTokens=0)) as h:
            h.finish(h.start("old"), content=[text("done")])
            req = h.start("current")
            if truncated:
                rows = h.finish(req, status="incomplete", content=[text("partial")])
                assert not any(r["type"] in ("model", "compaction_start") for r in rows)
                find(rows, "turn_end")
                continue
            h.step("prompt", content=[text("queued")])
            candidate = find(h.finish(req, **failure), "model")
            assert candidate["purpose"] == "summary" and candidate["items"] == req["items"][:-1]
            queued, = json.loads(h.state)["execution"]["steering"]
            assert queued["message"]["content"] == [text("queued")]
            retry = find(h.restart(), "model")
            assert retry["purpose"] == "summary" and retry["items"] == candidate["items"]
            resumed = find(h.finish(retry, content=[text("short")]), "model")
            recap, task, guide = resumed["items"]
            assert "short" in str(recap) and task == req["items"][-1] and guide == queued["message"]
            again = find(h.restart(), "model")
            assert again["items"] == resumed["items"]
            rows = h.finish(again, **failure)
            assert find(rows, "turn_end")["status"] == "failed"
            assert not any(r["type"] in ("model", "compaction_start") for r in rows)
            assert [m["content"] for m in h.messages() if m["role"] == "user"] == [
                [text(x)] for x in ("old", "current", "queued")]


def chunked(program):
    for mode in ("complete", "cancel", "invalidate"):
        options = dict(source="conversation", contextWindow=64000)
        if mode == "complete":
            options["compactionModel"] = dict(ref="other/small", source="summary",
                                               contextWindow=900, maxOutputTokens=100)
        with closing(ProcessHost(program, **options)) as h:
            for label in "abc":
                req = prompt(h, label * 1100)
                h.finish(req, content=[dict(type="reasoning", text="visible",
                                            providerData=dict(signature="private-marker")), text("ok")])
            if mode != "complete":
                h.step("configure", binding=dict(ref="demo/tiny", contextWindow=900))
            first = req = compact(h)
            for i, label in enumerate("abc"):
                assert req["purpose"] == "summary" and "private-marker" not in json.dumps(req)
                assert req["model"] == ("other/small" if mode == "complete" else "demo/tiny")
                assert len(req["items"]) == (3 if i else 2)
                assert req["items"][-2]["content"] == [text(label * 1100)]
                if i:
                    assert req["items"][0]["content"] == [text(f"<summary>\ncandidate-{'abc'[i-1]}\n</summary>")]
                if i == 2 and mode == "cancel":
                    rows = h.step("cancel_compaction", id=first["ticket"]["id"])
                    break
                if i == 2 and mode == "invalidate":
                    h.step("configure", binding=dict(ref="demo/main", source="conversation", contextWindow=64000))
                rows = h.finish(req, content=[text("candidate-" + label)])
                if i < 2:
                    assert not json.loads(h.state).get("compaction")
                    req = find(rows, "model")
            assert find(rows, "compaction_end")["value"] == dict(
                complete="completed", cancel="cancelled", invalidate="failed")[mode]
            if mode == "cancel":
                assert not h.finish(req, content=[text("late")])
                h.step("configure", binding=dict(ref="demo/main", source="conversation", contextWindow=64000))
            h.restart()
            items = prompt(h, "next")["items"]
            if mode == "complete":
                assert len(items) == 2 and str(items).count("candidate-") == 1 and "candidate-c" in str(items)
            else:
                assert len(items) == 7 and "candidate-" not in str(items)
                assert [m["content"] for m in items[:-1:2]] == [[text(x * 1100)] for x in "abc"]


def rejected_summaries(program):
    with closing(ProcessHost(program, env=ENV, retryPolicy=dict(maxRetries=0))) as h:
        h.finish(h.start(), content=[text("old")])
        h.finish(compact(h), content=[text("known-good")])
        h.finish(prompt(h, "pending"), content=[text("keep")])
        confirmed = json.loads(h.state)["compaction"]
        for candidate in [
            dict(content=[text(" \r\n\t")]),
            dict(content=[dict(type="reasoning", text="thought")]),
            dict(content=[text("no")], refused=True),
            dict(content=[text("draft"), call("read", path="file")]),
            dict(content=[text("short")], status="incomplete"),
            dict(status="failed", failure=dict(kind="network", message="lost")),
            dict(content=[text("z" * (256 * 1024 + 1))]),
        ]:
            start = len(h.history)
            req = compact(h)
            if candidate.get("failure"):
                for event in (dict(type="began", index=0, part="text"),
                              dict(type="delta", index=0, part="text", text="unfinished")):
                    partial = h.step("model_event", ticket=req["ticket"], data=event)
                    assert not partial, partial
            rows = h.finish(req, **candidate)
            assert find(rows, "compaction_end")["value"] == "failed"
            assert not any(r["type"] in ("model", "tool", "hook", "timer") for r in rows)
            assert json.loads(h.state)["compaction"] == confirmed
            assert all(json.loads(line)["type"] == "usage" for line in h.history[start:].splitlines())
        h.restart()
        recap, user, assistant, new = prompt(h, "new")["items"]
        assert "known-good" in str(recap) and new["content"] == [text("new")]
        assert user["content"] == [text("pending")] and assistant["content"] == [text("keep")]


def pause_after_restart(program):
    with closing(ProcessHost(program, contextWindow=3200, keepRecentTokens=0)) as h:
        req = h.start()
        for i in range(4):
            h.step("prompt", content=[text(f"guide-{i}")])
            rows = h.finish(req, content=[text("reply")], usage=dict(total=2550, output=5))
            req = find(rows, "model")
            if i == 3:
                assert req["purpose"] == "conversation"
                assert not any(r["type"] == "compaction_start" for r in rows)
                break
            assert req["purpose"] == "summary"
            resumed = find(h.finish(req, content=[text("s" * ((i+1) * 550))]), "model")
            assert json.loads(h.state)["execution"]["control"]["lowReturns"] == i + 1
            rows = h.restart()
            assert not any(r["type"] in ("compaction_start", "compaction_end") for r in rows)
            req = find(rows, "model")
            assert req["purpose"] == "conversation" and req["items"] == resumed["items"]
        assert find(h.finish(req, content=[text("done")]), "turn_end")["status"] == "completed"
        fresh = prompt(h, "new turn")
        assert fresh["purpose"] == "conversation"
        assert json.loads(h.state)["execution"]["control"]["lowReturns"] == 0


if __name__ == "__main__":
    for scenario in (mixed_batches, overflow, chunked, rejected_summaries, pause_after_restart):
        scenario(sys.argv[1])
        print("passed", scenario.__name__)
