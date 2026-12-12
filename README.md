# Octoii

A clean-slate **Zig 0.17.1** microkernel, terminal runtime, capability-based remote transport, and frozen C ABI (`liboctoii.a`) built directly from [RFC-0000](docs/rfcs/0000-open-terminal-protocols.md) through [RFC-0005](docs/rfcs/0005-clients-and-native-shells.md).

## Architecture

```text
octoii/
├── build.zig / build.zig.zon # Zig 0.17.1 build graph (ghostty-vt, lz4, quickjs-ng, TranslateC)
├── include/                  # Frozen C ABI headers (octoii.h, octoii_tunnel.h, siphon.h)
├── docs/
│   ├── adr/                  # Engineering stack decisions (ADR-0001)
│   └── rfcs/                 # Sole source of truth (RFC-0000 .. RFC-0005)
└── src/
    ├── cbor/                 # Deterministic RFC 8949 §4.2 CBOR codec + comptime reflection
    ├── core/                 # Typed IDs, 9 canonical KernelErrors, Session, Proc, Grant, Ask, Event, Artifact
    ├── osc/                  # Streaming OSC 133/7900/7901/7577/7/8/52 parser & constant-time HMAC gate
    ├── stream/               # DEC 2026 / 8ms FrameBatcher, official C lz4 (2 MiB cap), ViewportCheckpoint
    ├── layout/               # SplitTree, TabLayout, SessionLayout JSON + invariants
    ├── protocol/             # octoii/v1 WireFrame & RpcCall/RpcReply over CBOR
    ├── tunnel/               # Thin Zig wrapper over octoii-tunnel-ffi C ABI (E2EE QUIC)
    ├── storage/              # O1 versioned envelopes, atomic 0600 LocalStore, VolumeStore + libsiphon
    ├── sandbox/              # FsScope, verified mounts, macOS Seatbelt & Linux Landlock
    ├── vault_proxy/          # SSRF-checked egress proxy, TLS, secret injection & streaming redaction
    ├── daemon/               # Ring 0 Microkernel, native ghostty-vt PTY, Pipe, NFA grep, UDS + QUIC, Pressure Guard
    ├── client/               # Multiplexed UDS + QUIC client SDK (TerminalHandle, EventStreamHandle)
    ├── cli/                  # RFC-0003 CLI (`doctor`, `status`, `inbox`, `reply`, `wait`, `daemon`, `shell-init`, ...)
    ├── services/             # Home JSONC/Memory, ScheduleEngine, MCP clients (Rug-Pull guard), QuickJS-ng CodeMode
    └── ffi/                  # Frozen 51-symbol RFC-0005 C ABI (`liboctoii.a` + `include/octoii.h`)
```

## Prerequisites

- **Zig 0.17.1** (`minimum_zig_version = "0.17.1"`)
- Prebuilt native artifacts for external first-party FFI libraries:
  - `octoii-tunnel-ffi` (`liboctoii_tunnel_ffi.a`) — discovered automatically from `../octoii-tunnel/target/release` or `../../octoii-works/octoii-tunnel/target/release`, or override via `-Dtunnel-lib-dir=<path>` / `OCTOII_TUNNEL_LIB_DIR`
  - `libsiphon` (`libsiphon.{dylib,so}`) — discovered automatically from `../siphon/target/release`, or override via `-Dsiphon-lib-dir=<path>` / `OCTOII_SIPHON_LIB_DIR`

## Build & Verify

```bash
# Format check
zig fmt --check build.zig src

# Full Debug test suite (leak-checked via SafeAllocator + built-in Smith fuzz targets)
zig build test --summary all

# Production ReleaseSafe build & test
zig build -Doptimize=ReleaseSafe
zig build test -Doptimize=ReleaseSafe --summary all
```

### Build Outputs

- `zig-out/bin/octoii` — standalone CLI & daemon binary (`octoii doctor --json`, `octoii daemon run`, ...)
- `zig-out/lib/liboctoii.a` — static C ABI library exporting all 51 `octoii_*` symbols
- `zig-out/include/octoii.h` — frozen `OCTOII_ABI_VERSION = 1` header for C / Swift / `OctoiiKit` consumers

## Engineering Guide & Roadmap

- [AGENTS.md](AGENTS.md) — Zig 0.17.1 syntax contract, allocator rules, and verification gates
- [docs/adr/0001-implementation-stack.md](docs/adr/0001-implementation-stack.md) — dependency stack & architecture assembly
- [docs/ROADMAP.md](docs/ROADMAP.md) — completed baseline (Phase 0–5) and Stage 1–4 execution milestones

## License

Octoii is available under the [MIT License](LICENSE). External libraries retain
their own licenses. The current build requires a separately supplied legacy
`libsiphon` binary, which is not distributed with this repository.
