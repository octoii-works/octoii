"""Verify private continuation handling, output blocks and provider switches."""
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
import pty
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread


def first_response():
    reasoning=dict(type="reasoning",id="private-item",summary=[],encrypted_content="opaque-fixture")
    message=dict(type="message",id="assistant-item",role="assistant",content=[])
    events=[]
    def emit(kind, **extra):
        events.append(json.dumps(dict(type="response."+kind,sequence_number=len(events),**extra)))
    emit("output_item.added",output_index=0,item=reasoning)
    emit("output_item.added",output_index=1,item=message)
    summary=dict(type="summary_text",text="")
    emit("reasoning_summary_part.added",output_index=0,summary_index=0,part=summary)
    for i in range(2):
        emit("content_part.added",output_index=1,content_index=i,part=dict(type="output_text",text=""))
    emit("output_text.delta",output_index=1,content_index=1,delta="world")
    emit("reasoning_summary_text.delta",output_index=0,summary_index=0,delta="summary")
    emit("output_text.delta",output_index=1,content_index=0,delta="hello")
    summary["text"]="summary fixture"
    reasoning["summary"]=[summary]
    emit("reasoning_summary_text.done",output_index=0,summary_index=0,text=summary["text"])
    emit("reasoning_summary_part.done",output_index=0,summary_index=0,part=summary)
    message["content"]=[dict(type="output_text",text=part) for part in ("hello ", "world!")]
    emit("output_item.done",output_index=1,item=message)
    emit("output_item.done",output_index=0,item=reasoning)
    emit("completed",response=dict(status="completed",output=[reasoning,message]))
    return "".join("data: "+event+"\n\n" for event in events).encode()


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self,*args):
        pass

    def do_POST(self):
        request=json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append(request)
        stream=len(self.server.calls)==1
        if stream and request["model"] == "mixed":
            stream = False
            def call(path):
                return dict(type="function_call", call_id="duplicate", name="read",
                            arguments=json.dumps(dict(path=path)))
            msg = dict(type="message", role="assistant",
                       content=[dict(type="output_text", text="between")])
            data = json.dumps(dict(status="completed", output=[call("a"), msg, call("b")])).encode()
        elif stream:
            data=first_response()
        else:
            if request["model"]=="recap":
                seq=json.loads(request["input"][-1]["content"])["history"][0]["seq"]
                text=json.dumps(dict(Rules=[],Facts=[],Decisions=[],Progress=[dict(text="recorded",sources=[seq])],Pending=[]))
            else:
                text="ok"
            data=json.dumps(dict(status="completed",output=[dict(type="message",id="other",role="assistant",
                                content=[dict(type="output_text",text=text)])])).encode()
        self.send_response(200)
        self.send_header("Content-Type","text/event-stream" if stream else "application/json")
        self.send_header("Content-Length",str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def scenario(exe,server,home):
    folder=Path(home,".octoii")
    folder.mkdir()
    provider=dict(protocol="responses",contextWindow=64000,baseUrl=f"http://127.0.0.1:{server.server_port}/v1")
    config=dict(model="local/a",providers=dict(local=provider),compaction=dict(model="local/recap",keepTurns=1))
    path=folder/"config.json"
    path.write_text(json.dumps(config))
    def ask(*args):
        p=subprocess.run([exe,"-p","--json",*args],env=dict(HOME=home),cwd=home,input="",text=True,
                         capture_output=True,timeout=12)
        assert p.returncode==0, p
        assert "opaque-fixture" not in p.stdout and "summary fixture" not in p.stdout
        return json.loads(p.stdout.splitlines()[-1])["text"]
    assert ask("first")=="hello world!"
    assert ask("-c","-m","local/b","second")=="ok"
    other=server.calls[-1]["input"]
    assert any(m["content"]=="hello world!" for m in other if m.get("role")=="assistant")
    for marker in ("opaque-fixture","private-item","summary fixture"):
        assert marker not in str(other)
    assert ask("-c","third")=="ok"
    restored=server.calls[-1]["input"]
    item=next(m for m in restored if m.get("type")=="reasoning")
    assert item["encrypted_content"]=="opaque-fixture"
    assert item["summary"][0]["text"]=="summary fixture"
    parts=next(m["content"] for m in restored if m.get("role")=="assistant")
    assert [p["text"] for p in parts]==["hello ","world!"]
    master,slave=pty.openpty()
    try:
        with subprocess.Popen([exe,"-c"],env=dict(HOME=home),cwd=home,stdin=slave,stdout=slave,stderr=slave) as proc:
            try:
                os.write(master,b"/compact\n/exit\n")
                assert proc.wait(timeout=12)==0
                assert b"Compacted" in os.read(master,8192)
            finally:
                if proc.poll() is None:
                    proc.kill()
    finally:
        os.close(master)
        os.close(slave)
    recap=next(c for c in server.calls if c["model"]=="recap")
    for marker in ("opaque-fixture","private-item","summary fixture"):
        assert marker not in str(recap)
    print("ordered blocks, compatible continuation, cross-model and summary isolation OK")
    server.calls = []
    for name in ("a", "b"):
        Path(home, name).write_text("file-" + name)
    assert ask("-m", "local/mixed", "read both") == "ok"
    assert len(server.calls) == 2
    first, message, second, left, right = server.calls[-1]["input"][-5:]
    assert message["content"][0]["text"] == "between"
    assert first["call_id"] != second["call_id"]
    for name, call, result in (("a", first, left), ("b", second, right)):
        assert call["type"] == "function_call"
        assert json.loads(call["arguments"])["path"] == name
        assert result["type"] == "function_call_output"
        assert result["call_id"] == call["call_id"] != "duplicate"
        assert "file-" + name in json.loads(result["output"])["text"]
    print("mixed call positions and rewritten duplicate identifiers OK")


if __name__=="__main__":
    exe=Path(sys.argv[1] if len(sys.argv)>1 else "zig-out/bin/octoii").resolve()
    with TemporaryDirectory() as home, HTTPServer(("127.0.0.1",0),Endpoint) as server:
        server.calls=[]
        thread=Thread(target=server.serve_forever)
        thread.start()
        try:
            scenario(exe,server,home)
        finally:
            server.shutdown()
            thread.join()
