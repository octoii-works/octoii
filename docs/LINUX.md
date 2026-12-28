# Linux acceptance

> Historical reference for the [archived runtime](https://github.com/octoii-works/octoii/tree/archive/agent-runtime-v1). See the [roadmap](ROADMAP.md) for current coverage.

The Linux suites run compiled artifacts directly on the target. Zig and the dependency cache are needed only on the build machine. Run the target checks as a regular user with a writable working directory, a POSIX shell, loopback networking and a working PTY. The CLI probes use temporary homes and local model fixtures. Keep live credentials and real Thread directories out of the bundle.

## Build the bundle

Use Zig 0.17.1 from the repository root. Select the CPU and libc of the target machine. Repeat with `mode=ReleaseSafe` for the optimized checks.

```sh
set -eu
target=aarch64-linux-musl
mode=Debug
bundle="$(mktemp -d)"
prefix="$bundle/zig-out"
zig build install test-bins native-probe registered-probe \
    -Dtarget="$target" -Doptimize="$mode" --prefix "$prefix"
zig cc -target "$target" -std=c11 -Wall -Werror -I"$prefix/include" \
    probes/embed.c "$prefix/lib/liboctoii.a" -lm -o "$prefix/embed-host"
zig build embed -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe --prefix "$prefix"
mkdir -p "$bundle/docs" "$bundle/probes"
cp docs/config.schema.json "$bundle/docs/"
for probe in config model_switch provider projection retry recovery shell stream compaction terminal login registered; do
    cp "probes/$probe.py" "$bundle/probes/"
done
cp probes/embed.mjs probes/disk_full.py "$bundle/probes/"
printf '%s\n' "$bundle"
```

The `test-bins` step installs the library and CLI test executables without running them on the build machine. The WASI build adds a reactor alongside those executables. Transfer the bundle to a machine of the selected architecture, preserving executable modes. The same commands with `target=x86_64-linux-gnu.2.31` target glibc 2.31 or later.

## Run on Linux

Run in the bundle directory with Python 3, the Python `jsonschema` package and Node.js with WASI Preview 1 support. The fixture server listens on loopback only. Shell probes run real commands in temporary workspaces.

```sh
set -eu
uname -sm
id
python3 --version
node --version
zig-out/bin/octoii --version
zig-out/bin/octoii-test-core
zig-out/bin/octoii-test-cli
for probe in config model_switch provider projection retry recovery shell stream compaction terminal login registered; do
    python3 "probes/$probe.py"
done
node --no-warnings probes/embed.mjs zig-out/bin/octoii-native-probe \
    zig-out/embed-host zig-out/bin/octoii-reactor.wasm
```

## Optional storage pressure check

Use a disposable Linux guest with 4 KiB pages. In the guest's startup script, create a separate mount for the test user. The example assumes UID 1000. The workspace and the system temporary directory must be on another filesystem.

```sh
mkdir /quota
mount -t tmpfs -o size=512k,mode=0700,uid=1000 tmpfs /quota
```

As the regular user, run `python3 probes/disk_full.py /quota` in the bundle. The probe rejects root execution, ordinary directories, nonempty mounts, other filesystem types and unexpected capacity. It writes at most 129 blocks to a temporary file inside the dedicated mount. Closing the guest discards the mount.

The fixture uses a local provider and one fixed Shell command. It verifies the committed journal prefix, the physical partial append or failed image Blob and the outcome after two separate CLI restarts. Direct and scripted commands run exactly once. The two unknown outcomes remain in reconciliation. A failed commit before dispatch cannot create the marker until the next process has recovered and committed the action.

## JSONL verification

The updated Debug build ran on aarch64-linux-musl under UID 1000 in the isolated Linux VM described below. All 173 core tests, six CLI tests, twelve Python suites and 44 native, C and Wasm host scenarios passed. Each storage pressure case passed two restarts. The five boundaries cover a pending intent, a partial journal line, an image Blob, a dispatched Shell command and a script awaiting its Shell result. The host sees one command execution across both restarts in each post-dispatch case.

## Earlier execution record before the JSONL refactor

On 2026-12-27 a Linux 6.12.123 virtual machine ran the checks under UID 1000 on an Apple Silicon Mac. The guest used Alpine 3.22 packages, musl 1.2.5, Python 3.12.16, jsonschema 4.23.0 and Node 22.24.0. It had a RAM-backed filesystem, a serial console, PTYs and a loopback interface. No host directories or external network adapter were attached.

| Target | Execution | Result |
| --- | --- | --- |
| aarch64-linux-musl Debug and ReleaseSafe | ARM64 guest | Both builds passed 209 core and 6 CLI tests, 12 standard Python probe suites, five ENOSPC scenarios and 50 native, C and Wasm host runs. |
| x86_64-linux-musl Debug | QEMU 10.0 user mode in the same guest | 209 core and 6 CLI tests passed. |
| x86_64-linux-gnu.2.31 ReleaseSafe | QEMU 10.0 user mode with glibc 2.36 | 209 core and 6 CLI tests, the local HTTP and registered provider probes, and 50 host runs passed. |

The ARM64 guest executes ARM64 instructions directly. The x86_64 rows measure functional behavior under translation. They do not establish timings on physical x86_64 hardware. The RAM-backed filesystem exercises Linux API behavior and injected interruptions. Physical power loss remains outside this test.

## What the tests detect

The first checked musl run stopped in QuickJS-ng while locating the header of an allocated object. Without a definition from a standard header, the bundled C utilities defined `offsetof` using a null base pointer. The C runtime checks rejected that expression. The [translation unit](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/src/host/quickjs_runtime.c) includes `stddef.h` first so the compiler provides `__builtin_offsetof`. The checks remain enabled.

The minimal userland also exposed a test dependency on `/usr/bin/false`. The shell test uses the same `/bin/sh` required by the host to simulate a launcher that exits with status 73. It checks the exact exit code and verifies that the refused command did not create its marker file.

A second issue appeared when an optimized CLI compacted and forked a Thread in rapid succession. Linux assigned the same automatic modification time to both state files. The name tie-breaker picked the parent on four of twelve runs. The disk backend now sets the temporary file's modification time from the real clock before syncing and renaming it. This uses the filesystem's explicit timestamp precision. The probe checks both timestamps before issuing `-c` and verifies the selected Thread's identity and content after resumption.

The ARM64 Debug and ReleaseSafe builds each passed 64 consecutive fork-and-resume trials with no timestamp ties. This exercise ran on the guest's RAM filesystem. An explicitly requested Thread ID remains the reliable selection method when copying journals between filesystems, using a coarse timestamp format or changing the system clock.

To repeat the fork trials from the bundle root, set `exe` to the CLI path and run the following in a shell.

```sh
exe="$PWD/zig-out/bin/octoii"
PYTHONPATH=probes python3 - "$exe" <<'PY'
from http.server import HTTPServer
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from compaction import Endpoint, scenario

with HTTPServer(("127.0.0.1", 0), Endpoint) as server:
    thread = Thread(target=server.serve_forever)
    thread.start()
    try:
        for _ in range(64):
            with TemporaryDirectory() as home:
                scenario(Path(sys.argv[1]), server, home, "fork")
    finally:
        server.shutdown()
        thread.join()
PY
```
