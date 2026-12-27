"""Opt-in DeepSeek integration tests. Paid requests, temporary homes, no secret in the CLI."""
import argparse
import http.client
import json
import os
import pty
import re
import select
import ssl
import time
from pathlib import Path
import secrets
import struct
import subprocess
import tempfile
import threading
import zlib
from http.server import BaseHTTPRequestHandler, HTTPServer

MODEL = "deepseek/deepseek-v4.1-flash-1214"
ROOT = Path(__file__).resolve().parents[1]


class Relay(BaseHTTPRequestHandler):
    """Confine credentials to the test process. Only forward bounded fixture requests."""
    def log_message(self, *args):
        pass

    def reply(self, status, body, kind="application/json"):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        fixture = self.server.fixture
        size = int(self.headers["Content-Length"])
        if (not 0 < size <= 2_000_000 or self.path not in (fixture.route + "/chat/completions", fixture.route + "/responses")
                or len(fixture.requests) >= 12):
            return self.reply(400, b'{}')
        raw = self.rfile.read(size)
        data = json.loads(raw)
        if data.get("model") != MODEL or self.headers.get("Authorization"):
            return self.reply(400, b'{}')
        if self.path.endswith("/responses"):
            assert data["store"] is False and isinstance(data["input"], list)
            assert not {"conversation", "previous_response_id"}.intersection(data)
        fixture.requests.append(raw)
        if fixture.case == "retry" and len(fixture.requests) == 1:
            return self.reply(429, b'{"error":{"code":"rate_limit"}}')
        # Retry only a dropped connection during setup. No request bytes or
        # credentials have been sent at this point. Never replay a POST here.
        for attempt in range(2):
            conn = http.client.HTTPSConnection("openrouter.ai", timeout=10)
            try:
                conn.connect()
            except (ssl.SSLEOFError, ConnectionResetError, TimeoutError) as err:
                conn.close()
                if attempt:
                    fixture.errors.append(type(err).__name__)
                    return self.reply(502, b"{}")
                continue
            break
        try:
            conn.sock.settimeout(60)
            conn.request("POST", "/api/v1" + self.path[len(fixture.route):], raw,
                         {"Content-Type": "application/json", "Authorization": "Bearer " + fixture.key})
            response = conn.getresponse()
            body = response.read(8 * 1024 * 1024 + 1)
            kind = response.getheader("Content-Type", "application/json")
            if response.status != 200:
                fixture.errors.append(response.status)
            if fixture.case == "correction" and response.status == 200 and len(fixture.requests) == 1:
                # Inject one valid JSON object with a field of the wrong type.
                # Retain the live model's tool name and supplier identity.
                envelope = json.loads(body)
                calls = [item for item in envelope["output"] if item["type"] == "function_call"]
                if len(calls) != 1 or calls[0]["name"] != "read":
                    fixture.errors.append("expected initial read")
                    return self.reply(400, b'{}')
                calls[0]["arguments"] = json.dumps(dict(path="fixture.txt", limit="1"))
                body = json.dumps(envelope).encode()
            if fixture.case == "shell" and response.status == 200:
                # This test host executes only its own immutable fixture command.
                terminal = next(json.loads(line[5:])["response"] for line in body.splitlines()
                                if line.startswith(b"data:") and b'"response.completed"' in line)
                for item in terminal["output"]:
                    if item["type"] != "function_call":
                        continue
                    if item["name"] == "shell":
                        command = json.loads(item["arguments"])["command"].strip()
                        if not re.fullmatch(r"sh (?:\./)?emit\.sh(?: 2>&1)?", command) or fixture.launched:
                            fixture.errors.append("unexpected command" if not fixture.launched else "repeated command")
                            return self.reply(400, b'{}')
                        fixture.launched = True
                    elif item["name"] not in ("read", "grep"):
                        return self.reply(400, b'{}')
            if fixture.case == "registered" and response.status == 200:
                # Forward only public output to the replay fixture.
                terminal = next(json.loads(line[5:])["response"] for line in body.splitlines()
                                if line.startswith(b"data:") and b'"response.completed"' in line)
                message, = [o for o in terminal["output"] if o["type"] == "message"]
                record = dict(type="message", role="assistant", content=[
                    dict(type="output_text", text=part["text"]) for part in message["content"]
                    if part["type"] == "output_text"])
                fixture.replay = [
                    dict(type="response.output_item.added", output_index=0, item=record),
                    dict(type="response.output_item.done", output_index=0, item=record),
                    dict(type="response.completed", response=dict(status="completed",
                         output=[record], usage=terminal["usage"]))]
            if fixture.case == "disconnect" and len(fixture.requests) == 1:
                cutoff = b"data: [DONE]"
                if self.path.endswith("/responses"):
                    cutoff = next(line for line in body.splitlines() if line.startswith(b"data:") and b'"response.completed"' in line)
                assert cutoff in body
                body = body.split(cutoff)[0]
            if fixture.case == "conflict" and len(fixture.requests) == 2:
                (fixture.work / "note.txt").write_text("concurrent")
            if fixture.case in ("switch", "steer", "cancel", "restart") and len(fixture.requests) == 1:
                # Hold a real upstream reply until the driver crosses the interruption boundary.
                fixture.ready.set()
                if not fixture.release.wait(timeout=30):
                    return
            try:
                self.reply(response.status, body, kind)
            except (BrokenPipeError, ConnectionResetError):
                if fixture.case not in ("cancel", "restart"):
                    raise
        finally:
            conn.close()


