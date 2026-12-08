"""Exercise the released CLI against two disposable direct-only Linux Hosts.

Run with sibling Linux octoii and octoii-daemon binaries, a daemon linked to the pinned Siphon archive, and an
ARM64 or AMD64 image containing system Chromium, systemd 256+, Python 3,
b3sum and a non-root fixture user. Set --docker-host to a disposable endpoint.
"""

import argparse
import contextlib
import http.server
import json
import pathlib
import secrets
import struct
import subprocess
import sys
import threading
import time


PORT = 8910
FRAME_PORT = 8911
DIRECTORY = "/home/fixture"
PROFILE = f"{DIRECTORY}/profile"
BINARY = f"{DIRECTORY}/octoii"
DAEMON = f"{DIRECTORY}/octoii-daemon"
WORKSPACE = f"{DIRECTORY}/workspace"
TIMEOUT = 25

PAGE = f"""<!doctype html><meta charset="utf-8"><title>Octoii entry</title>
<h1>Octoii Host Browser fixture</h1>
<button onclick="document.title='Main action worked'">Run main action</button>
<button onclick="const text=window.prompt('Review this dialog'); if(text==='verified'){{document.title='Dialog worked'}}">Open test dialog</button>
<button onclick="document.title=matchMedia('(prefers-color-scheme: dark)').matches?'Dark viewport worked':'Light viewport worked'">Check viewport theme</button>
<input aria-label="Fixture text" oninput="if(this.value==='typed fixture'){{document.title='Text input worked'}}">
<select aria-label="Fixture select" onchange="if(this.value==='confirmed'){{document.title='Select worked'}}">
  <option value="">Choose a fixture item</option>
  <option value="confirmed">Confirm fixture item</option>
</select>
<iframe id="test-frame" title="Nested fixture" src="http://127.0.0.1:{FRAME_PORT}/child"></iframe>
<script>
window.addEventListener("message", event => {{
  if (event.origin === "http://127.0.0.1:{FRAME_PORT}" &&
      event.source === document.querySelector("#test-frame").contentWindow &&
      event.data === "octoii-fixture-nested") {{
    document.title = "Nested action worked";
  }}
}});
</script>""".encode()

CHILD_PAGE = f"""<!doctype html><meta charset="utf-8"><title>Nested fixture</title>
<button onclick="parent.postMessage('octoii-fixture-nested','http://127.0.0.1:{PORT}')">Run nested action</button>""".encode()


