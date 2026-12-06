# Octoii

Octoii organizes work as Workspace → Session → Proc. The resident daemon owns
execution and the display server projects it. A separate authenticated terminal
holder keeps interactive processes alive across daemon restarts.

## Run locally

The resident daemon loads a native Siphon library pinned by SHA-256. Put the
audited `libsiphon.dylib` or `libsiphon.so` beside its `siphon-sdk.lock`, next to the
executable. Development builds can point `OCTOII_SIPHON_LOCK` at the lock in a
trusted deployment directory.

```sh
python3 tools/siphon_sdk_lock.py "$ARTIFACT_DIR/libsiphon.dylib" > "$ARTIFACT_DIR/siphon-sdk.lock"
export OCTOII_SIPHON_LOCK="$ARTIFACT_DIR/siphon-sdk.lock"
cargo run -p octoii-cli -- init
cargo run -p octoii-cli -- session create --workspace "$PWD" --title "Local work"
cargo run -p octoii-cli -- proc list
```

Run `octoii --skill` for the process and display commands. The Builtin driver takes
its default model from `OCTOII_MODEL` and reads the configured provider's credential
from the resident host environment. The optional `harnesses` feature enables the
structured ACP and Direct protocol drivers.

Rust edition 2024 and MSRV 1.100. The Apple deployment baselines are macOS 15.4
and iOS 18.4.

## Specifications

- [Agent-OS ProcKernel](docs/rfcs/0001-agent-os-proc-kernel.md)
- [Siphon and the VolumeStore boundary](docs/rfcs/0002-siphon-slimming-and-state-store.md)
- [Persistent terminal protocol](docs/rfcs/0003-octoii-term-spec.md)
- [Octara Display Server](docs/rfcs/0004-octara-display-server.md)