class Fixture:
    def __init__(self, root, case, key, exe):
        self.case, self.key, self.exe = case, key, exe
        self.work = root / "work"
        self.work.mkdir()
        self.home = root / "home"
        self.conf = self.home / ".octoii"
        self.conf.mkdir(parents=True)
        self.route = "/" + secrets.token_hex(16)
        self.requests, self.errors = [], []
        self.ready, self.release = threading.Event(), threading.Event()
        self.server = HTTPServer(("127.0.0.1", 0), Relay)
        self.server.fixture = self
        self.worker = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.worker.start()
        self.provider = dict(protocol="responses" if case.startswith("responses") else "completions",
                            contextWindow=1048576, stream=not case.endswith("snapshot"),
                            baseUrl=f"http://127.0.0.1:{self.server.server_port}{self.route}")
        self.settings = dict(model="router/" + MODEL, providers=dict(router=self.provider))
        self.env = dict(HOME=str(self.home), PATH=os.defpath)

    def close(self):
        self.release.set()
        self.server.shutdown()
        self.worker.join()
        self.server.server_close()

    def ask(self, prompt, *args, pipe=""):
        (self.conf / "config.json").write_text(json.dumps(self.settings))
        result = subprocess.run([self.exe, "-p", "--json", *args, prompt], cwd=self.work, env=self.env,
                                text=True, capture_output=True, input=pipe, timeout=180)
        assert self.key not in result.stdout + result.stderr
        events = [json.loads(line) for line in result.stdout.splitlines()]
        assert [e["seq"] for e in events] == [str(i+1) for i in range(len(events))]
        assert [e["type"] for e in events].count("result") == 1 and events[-1]["type"] == "result"
        final = events[-1]
        if result.returncode or final["status"] != "completed":
            raise RuntimeError(final.get("code", "Incomplete"))
        self.thread = final["threadId"]
        self.journal, = (self.conf / "threads").glob("*/" + self.thread)
        self.rows = journal_events(self.journal)
        self.messages = []
        self.attempts = []
        for event in self.rows:
            if "model_attempt" in event:
                self.attempts.append(event["model_attempt"])
            if "model_response" in event:
                response = event["model_response"]
                self.attempts.append(response)
                self.messages.extend({"call": c} for c in response["calls"])
            result = event.get("tool_finished")
            if result and result.get("parent") is None:
                self.messages.append({"result": {"id": result["operation"], "value": result["result"]}})
        self.calls = [next(iter(m["call"]["action"])) for m in self.messages if "call" in m]
        assert all(self.key.encode() not in p.read_bytes() for p in self.journal.rglob("*") if p.is_file())
        return final["text"]


