# Octoii (v2 Architecture)

A local-first, end-to-end encrypted, multi-device native personal AI Agent built on **Siphon `v0.0.3`**, **`octoii-ai 0.0.2`**, **`octoii-tunnel 0.0.1`**, **QuickJS-NG `v0.18.0`**, and **Octara `0.0.12`**.

## Baseline Targets

- **Rust Toolchain**: Edition `2024`, MSRV `1.100`
- **State, Sync, Durable & Sandbox**: `siphon` **`v0.0.3`** (standard Cargo git tag `v0.0.3` from private `devxiyang/siphon`, **not** vendored; local `[patch]` for co-development)
- **Models & Multimodal AI**: `octoii-ai` **`0.0.2`** (public `crates.io` — unified vocabulary, multimodal `InputContent`, model catalogue, credentials, provider drivers)
- **P2P + Relay + ICE Transport**: `octoii-tunnel` **`0.0.1`** (public `crates.io` — key-addressed QUIC multi-ALPN transport over Direct / ICE / Relay, reusing Siphon Ed25519 `DeviceId`)
- **Deterministic Script Sandbox**: `quickjs-ng` **`v0.18.0`** (isolated inside `octoii-script` for bounded, seeded, replayable `execute` JavaScript)
- **Native UI (O3–O4)**. Octara **`0.0.12`** supplies the layout kernel, editor protocol, native scrolling, and direct Apple Metal rendering. The Apple targets are macOS 15.4+ and iOS 18.4+. [Published crate](https://crates.io/crates/octara/0.0.12) · [Release source](https://github.com/octoii-works/octara/commit/1834cac2fe06d76be69af9eae0c2f1004308f9d0)

## Core Principles

- **Native UI and resident background execution**. The portable app composes shared state and design, workspace views, and settings across four UI crates. On macOS, the desktop and CLI read encrypted state through `TokioPackReader` and exchange commands and live updates with the daemon over a binary local socket. The daemon continues running after `⌘W` or `⌘Q`. An iOS host embeds the runtime and Siphon in process.
- **Paged transcripts and per-thread drafts**. The transcript opens near the latest message and loads earlier events as you scroll up. It keeps your reading position through streaming and thread switches. Drafts and caret positions follow each thread, and queued follow-ups survive interruption or restart.
- **Local-First & Offline-Capable**: Every device (Mac, iPhone, Linux VPS, optional Cloudflare Durable Object) is a peer over encrypted per-Thread Siphon `Scope`s. Concurrent local readers (`TokioPackReader`) and offline non-fenced `inbox/` proposals (`commit_non_fenced`) let CLI, UI, and offline mobile devices read and queue messages even while another node holds the execution Lease.
- **Battle-Tested Product Depth**: Full `octoii-ai` multimodal & catalogue integration, deterministic QuickJS-NG `execute` scripts with replayable settlements, Effect + Shell-AST permission engine (`default` / `auto` second-model review / `full-access` + persistent project `Grants`), zero-copy `Window`/`Compaction`, and clean `Extension`/`Registrar` composition.
- **Zero-Trust E2EE by Default**: Conversations, Views, Artifacts, Memory, and Secrets sync end-to-end encrypted through untrusted relays / Cloudflare R2 + DO (`octoii-edge::SyncHubHandler`, `wasm32`-verified) or P2P transports.

## Optional daemon control plane

Build with the `control-plane` feature and start a foreground daemon with an explicit loopback listener.

```sh
cargo run -p octoii-cli --features control-plane -- daemon --control-plane-listen 127.0.0.1:7171
```

The HTTP/1.1 service provides a capability manifest at `/.well-known/octoii-manifest.json`. Add `?thread=<thread-id>` to `/api/thread`, `/api/thread-events`, `/api/thread-events/stream`, and `/mcp`. Thread events use the native durable cursor. Pass `since=<cursor>` for the next batch of up to 64 events, or send `Last-Event-ID` to resume the SSE stream. MCP exposes the thread and event-batch reads as tools.

Each thread request requires an `Authorization: Siphon <hex>` header containing an encoded `SignedRequest` from a device with `Read` permission in the current thread roster. Use action `1`, the thread's scope and current roster ID and key epoch, a fresh nonce, and a timestamp within 30 seconds. Compute the payload digest with BLAKE3 derive-key context `octoii/v2/control-plane`. In order, hash the daemon device ID bytes, HTTP method, exact path and query, `Last-Event-ID` header bytes, and raw request body. Prefix each field with its byte length as a little-endian `u64` and encode absent fields as empty. Sign the envelope with the device key. Resuming a stream requires a fresh signature for the new cursor.

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — Complete 0→1 architecture: 4-foundation stack, Siphon Scope schemas, `AgentMachine`, `octoii-ai`, deterministic QuickJS `execute`, Effect permissions, `Window`/`Compaction`, `Extension`/`Registrar`, `octoii-runtime` + `ReactiveStore`, unified `View`/`ViewRef`, and O1–O4 roadmap.
- [docs/IMPLEMENTATION_SPEC.md](docs/IMPLEMENTATION_SPEC.md) — Detailed crate-by-crate engineering specification aligned to Siphon `v0.0.3`, `octoii-ai 0.0.2`, and `quickjs-ng v0.18.0`.
