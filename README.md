# Octoii (v2 Architecture)

A local-first, end-to-end encrypted, multi-device native personal AI Agent built from scratch on **Siphon `v0.0.3`**, **`octoii-ai 0.0.2`**, **`octoii-tunnel 0.0.1`**, **QuickJS-NG `v0.18.0`**, and **Octara `0.0.2`** (120Hz pure-Rust GPU UI for macOS & iOS).

## Baseline Targets

- **Rust Toolchain**: Edition `2024`, MSRV `1.100`
- **State, Sync, Durable & Sandbox**: `siphon` **`v0.0.3`** (standard Cargo git tag `v0.0.3` from private `devxiyang/siphon`, **not** vendored; local `[patch]` for co-development)
- **Models & Multimodal AI**: `octoii-ai` **`0.0.2`** (public `crates.io` — unified vocabulary, multimodal `InputContent`, model catalogue, credentials, provider drivers)
- **P2P + Relay + ICE Transport**: `octoii-tunnel` **`0.0.1`** (public `crates.io` — key-addressed QUIC multi-ALPN transport over Direct / ICE / Relay, reusing Siphon Ed25519 `DeviceId`)
- **Deterministic Script Sandbox**: `quickjs-ng` **`v0.18.0`** (isolated inside `octoii-script` for bounded, seeded, replayable `execute` JavaScript)
- **Native UI (O3–O4)**: `octara` **`0.0.2`** (public `crates.io` — macOS & iOS 120Hz GPU UI)

## Core Principles

- **Raycast-Feel Native UX & Resident Background**: Pure-Rust 120Hz Octara `0.0.2` GPU UI (`crates/octoii-ui` shared across `apps/octoii-desktop` and `apps/octoii-mobile`) — zero Electron, zero local HTTP server, `< 100 ms` cold start, `< 3 ms` `⌘K` search, O(1) structural-sharing `ReactiveStore` (`siphon-db::KeyDiff` + `LiveEventBus`). On macOS desktop, a lightweight resident `octoii-daemon` (`launchd` / `SMAppService`) stays alive in the background even after the desktop app is closed (`⌘W` / `⌘Q`), while `octoii-desktop` and `octoii-cli` read encrypted Siphon stores directly in-process via lock-free `TokioPackReader` and exchange live streams/commands over a binary local Unix Domain Socket. On iOS, `octoii-mobile` embeds `octoii-runtime` + Siphon directly in-process as an offline-first light peer (`< 24 MB` cache).
- **Local-First & Offline-Capable**: Every device (Mac, iPhone, Linux VPS, optional Cloudflare Durable Object) is a peer over encrypted per-Thread Siphon `Scope`s. Concurrent local readers (`TokioPackReader`) and offline non-fenced `inbox/` proposals (`commit_non_fenced`) let CLI, UI, and offline mobile devices read and queue messages even while another node holds the execution Lease.
- **Battle-Tested Product Depth**: Full `octoii-ai` multimodal & catalogue integration, deterministic QuickJS-NG `execute` scripts with replayable settlements, Effect + Shell-AST permission engine (`default` / `auto` second-model review / `full-access` + persistent project `Grants`), zero-copy `Window`/`Compaction`, and clean `Extension`/`Registrar` composition.
- **Zero-Trust E2EE by Default**: Conversations, Views, Artifacts, Memory, and Secrets sync end-to-end encrypted through untrusted relays / Cloudflare R2 + DO (`octoii-edge::SyncHubHandler`, `wasm32`-verified) or P2P transports.

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — Complete 0→1 architecture: 4-foundation stack, Siphon Scope schemas, `AgentMachine`, `octoii-ai`, deterministic QuickJS `execute`, Effect permissions, `Window`/`Compaction`, `Extension`/`Registrar`, `octoii-runtime` + `ReactiveStore`, unified `View`/`ViewRef`, and O1–O4 roadmap.
- [docs/IMPLEMENTATION_SPEC.md](docs/IMPLEMENTATION_SPEC.md) — Detailed crate-by-crate engineering specification aligned to Siphon `v0.0.3`, `octoii-ai 0.0.2`, and `quickjs-ng v0.18.0`.