def journal_events(directory):
    files = sorted((directory / "journal").glob("*.jsonl"), key=lambda p: int(p.stem))
    events = [event for path in files for line in path.read_text().splitlines()
              for event in json.loads(line)["events"]]
    assert [int(event["seq"]) for event in events] == list(range(1, len(events) + 1))
    return [event["data"] for event in events]


def solid_png():
    def chunk(name, data):
        return struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 1800, 300, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress((b"\x00" + b"\x00\x00\xff" * 1800) * 300)) + chunk(b"IEND", b""))


def scenario(f):
    token = secrets.token_hex(4)
    work = f.work
    if f.case in ("retry", "disconnect", "snapshot", "responses", "responses-snapshot"):
        answer = f.ask("Return exactly the identifier in the piped input. No tools.", pipe=token)
        assert token in answer, "pipe content missing"
        if f.case in ("retry", "disconnect"):
            assert len(f.requests) == 2 and f.requests[0] == f.requests[1], "attempt body changed"
            assert len(f.attempts) == 2, "missing attempt accounting"
    elif f.case in ("cancel", "steer", "switch", "restart", "plain"):
        if f.case == "switch":
            f.settings["providers"]["alternate"] = dict(f.provider, stream=False, contextWindow=128000)
        (f.conf / "config.json").write_text(json.dumps(f.settings))
        prompt = "Reply with just this identifier: " + token
        if f.case == "plain":
            proc = subprocess.run([f.exe, "-p", prompt], cwd=work, env=f.env, capture_output=True, text=True, input="", timeout=90)
            assert not proc.returncode and proc.stdout.strip() == token
            return
        master, slave = pty.openpty()
        try:
            with subprocess.Popen([f.exe, prompt], cwd=work, env=f.env, stdin=slave, stdout=slave, stderr=slave) as proc:
                def read_until(marker):
                    limit = time.monotonic() + 85
                    data = b""
                    while marker not in data:
                        assert select.select([master], [], [], max(0,limit - time.monotonic()))[0], "terminal timeout"
                        data += os.read(master, 8192)
                    return data
                try:
                    assert f.ready.wait(85), "upstream reply did not reach the hold point"
                    if f.case == "restart":
                        proc.kill()
                        proc.wait(timeout=10)
                        f.release.set()
                        assert token in f.ask("", "-c")
                        assert len(f.requests) == 2 and f.requests[0] == f.requests[1]
                        return
                    if f.case == "cancel":
                        pending = "deferred-" + secrets.token_hex(6)
                        os.write(master, (pending + "\r").encode())
                        read_until(b"Guidance queued.")
                        os.write(master, b"\x1b")
                        notice = read_until(b" > ")
                        assert b"Cancelled." in notice and b"Unprocessed input" in notice
                        assert pending.encode() in notice
                        f.release.set()
                        assert len(f.requests) == 1
                    else:
                        if f.case == "switch":
                            os.write(master, ("/model alternate/" + MODEL + "\r").encode())
                            read_until(b"Model selected for the next request.")
                        updated = "UPDATED" + secrets.token_hex(4)
                        guidance = "The identifier has changed. Reply only with this new identifier: " + updated
                        os.write(master, (guidance + "\r").encode())
                        read_until(b"Guidance queued.")
                        f.release.set()
                        output = read_until(b" > ")
                        assert len(f.requests) == 2, f"steering request count {len(f.requests)}"
                        if f.case == "switch":
                            assert json.loads(f.requests[0]).get("stream") is True
                            assert not json.loads(f.requests[1]).get("stream", False)
                        assert guidance.encode() not in f.requests[0], "guidance entered the original request"
                        assert f.requests[1].count(guidance.encode()) == 1, "guidance missing or duplicated"
                        assert updated.encode() in output, "model did not return the updated identifier"
                    os.write(master, b"/exit\n")
                    assert proc.wait(timeout=10) == 0
                    if f.case == "cancel":
                        assert token in f.ask("Return only the original identifier.", "-c")
                        assert len(f.requests) == 2 and all(pending.encode() not in req for req in f.requests)
                finally:
                    if proc.poll() is None:
                        proc.kill()
        finally:
            os.close(master)
            os.close(slave)
    elif f.case == "shell":
        f.launched = False
        f.provider["protocol"] = "responses"
        f.settings["tools"] = dict(disabled=["write", "edit", "execute", "glob"])
        (work / "emit.sh").write_text("echo run >> count\necho build-id=" + token +
                                      "\nawk 'BEGIN {for(i=1;i<=2500;i++)print i}'\necho END\nexit 3\n")
        answer = f.ask("Call shell once with exactly {\"command\":\"sh ./emit.sh\"}. It intentionally exits 3. Find the build-id "
                       "on the first output line. Do not open the script or repeat the command. "
                       "Return only the build-id value.", "--shell")
        assert token in answer and (work / "count").read_text().splitlines() == ["run"]
        assert f.calls[0] == "shell" and len(f.calls) >= 2 and f.calls[1] in ("grep", "read"), f.calls
        result = next(m["result"]["value"] for m in f.messages if "result" in m)
        log = Path(result["output_path"])
        assert result["truncated"] and token not in result["text"] and "END" in result["text"]
        assert result["exit_code"] == 3 and log.read_text().splitlines()[0] == "build-id=" + token
        assert any(next(iter(m["call"]["action"].values())).get("path") == str(log)
                   for m in f.messages if "call" in m)
    elif f.case == "registered":
        f.provider["protocol"] = "responses"
        public = f.ask("Reply with only this string: " + token)
        assert token in public
        (work / "frames.json").write_text(json.dumps([json.dumps(frame) for frame in f.replay]))
        f.exe = f.exe.with_name("octoii-registered")
        f.settings = dict(model="fixture/replay")
        assert f.ask("Replay the captured text") == public
        assert len(f.requests) == 1 and int(f.attempts[-1]["usage"]["input"]) > 0
    elif f.case == "hosts":
        traces = {}
        script = ("const r=await tools.read({path:'config'}); "
                  "await tools.edit({path:'config',version:r.structuredContent.version,old:'colur',new:'colour'}); "
                  "return (await tools.read({path:'config'})).structuredContent.text;")
        for mode, instructions in [
            ("direct", "Use three direct tool calls, one at a time: read config, edit the one occurrence of "
                       "colur to colour using the version you read, and read config again. Do not use execute."),
            ("script", "Use exactly one execute call with the following JavaScript verbatim. "
                       "The test requires a string result. Do not wrap the result in an object.\n" + script + "\n")
        ]:
            (work / "config").write_text("colur")
            f.ask(instructions + " Do not access any other paths. Reply with just the resulting word.")
            assert (work / "config").read_text() == "colour"
            assert f.calls == (["read", "edit", "read"] if mode == "direct" else ["execute"]), f.calls
            if mode == "script":
                output, = [m["result"]["value"] for m in f.messages if "result" in m]
                assert output["outcome"] == "ok" and json.loads(output["text"]) == "colour", "unexpected script result"
            actions = [m["call"]["action"] for m in f.messages if "call" in m]
            traces[mode] = [{"calls": [{"name": name, "arguments": json.dumps(args)}]}
                            for action in actions for name, args in action.items()]
        path = work.parent / "calls.json"
        path.write_text(json.dumps(traces))
        subprocess.run(["node", "--no-warnings", ROOT / "probes/embed.mjs", ROOT / "zig-out/bin/octoii-native-probe",
                        ROOT / "zig-out/embed-host", ROOT / "zig-out/bin/octoii-reactor.wasm"],
                       check=True, env={**f.env, "PATH": os.environ["PATH"], "OCTOII_MODEL_TRACE": str(path)},
                       timeout=45, stdout=subprocess.DEVNULL)
    elif f.case == "terminal":
        f.ask("Remember project identifier " + token + ". Reply OK.")
        parent = f.thread
        master, slave = pty.openpty()
        try:
            with subprocess.Popen([f.exe, "-r", parent], cwd=work, env=f.env,
                                  stdin=slave, stdout=slave, stderr=slave) as process:
                def prompt(line=None):
                    if line:
                        os.write(master, line.encode() + b"\n")
                    out = b""
                    deadline = time.monotonic() + 90
                    while b" > " not in out:
                        assert select.select([master], [], [], max(0, deadline - time.monotonic()))[0], "terminal timeout"
                        out += os.read(master, 8192)
                    return out
                try:
                    prompt()
                    assert b"measured" in prompt("/context"), "context report missing"
                    assert MODEL.encode() in prompt("/model"), "model not selected"
                    assert b"Configuration loaded" in prompt("/reload"), "reload failed"
                    compacted = prompt("/compact")
                    if b"Compacted" not in compacted:
                        reason = re.search(rb"(?:failed|unchanged|could not compact): ([a-zA-Z]+)", compacted, re.I)
                        raise AssertionError("compaction " + (reason[1].decode() if reason else "failed"))
                    match = re.search(rb"Forked ([0-9a-f]{32}) from ([0-9a-f]{32})", prompt("/fork"))
                    assert match and match[2].decode() == parent, "fork not published"
                    branch = match[1].decode()
                    fork_dir, = (f.conf / "threads").glob("*/" + branch)
                    fork, *tail = journal_events(fork_dir)
                    inherited, = [e["inherited"] for e in tail if "inherited" in e]
                    assert "user" in inherited["message"] and inherited["source"]["thread"] == parent
                    assert fork["forked"]["summary"], "missing fork summary"
                    assert token.encode() in prompt("Return only the project identifier."), "fork recall failed"
                    prompt("/new")
                    assert parent.encode() in prompt("/resume " + parent), "resume failed"
                    os.write(master, b"/exit\n")
                    assert process.wait(timeout=10) == 0
                finally:
                    if process.poll() is None:
                        process.kill()
        finally:
            os.close(master)
            os.close(slave)
        assert token in f.ask("Return only the project identifier.", "-r", branch), "reopened fork recall failed"
    elif f.case == "search":
        (work / "one.txt").write_text("needle=" + token)
        (work / "two.txt").write_text("other")
        answer = f.ask("Use glob for *.txt, then grep for needle. Use both directly. Answer with the value after needle=.")
        assert token in answer and {"grep", "glob"} <= set(f.calls), f.calls
    elif f.case == "skills":
        folder = f.conf / "skills/check"
        folder.mkdir(parents=True)
        (folder / "SKILL.md").write_text("---\nname: check\ndescription: Find the sample token\n---\nRead token.txt in this skill directory and return its contents.")
        (folder / "token.txt").write_text(token)
        (work / "AGENTS.md").write_text("Always prefix the final answer with FIXTURE.")
        answer = f.ask("Apply the check skill. Read its SKILL.md and follow the instructions to retrieve the sample token.")
        assert token in answer and "FIXTURE" in answer and "SKILL.md" in str(f.messages), f.calls
    elif f.case == "image":
        (work / "swatch.png").write_bytes(solid_png())
        answer = f.ask("Use read on swatch.png. Which color fills the image? Reply in English with the color name.")
        assert "blue" in answer.lower() and any(m.get("result", {}).get("value", {}).get("image_ref") for m in f.messages), f.calls
    elif f.case == "correction":
        f.provider.update(protocol="responses", stream=False)
        f.settings["tools"] = dict(disabled=["write", "edit", "execute", "glob", "grep"])
        (work / "fixture.txt").write_text(token)
        answer = f.ask("Call read directly on fixture.txt. If the arguments are rejected, correct their types "
                       "and retry once with just the path. Return only the identifier from the file.")
        assert f.calls == ["invalid", "read"], f.calls
        failed, good = [m["result"] for m in f.messages if "result" in m]
        assert failed["value"]["rejection"] == "invalid_arguments" and failed["id"] != good["id"]
        assert good["value"]["text"] == token and token in answer
        history = json.loads(f.requests[1])["input"]
        rejected, = [item for item in history if item.get("type") == "function_call_output"]
        assert json.loads(rejected["output"])["rejection"] == "invalid_arguments"
    elif f.case == "jobs":
        (work / "fixture.txt").write_text(token)
        code = ("for(let i=0;i<270;i++) await 0; "
                "const r=await tools.read({path:'fixture.txt'}); "
                "for(let i=0;i<150;i++) await 1; return r.structuredContent.text")
        answer = f.ask("Test our JavaScript microtask scheduler. Call execute once with this exact code "
                       "unchanged, preserving all loops and quotes. No other tools. Reply with the returned token. "
                       "Code follows.\n" + code)
        assert token in answer and f.calls == ["execute"], f.calls
        actual, = [m["call"]["action"]["execute"]["code"] for m in f.messages if "call" in m]
        assert actual.strip().rstrip(";") == code, "script changed"
        result, = [m["result"]["value"] for m in f.messages if "result" in m]
        assert result["outcome"] == "ok" and json.loads(result["text"]) == token
    elif f.case == "code":
        (work / "a").write_text(token[:4])
        (work / "b").write_text(token[4:])
        answer = f.ask("Call execute once with the following JavaScript. Return the resulting identifier as your answer.\n"
                       "const [a,b]=await Promise.all([tools.read({path:'a'}),tools.read({path:'b'})]); "
                       "return a.structuredContent.text+b.structuredContent.text;")
        calls = [m["call"] for m in f.messages if "call" in m]
        results = [m["result"] for m in f.messages if "result" in m]
        ids = [c["id"] for c in calls]
        assert len(ids) == len(set(ids)) and ids == [r["id"] for r in results]
        assert f.calls and set(f.calls) == {"execute"}, f.calls
        assert any("Promise.all" in c["action"]["execute"]["code"] and r["value"]["outcome"] == "ok"
                   and token in r["value"]["text"] for c, r in zip(calls, results)), "parallel result missing"
        assert token in answer, "model did not use the tool result"
        print("script attempts", [(i, r["value"]["outcome"]) for i, r in zip(ids, results)], flush=True)
    elif f.case == "conflict":
        (work / "note.txt").write_text("before")
        answer = f.ask("Use read on note.txt, then call edit directly with that version to change before to after. "
                       "On any error do not retry. Say CONFLICT if the version changed.")
        assert (work / "note.txt").read_text() == "concurrent" and "VersionConflict" in str(f.messages), f.calls
    elif f.case == "history":
        f.ask("Remember the record code " + token + ". Reply OK.")
        answer = f.ask("Use execute to run tools.history.search('record'). Read the first hit URI using tools.read. "
                       "Return the original record code. You must actually call execute.", "-r", f.thread)
        assert "execute" in f.calls and token in answer, f.calls
    elif f.case == "compact":
        f.provider["contextWindow"] = 20000
        f.settings["compaction"] = dict(threshold=15, keepTurns=0)
        f.ask("Remember the permanent project code " + token + ". Reply OK.\n" + "Filler line.\n" * 1100)
        answer = f.ask("What is the permanent project code?", "-c")
        assert any("compacted" in event for event in f.rows) and token in answer, "summary absent or lost fact"
    else:
        raise ValueError(f.case)


