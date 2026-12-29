"""Code Mode contract, output and budget checks with real QuickJS-ng instances."""
from contextlib import closing
import json
import socket
import sys

from acceptance import call, find, text
from hook_recovery import ProcessHost, external, output, pending_delivery, result

PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="


def signatures(program):
    # A listening loopback socket detects even a connection that sends no HTTP.
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        remote = f"http://127.0.0.1:{listener.getsockname()[1]}/schema"
        link = {"$ref": "#/$defs/a~1b/definitions/n~0ode"}
        node = dict(type="object", required=["id"], properties={
            "id": {"type": "integer"}, "next": link, "remote": {"$ref": remote},
            "tail": {"type": "boolean"},
        })
        schema = {
            "$defs": {"a/b": {"definitions": {"n~ode": node}, "display name": {"type": "string"}}},
            "type": "object", "required": ["left", "right"],
            "properties": {
                "left": link, "right": link, "note": {"$ref": "#/$defs/a~1b/display%20name"},
                "missing": {"$ref": "#/missing"}, "bad": {"$ref": "#/%zz"},
                "mode": {"allOf": [{"oneOf": [{"const": "a"}, {"const": "b"}]}, {"type": "string"}]},
            },
        }
        response = {"anyOf": [{"type": "null"}, {"type": "array", "items": {"type": "number"}}]}
        spec = dict(external(), inputSchema=schema, outputSchema=response)
        with closing(ProcessHost(program, externalTools=[spec])) as h:
            rows = h.script('return search("demo.apply").matches[0].signature')
            signature = output(rows)
            branch = "{ id: number, next?: unknown, remote?: unknown, tail?: boolean }"
            assert signature.count(branch) == 2, signature
            assert 'note?: string' in signature and 'missing?: unknown' in signature
            assert 'bad?: unknown' in signature and 'mode?: ("a" | "b") & string' in signature
            assert signature.endswith("=> Promise<null | Array<number>>")
            log, = h.logs.values()
            directory = json.loads(json.loads(log.splitlines()[0])["directory"])
            saved, = [d for d in directory if d["name"] == spec["name"]]
            assert saved["input_schema"] == schema and saved["output_schema"] == response
        listener.setblocking(False)
        try:
            connection, _ = listener.accept()
        except BlockingIOError:
            return
        connection.close()
        raise AssertionError("a remote reference opened a connection")


def ordered_output(program):
    for failure in (False, True):
        runs = []
        for progress in (False, True):
            with closing(ProcessHost(program, externalTools=[external()])) as h:
                script = f"""
                    const png = 'data:image/png;base64,{PNG}';
                    text("first"); console.log("start"); image(png);
                    const applied = await tools.demo.apply({{change:1}});
                    text(applied); console.warn("end"); image(png);
                    store("marker", 42);
                """ + ("throw Error('after delivery')" if failure else "return 'final'")
                effects = []
                rows = h.script(script)
                child, = [r for r in rows if r["type"] == "tool"]
                effects.append(child["arguments"])
                ticket = child["ticket"]
                if progress:
                    update = h.send(input=dict(type="tool_progress", ticket=ticket, output="temporary"))
                    assert update["outputs"] == [dict(event=dict(type="tool_update", ticket=ticket, output="temporary"))]
                # Stop after the side effect's result is durable, before its Promise resumes.
                h.stop = pending_delivery
                h.complete(ticket, "second")
                resumed = h.restart()
                message = result(resumed)
                assert not h.complete(ticket, "late")
                assert message["status"] == ("failed" if failure else "completed")
                blocks = message["content"]
                assert blocks[1] == blocks[3] and blocks[1]["type"] == "image"
                assert blocks[1]["width"] == blocks[1]["height"] == 1
                expected = [text("first"), blocks[1], text("second"), blocks[1]]
                if failure:
                    assert "after delivery" in message["diagnostics"][0]["message"] and not h.store
                else:
                    expected.append(text("final"))
                    assert json.loads(h.store) == {"marker": 42}
                expected.append(text("<console_output>\nstart\nend\n</console_output>"))
                assert blocks == expected
                cold = h.restart()
                assert result(cold) == message
                effects.extend(r["arguments"] for r in resumed + cold if r["type"] == "tool")
                assert effects == [dict(change=1)] and len(h.deliveries()) == 1
                assert "temporary" not in h.history
                assert [m for m in h.messages() if m["role"] == "tool_result"] == [message]
                runs.append(message)
        assert runs[0] == runs[1]


def waiting_budget(program):
    # Each leg fits in isolation. The long pair exceeds the cumulative budget.
    for count in (8000, 20000):
        for restart in (False, True):
            with closing(ProcessHost(program, externalTools=[external(replay="safe")])) as h:
                work = f"for (let i=0; i<{count}; i++) await 0;"
                script = work + "await tools.demo.apply({});" + work + "return 'finished'"
                child = find(h.script(script), "tool")
                h.clock += 24 * 60 * 60 * 1000
                if restart:
                    retry = find(h.restart(), "tool")
                    assert retry["ticket"] == dict(child["ticket"], attempt=2)
                    child = retry
                rows = h.complete(child["ticket"])
                if count == 8000:
                    assert output(rows) == "finished"
                else:
                    item = result(rows)
                    assert item["status"] == "failed" and item["diagnostics"][0]["message"] == "ScriptLimit"
                assert len(h.deliveries()) == 1


def limits(program):
    # The same loop must work below the configured 64 MiB heap limit.
    allocate = "const blocks=[]; for(let i=0;i<COUNT;i++) blocks.push(new ArrayBuffer(1024*1024)); return blocks.length"
    with closing(ProcessHost(program, codeMode=True)) as h:
        assert output(h.script(allocate.replace("COUNT", "48"))) == "48"
    for code, reason in [
        ("while(true) {}", "ScriptLimit"),
        ("while(true) await 0", "ScriptLimit"),
        (allocate.replace("COUNT", "90"), "ScriptError"),
        ("console.log('visible'); console.log('x'.repeat(1048576))", "Log limit exceeded"),
    ]:
        with closing(ProcessHost(program, codeMode=True)) as h:
            rows = h.script("store('candidate',1); " + code)
            item = result(rows)
            assert item["status"] == "failed" and not h.store, item
            assert reason in item["diagnostics"][0]["message"], item
            if "console" in code:
                assert item["content"] == [text("<console_output>\nvisible\n</console_output>")]
            recovered = h.finish(find(rows, "model"), content=[call("execute", code="return keys()")])
            assert output(recovered) == "[]"
            assert result(h.restart()) == result(recovered)
            assert len([m for m in h.messages() if m["role"] == "tool_result"]) == 2


def contract_change(program):
    original = external(replay="safe")
    for field in ("inputSchema", "outputSchema"):
        with closing(ProcessHost(program, externalTools=[original])) as h:
            child = find(h.script("try {await tools.demo.apply({})} catch(e) {return e.code}"), "tool")
            replacement = dict(original, **{field: {"type": "object", "required": ["newField"]}})
            assert output(h.restart(externalTools=[replacement])) == "interrupted"
            assert not h.complete(child["ticket"])
            assert output(h.restart()) == "interrupted"
            delivery, = h.deliveries()
            assert delivery["failure"] == "interrupted"


if __name__ == "__main__":
    for scenario in (signatures, ordered_output, waiting_budget, limits, contract_change):
        scenario(sys.argv[1])
        print("PASS", scenario.__name__)
