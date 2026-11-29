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

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — Complete 0→1 architecture: 4-foundation stack, Siphon Scope schemas, `AgentMachine`, `octoii-ai`, deterministic QuickJS `execute`, Effect permissions, `Window`/`Compaction`, `Extension`/`Registrar`, `octoii-runtime` + `ReactiveStore`, unified `View`/`ViewRef`, and O1–O4 roadmap.
- [docs/IMPLEMENTATION_SPEC.md](docs/IMPLEMENTATION_SPEC.md) — Detailed crate-by-crate engineering specification aligned to Siphon `v0.0.3`, `octoii-ai 0.0.2`, and `quickjs-ng v0.18.0`.