class WebFixture(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        pages = {(PORT, "/"): PAGE, (FRAME_PORT, "/child"): CHILD_PAGE}
        body = pages.get((self.server.server_port, self.path))
        if body is None:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


def serve():
    with (
        http.server.ThreadingHTTPServer(("127.0.0.1", PORT), WebFixture) as endpoint,
        http.server.ThreadingHTTPServer(("127.0.0.1", FRAME_PORT), WebFixture) as iframe,
    ):
        thread = threading.Thread(target=iframe.serve_forever, daemon=True)
        thread.start()
        try:
            endpoint.serve_forever()
        finally:
            iframe.shutdown()
            thread.join()


def retry(probe, description):
    deadline = time.monotonic() + TIMEOUT
    error = None
    while time.monotonic() < deadline:
        try:
            result = probe()
            if result:
                return result
        except (RuntimeError, KeyError) as exc:
            error = exc
        time.sleep(0.15)
    raise AssertionError(f"{description} timed out") from error


class Docker:
    def __init__(self, endpoint):
        self.command = ["docker", "--host", endpoint]

    def run(self, *arguments, input_bytes=None, label=None, check=True):
        label = label or arguments[0]
        try:
            result = subprocess.run(
                [*self.command, *arguments],
                input=input_bytes,
                capture_output=True,
                timeout=TIMEOUT,
            )
        except subprocess.TimeoutExpired:
            raise RuntimeError(f"{label} timed out") from None
        if check and result.returncode != 0:
            detail = result.stderr.decode(errors="replace").strip()
            if not detail and " browser " in label:
                try:
                    detail = str(json.loads(result.stdout).get("error", ""))
                except (ValueError, AttributeError):
                    pass
            raise RuntimeError(f"{label} failed with exit {result.returncode}: {detail}")
        return result

    def copy(self, source, node, destination):
        self.run("cp", str(source), f"{node}:{destination}")


class Node:
    def __init__(self, docker, name):
        self.docker = docker
        self.name = name

    def run(self, *command, input_bytes=None, detached=False, check=True, label=None):
        flags = ["-d"] if detached else ["-i"]
        return self.docker.run(
            "exec", *flags, "--user", "fixture", self.name, *command,
            input_bytes=input_bytes, label=label, check=check,
        )

    def cli(self, *arguments, **kwargs):
        kwargs.setdefault("label", f"{self.name} {' '.join(arguments[:2])}")
        return self.run(BINARY, "--data-dir", PROFILE, *arguments, **kwargs)

    def json(self, *arguments):
        return json.loads(self.cli(*arguments).stdout)

    def processes(self):
        result = self.docker.run("top", self.name, "-eo", "pid,pgid,args", "-ww")
        return [line.split(maxsplit=2) for line in result.stdout.decode().splitlines()[1:]]

    def credential_broker(self):
        # Run the distribution's socket-activated credential service inside
        # the isolated container, with its own machine ID and Host secret.
        self.docker.run(
            "exec", "--user", "root", self.name, "sh", "-c",
            "set -eu; mkdir -p /run/systemd; : > /etc/machine-id; systemd-machine-id-setup",
            label=f"{self.name} machine ID initialization",
        )
        socket = "/run/systemd/io.systemd.Credentials"
        self.docker.run(
            "exec", "--detach", "--user", "root", self.name, "sh", "-c",
            'exec systemd-socket-activate --listen="$1" --accept '
            '--fdname=varlink /usr/bin/systemd-creds', "start-credential-broker", socket,
            label=f"{self.name} systemd credential broker",
        )
        retry(
            lambda: self.run("test", "-S", socket, check=False).returncode == 0,
            f"{self.name} systemd credential socket",
        )
        self.docker.run("exec", "--user", "root", self.name, "chmod", "0666", socket)
        marker = b"browser fixture credentials probe"
        encrypted = self.run(
            "systemd-creds", "encrypt", "--user", "--with-key=host",
            "--name=octoii-fixture-probe", "-", "-", input_bytes=marker,
            label=f"{self.name} systemd user credential encryption",
        ).stdout
        decrypted = self.run(
            "systemd-creds", "decrypt", "--user", "--newline=no",
            "--name=octoii-fixture-probe", "-", "-", input_bytes=encrypted,
            label=f"{self.name} systemd user credential decryption",
        ).stdout
        assert decrypted == marker

    def daemon(self, workspace):
        self.credential_broker()
        key = secrets.token_hex(32).encode() + b"\n"
        self.run("mkdir", "--", WORKSPACE)
        self.cli("init", "--unlock-key-stdin", input_bytes=key)
        self.run(
            "sh", "-c",
            'export RUST_LOG=octoii_daemon=debug; exec "$1" serve --data-dir "$2" --no-relay > "$3" 2>&1',
            "start-daemon", DAEMON, PROFILE, f"{DIRECTORY}/daemon.log", detached=True,
        )

        def unlock():
            return self.cli("daemon", "unlock", "--unlock-key-stdin",
                            input_bytes=key, check=False).returncode == 0

        retry(unlock, f"{self.name} Linux unlock")
        profile = retry(
            lambda: self.json("peer", "status")["Hosts"][0],
            f"{self.name} signed Host profile",
        )
        session = self.cli("session", "create", "--workspace", WORKSPACE,
                           "--workspace-id", workspace, "--title", "Browser fixture").stdout
        return profile["host_id"], session.decode().strip()


def pair(receiver, origin, workspace):
    scope = ["--workspace", workspace, "--ceiling", "full"]

    def exchange(node, step, *command):
        result = node.json("peer", *command)["Exchange"]
        assert result["step"] == step, result["step"]
        return result

    invite = exchange(receiver, "share_invite", "invite", *scope)
    response = exchange(origin, "share_response", "join", invite["token"], *scope)
    challenge = exchange(receiver, "share_challenge", "join", response["token"])
    review = exchange(origin, "confirm_challenge", "join", challenge["token"])
    assert review["sas"] == challenge["sas"]
    confirmation = exchange(
        origin, "share_confirmation", "join", challenge["token"], "--sas", review["sas"],
    )
    review = exchange(receiver, "confirm_peer", "join", confirmation["token"])
    assert review["sas"] == challenge["sas"]
    receipt = exchange(
        receiver, "share_receipt", "join", confirmation["token"], "--sas", review["sas"],
    )
    exchange(origin, "enrolled", "join", receipt["token"])


def browser_handle(opened, session):
    assert opened["session"] == session
    return f'{session}/{bytes(opened["id"]).hex()}'


def check_capture(origin, handle, receiver_id, dimensions):
    view = origin.json("browser", "observe", handle, "--screenshot", "--json")["observed"]
    capture = view["screenshot"]
    assert (capture["width"], capture["height"]) == dimensions
    content = capture["evidence"]["artifact"]["content"]
    assert content["origin"] == receiver_id
    digest = bytes(content["digest"]).hex()
    png = origin.cli("proc", "read", f"{receiver_id}/artifact:{digest}").stdout
    assert len(png) == content["size"]
    assert png.startswith(b"\x89PNG\r\n\x1a\n")
    assert struct.unpack_from(">II", png, 16) == dimensions
    result = origin.run("b3sum", "-", input_bytes=png)
    assert result.stdout.decode().split()[0] == digest
    print(f"Verified signed screenshot and fetched {dimensions[0]}×{dimensions[1]} PNG")


def managed_chromium(node):
    live = node.processes()
    for pid, group, args in live:
        profile = next(
            (item.removeprefix("--user-data-dir=") for item in args.split()
             if item.startswith("--user-data-dir=/tmp/octoii-chromium-1000/profile-")),
            None,
        )
        if profile and pid == group and "--remote-debugging-pipe" in args:
            if any(other_group == group and "--type=renderer" in other_args
                   for _, other_group, other_args in live):
                return group, profile
    return None


def exercise(origin, receiver):
    workspace = secrets.token_hex(16)
    origin_id, session = origin.daemon(workspace)
    receiver_id, _ = receiver.daemon(workspace)
    assert origin_id != receiver_id
    pair(receiver, origin, workspace)
    print("Enrolled two independent Hosts with matching SAS and Full workspace grants")

    rules = [
        {"peer": origin_id, "workspace": workspace, "generation": 1, "port": port}
        for port in (PORT, FRAME_PORT)
    ]
    receiver.run(
        "sh", "-c", 'umask 077; cat > "$1"',
        "write-browser-policy", f"{PROFILE}/browser-ports.json",
        input_bytes=json.dumps(rules).encode(),
    )
    receiver.run("python3", f"{DIRECTORY}/fixture.py", "--serve", detached=True)
    retry(
        lambda: receiver.run(
            "python3", "-c", f"import urllib.request; urllib.request.urlopen('http://127.0.0.1:{PORT}/')",
            check=False,
        ).returncode == 0,
        "receiver loopback fixture",
    )
    opened = origin.json(
        "browser", "open", "--host", receiver_id, "--port", str(PORT),
        "--session", session, "--width", "800", "--height", "600",
        "--color-scheme", "light", "--json",
    )["opened"]
    handle = browser_handle(opened, session)
    print("Opened Linux Chromium on the authenticated receiver")

    def observe():
        return origin.json("browser", "observe", handle, "--json")["observed"]

    def find_element(label, role):
        return retry(
            lambda: next((element["ref"] for element in observe()["elements"]
                          if element["role"].lower() == role
                          and element["name"] == label), None),
            f"observed {role} {label or '(redacted name)'}",
        )

    def click(label, outcome):
        origin.cli("browser", "act", handle, "click", find_element(label, "button"))
        retry(lambda: observe()["state"]["title"] == outcome, outcome)

    retry(lambda: observe()["state"]["title"] == "Octoii entry", "receiver document title")
    group, profile = retry(lambda: managed_chromium(receiver), "receiver Chromium and renderer")
    receiver.run("test", "-d", profile, label="live receiver Chromium profile")
    check_capture(origin, handle, receiver_id, (800, 600))
    click("Check viewport theme", "Light viewport worked")
    click("Run main action", "Main action worked")
    click("Run nested action", "Nested action worked")
    print("Verified a main document action and a cross-origin iframe action")
    origin.cli("browser", "act", handle, "type", find_element("", "textbox"),
               "typed fixture", "--clear")
    retry(lambda: observe()["state"]["title"] == "Text input worked", "text input event")
    origin.cli("browser", "act", handle, "select", find_element("", "combobox"),
               "confirmed")
    retry(lambda: observe()["state"]["title"] == "Select worked", "select change event")
    print("Verified typed and selected input through page events")
    origin.cli("browser", "act", handle, "click", find_element("Open test dialog", "button"))
    origin.cli("browser", "act", handle, "dialog", "--accept", "--prompt-text", "verified")
    retry(lambda: observe()["state"]["title"] == "Dialog worked", "native dialog")
    print("Verified a native prompt with the typed dialog operation")
    origin.cli("browser", "act", handle, "resize", "--width", "640", "--height", "480",
               "--color-scheme", "dark")
    click("Check viewport theme", "Dark viewport worked")
    print("Verified light-to-dark matchMedia after viewport resize")
    check_capture(origin, handle, receiver_id, (640, 480))
    origin.cli("browser", "close", handle)
    assert origin.json("browser", "list", "--session", session, "--json")["listed"] == []
    assert origin.cli("browser", "observe", handle, check=False).returncode != 0
    retry(
        lambda: not any(
            current_group == group or profile in args or "chrome_crashpad_handler" in args
            for _, current_group, args in receiver.processes()
        ) and receiver.run("test", "!", "-e", profile, check=False).returncode == 0,
        "closed receiver Chromium process group, renderer, Crashpad and private profile",
    )
    print("Closed the browser and verified its handle, processes and private profile were gone")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--docker-host", required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--binary", required=True, type=pathlib.Path)
    parser.add_argument(
        "--receiver-seccomp-unconfined",
        action="store_true",
        help="Permit Chromium to establish its own namespace sandbox inside the disposable VM",
    )
    args = parser.parse_args()
    sibling_daemon = args.binary.with_name("octoii-daemon")
    if not sibling_daemon.is_file():
        parser.error(f"missing sibling resident executable {sibling_daemon}")
    docker = Docker(args.docker_host)
    prefix = f"octoii-browser-e2e-{secrets.token_hex(5)}"
    with contextlib.ExitStack() as cleanup:
        docker.run("network", "create", "--internal", prefix)
        cleanup.callback(docker.run, "network", "rm", prefix)
        nodes = []
        for role in ("origin", "receiver"):
            name = f"{prefix}-{role}"
            options = []
            if role == "receiver" and args.receiver_seccomp_unconfined:
                options = ["--security-opt", "seccomp=unconfined"]
            docker.run(
                "run", "--detach", "--init", "--name", name, "--hostname", role,
                "--network", prefix, "--shm-size", "256m", "--pull", "never",
                *options, args.image, "sleep", "infinity",
            )
            cleanup.callback(docker.run, "rm", "--force", "--volumes", name)
            docker.copy(args.binary, name, BINARY)
            docker.copy(sibling_daemon, name, DAEMON)
            docker.copy(pathlib.Path(__file__).resolve(), name, f"{DIRECTORY}/fixture.py")
            nodes.append(Node(docker, name))
        engine = nodes[1].run("chromium", "--version").stdout.decode().strip()
        print(engine)
        try:
            exercise(*nodes)
        except (AssertionError, RuntimeError, KeyError):
            for node in nodes:
                tail = node.run("tail", "-n", "16", f"{DIRECTORY}/daemon.log", check=False)
                if tail.returncode == 0:
                    print(f"{node.name} {tail.stdout.decode(errors='replace')}", file=sys.stderr)
            raise


if __name__ == "__main__":
    serve() if sys.argv[1:] == ["--serve"] else main()
