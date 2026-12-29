"""Run the browser fixture in an isolated headless Chrome profile."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
from threading import Thread

root = Path(__file__).resolve().parents[1]
assets = {
    "/": ("text/html", root / "probes/browser.html"),
    "/reactor.wasm": ("application/wasm", root / "zig-out/bin/octoii-reactor.wasm"),
}


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path not in assets:
            return self.send_error(404)
        mime, path = assets[self.path]
        body = path.read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    chrome = (sys.argv[1] if len(sys.argv) > 1 else shutil.which("google-chrome") or
              shutil.which("chromium") or "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    with tempfile.TemporaryDirectory() as profile, ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        trace = Path(profile) / "frames.json"
        binaries = root / "zig-out/bin"
        subprocess.run(["node", root / "probes/embed.mjs", binaries / "octoii-native-probe",
                        binaries / "octoii-c-probe", assets["/reactor.wasm"][1], trace],
                       check=True, timeout=90)
        assets["/frames.json"] = ("application/json", trace)
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            proc = subprocess.run([chrome, "--headless", "--disable-background-networking",
                                   "--no-first-run", "--user-data-dir=" + profile,
                                   "--virtual-time-budget=20000", "--dump-dom",
                                   f"http://127.0.0.1:{server.server_port}/"],
                                  check=True, capture_output=True, text=True, timeout=60)
            outcome = re.search(r'<pre id="result">(.*?)</pre>', proc.stdout, re.S)
            if not outcome or not outcome[1].startswith("Browser reactor OK "):
                raise RuntimeError(outcome[1][:500] if outcome else "No browser result")
            print(outcome[1])
        finally:
            server.shutdown()
            thread.join()
