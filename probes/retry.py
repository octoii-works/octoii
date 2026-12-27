"""Check exact retry identity, durable deadlines, failure classes and reported usage."""
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread, Event
import time


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        req = self.rfile.read(int(self.headers["Content-Length"]))
        records = self.server.requests
        records.append((time.monotonic(), req))
        mode = self.server.mode
        headers = {}
        status = 200
        if len(records) == 1 or mode in ("unavailable", "failed-guide"):
            if mode == "failed-guide" and len(records) > 1:
                status = 401
            elif mode in ("restart", "cancel", "long", "quota", "failed-guide"):
                status = 429
                headers["Retry-After"] = dict(long="90", cancel="4").get(mode, "1")
            elif mode == "disconnect":
                partial = dict(type="response.in_progress", response=dict(usage=dict(input_tokens=12)))
                data = ("data: " + json.dumps(partial) + "\n\n").encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            elif mode == "unauthorized":
                status = 401
            else:
                status = 503
        if status == 200:
            data = dict(status="completed", usage=dict(input_tokens=17, output_tokens=3,
                        input_tokens_details=dict(cached_tokens=6)),
                        output=[dict(type="message", role="assistant",
                                     content=[dict(type="output_text", text="ok")])])
        else:
            data = dict(error=dict(code="insufficient_quota" if mode=="quota" else "transient"))
        body = json.dumps(data).encode()
        self.send_response(status)
        for name, value in headers.items():
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def run(exe, server, home, mode):
    server.mode = mode
    server.requests = []
    folder = Path(home, ".octoii")
    folder.mkdir()
    provider = dict(protocol="responses",contextWindow=32000,baseUrl=f"http://127.0.0.1:{server.server_port}/v1")
    (folder/"config.json").write_text(json.dumps(dict(model="local/test",providers=dict(local=provider))))
    env = dict(HOME=home)
    task = ["task"]
    if mode in ("restart", "cancel", "failed-guide"):
        master, slave = pty.openpty()
        try:
            with subprocess.Popen([exe,"task"],cwd=home,env=env,stdin=slave,stdout=slave,stderr=slave) as child:
                try:
                    output=b""
                    while b"Retrying" not in output:
                        assert select.select([master],[],[],8)[0], output
                        output+=os.read(master,8192)
                    if mode=="cancel":
                        os.write(master,b"\x1b")
                        while b"Cancelled." not in output:
                            assert select.select([master],[],[],4)[0], output
                            output+=os.read(master,8192)
                        os.write(master,b"/exit\n")
                        assert child.wait(timeout=8)==0
                finally:
                    if child.poll() is None:
                        child.kill()
        finally:
            os.close(master)
            os.close(slave)
        task=["-c"]
        if mode == "failed-guide":
            task.append("unused secret guidance")
    response=subprocess.run([exe,"-p","--json",*task],cwd=home,env=env,input="",text=True,capture_output=True,timeout=10)
    result=json.loads(response.stdout.splitlines()[-1])
    errors=dict(unauthorized="AuthenticationFailed",quota="QuotaExceeded",long="RateLimited",
                cancel="MissingTask",unavailable="TemporaryProviderFailure")
    if mode == "failed-guide":
        assert response.returncode == 2 and result["code"] == "AuthenticationFailed", response
        assert result["unprocessed"] == ["2"] and "unused secret guidance" not in response.stdout
        assert len(server.requests) == 2
    elif mode in errors:
        assert response.returncode!=0 and result["code"]==errors[mode],response
        assert len(server.requests)==(3 if mode=="unavailable" else 1)
    else:
        assert response.returncode==0 and result["text"]=="ok",response
        assert len(server.requests)==2
        assert server.requests[1][0]-server.requests[0][0]>=(0.95 if mode=="restart" else 0.18)
        lines=[json.loads(line) for log in (folder/"threads").rglob("*.jsonl") for line in log.read_text().splitlines()]
        events=[ev["data"] for line in lines for ev in line.get("events",[])]
        attempts=[e["model_attempt"] for e in events if "model_attempt" in e]
        responses=[e["model_response"] for e in events if "model_response" in e]
        assert len(attempts)>=1 and len(responses)==1,(attempts,responses)
        assert responses[0]["attempt"]==2,responses
        assert int(responses[0]["usage"]["input"])==17
        if mode=="disconnect":
            assert any(int(a.get("usage",{}).get("input",0))==12 for a in attempts),attempts
    assert len({raw for _,raw in server.requests})==1
    print(mode,"OK")


if __name__ == "__main__":
    binary=Path(sys.argv[1] if len(sys.argv)>1 else "zig-out/bin/octoii").resolve()
    with HTTPServer(("127.0.0.1",0),Endpoint) as server:
        thread=Thread(target=server.serve_forever)
        thread.start()
        try:
            for mode in ("temporary","disconnect","restart","failed-guide","cancel","unavailable","long","quota","unauthorized"):
                with TemporaryDirectory() as home:
                    run(binary,server,home,mode)
        finally:
            server.shutdown()
            thread.join()