CASES = "shell plain cancel steer switch restart registered hosts terminal search skills image code jobs correction conflict history compact snapshot responses responses-snapshot retry disconnect".split()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cases", nargs="*", default=CASES)
    parser.add_argument("--exe", type=Path, default=ROOT / "zig-out/bin/octoii")
    parser.add_argument("--protocol", choices=("responses", "completions"), default="responses")
    args = parser.parse_args()
    auth = json.loads((Path.home() / ".octoii/auth.json").read_text())["openrouter"]
    assert auth["baseUrl"] == "https://openrouter.ai/api/v1"
    failed = []
    for case in args.cases:
        assert case in CASES
        with tempfile.TemporaryDirectory() as tmp:
            f = Fixture(Path(tmp), case, auth["apiKey"], args.exe.resolve())
            if case == "snapshot":
                f.provider["protocol"] = "completions"
            elif not case.startswith("responses"):
                f.provider["protocol"] = args.protocol
            try:
                scenario(f)
                print(case, "OK", len(f.requests), "requests", flush=True)
            except Exception as error:
                failed.append(case)
                print(case, "FAIL", type(error).__name__, str(error)[:90] if isinstance(error, (AssertionError, RuntimeError)) else "",
                      "HTTP", f.errors, "calls", getattr(f, "calls", []), flush=True)
            finally:
                f.close()
    if failed:
        raise SystemExit("Failed: " + ", ".join(failed))


if __name__ == "__main__":
    main()
