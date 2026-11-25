# Octoii (v2 Architecture)

A local-first, end-to-end encrypted, multi-device native personal AI Agent built from scratch on **Siphon `0.0.1`** (storage, E2EE sync, durable state machine, OS sandbox) and **Octara `0.0.1`** (120Hz pure-Rust GPU UI for macOS & iOS).

## Baseline Targets

- **Rust Toolchain**: Edition `2024`, MSRV `1.100`
- **Substrate**: `siphon` **`0.0.1`** (standard Cargo git tag `v0.0.1` from private `devxiyang/siphon`, **not** vendored; local `[patch]` for co-development)
- **Native UI**: `octara` **`0.0.1`** (standard public `crates.io` dependency `"0.0.1"`)

## Core Principles

- **Raycast-Feel Native UX**: Single native Rust binary on macOS and iOS embedding `octoii-core` + Siphon + Octara directly in-process—zero Electron, zero local HTTP serialization overhead, `< 100 ms` cold start, `< 3 ms` `⌘K` search, 120Hz reactive UI bound directly to `siphon-db` diffs.
- **Local-First & Offline-Capable**: Every device (Mac, iPhone, Linux VPS, optional Cloudflare Durable Object) is a peer over encrypted per-Thread Siphon `Scope`s. Read, search, review Views, queue messages, and approve actions offline; sync in 1 RTT on reconnect.
- **Seamless Multi-Device Continuity**: Single-writer Lease/Epoch fencing guarantees zero split-brain execution across Mac ↔ VPS ↔ Cloudflare DO, while `EffectOutcome::Interrupted` prevents blind replay of side effects on crashes or handoffs.
- **Device-Aware Capability Routing**: Run LLM reasoning anywhere while routing `read`/`edit`/`shell`/`terminal` transparently via `siphon-sandbox` (`LocalExec` / `RemoteExec`) to the device hosting the workspace.
- **Zero-Trust E2EE by Default**: Conversations, Views, Artifacts, Memory, and Secrets sync end-to-end encrypted through untrusted relays / Cloudflare R2 + DO or direct iroh P2P.

## Headless development

`cargo run -p octoii-cli -- --help` lists the local commands. Initialize a profile with `octoii init`, create a thread with `octoii new`, and queue a message with `octoii chat <thread-id> <message> --queue`. Configure a provider credential using `octoii secrets set openai` or `octoii secrets set anthropic` before running live chat or the daemon.

Siphon opens a PackStore exclusively. Use one Octoii process per profile and keep each identity directory on its original device. The daemon can replicate its encrypted scopes to a configured hub. The shared ref authority used by the core lease-handoff simulation still needs production wiring for multi-device execution.

Run `cargo run -p octoii-edge --bin octoii-hub -- --help` for the standalone relay. Provision it with the public key from `octoii devices authority` and the current signed Catalog, Memory, and Thread rosters from `octoii devices roster`.

The optional `octoii daemon --webhook-listen 127.0.0.1:PORT` endpoint accepts JSON at `POST /webhook` with the bearer token stored as the `webhook` secret. Use a TLS reverse proxy to accept requests from outside the host.

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — Complete 0→1 architecture: Siphon Scope schemas, `AgentMachine`, dual-channel streaming vs durability, multi-device capability routing, refined tool surface, unified `View`/`ViewRef`, Octara UI binding, workspace layout, and O1–O4 roadmap.
- [docs/IMPLEMENTATION_SPEC.md](docs/IMPLEMENTATION_SPEC.md) — Scope schemas, O1 and O2 contracts, and milestone acceptance checks.
