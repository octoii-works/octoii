# Octoii v2.3 — Implementation Specification (Core Kernel + `octoii-tunnel` + Resident Desktop Daemon & Shared `Octara 0.0.9` UI)

> **Foundations**:
> - `siphon-*`: `git = "ssh://git@github.com/devxiyang/siphon.git", tag = "v0.0.3"`
> - `octoii-ai`: `"0.0.2"` (`crates.io`)
> - `octoii-tunnel`: `"0.0.1"` (`crates.io`, native & `aarch64-apple-ios`; excluded from `wasm32` `SyncHubHandler`)
> - `quickjs-ng`: `v0.18.0` (embedded C11 inside `crates/octoii-script` only)
> - `octara`: `"0.0.9"` (`crates.io`, O3–O4 desktop/mobile apps; shared `crates/octoii-ui` binds `RuntimeHandle` + O(1) `ReactiveStore` into Octara `TaskCx` / `Signal` / `StateList` / `TextBuffer`)

---

## 0. Workspace Layout & Mandatory Rules

```text
octoii/
├── Cargo.toml
├── AGENTS.md
├── docs/
│   ├── ARCHITECTURE.md
│   └── IMPLEMENTATION_SPEC.md
├── crates/
│   ├── octoii-script/     # QuickJS-NG v0.18.0 deterministic replayable JS sandbox
│   ├── octoii-shell/      # Shell command line AST parser for Effect permission weighing
│   ├── octoii-core/       # Scope schemas, modular AgentMachine (agent/{mod,state,transition,script,io}),
│   │                      # octoii-ai 0.0.2, Permissions/Grants/Review, Window/Compaction,
│   │                      # View/ViewRef, Extension/Registrar, Routing, DST
│   ├── octoii-ext-std/    # True self-contained cross-platform extensions (iOS-safe, zero ToolRuntime monolith)
│   ├── octoii-ext-host/   # Optional desktop/host extensions (browser and native host drivers)
│   ├── octoii-edge/       # Zero-trust SyncHubHandler (wasm32), HubCoordinatedRefStore, peer sync and RemoteExec
│   ├── octoii-runtime/    # All-platform embeddable local node:
│   │                      # facade.rs (Send+Sync RuntimeHandle: InProcess worker & LocalDaemon UDS client),
│   │                      # node.rs, session.rs (OpenThread/ThreadSession/TurnOutcome),
│   │                      # runner/{mod,llm,compact,review,tool,files}.rs, history.rs,
│   │                      # reactive.rs (O(1) Arc structural sharing + full meta/state/live/PeerPath projection),
│   │                      # profile.rs, reader.rs, sync.rs, membership.rs, remote.rs, ipc.rs
│   ├── octoii-daemon/     # Always-on resident host (On-Demand Lease Scheduler, single Tunnel SYNC+EXEC,
│   │                      # local UDS binary control plane, launchd service helpers, Webhooks, pollers)
│   └── octoii-ui/         # (O3) Platform-agnostic Octara 0.0.9 responsive UI (desktop 3-pane + mobile compact)
└── apps/
    ├── octoii-cli/        # Fast CLI (TokioPackReader direct-read + local daemon UDS / standalone fallback)
    ├── octoii-desktop/    # (O3) macOS Octara 0.0.9 native GPU shell (connects to resident octoii-daemon)
    └── octoii-mobile/     # (O4) iOS Octara 0.0.9 native GPU shell (in-process octoii-runtime light peer)
```

### Mandatory Engineering Rules
1. Follow `AGENTS.md` strictly: Clean Code, small cohesive modules/functions, zero boolean flag parameters, KISS/YAGNI, zero legacy shims/aliases, one concept in one place, inline `#[cfg(test)] mod tests`.
2. **Pin all 5 Siphon crates to `tag = "v0.0.3"`** — never vendor Siphon, no `[patch]`, no C code outside `crates/octoii-script`, zero `unsafe` outside `crates/octoii-script`.
3. **Use `octoii-ai = "0.0.2"`** for all model calls, multimodal `InputContent`, `FileRef`, `Usage`, `catalogue::Model`, `Credentials`, and `Transport`.
4. **Zero warnings & cross-target clean**:
   - `cargo test --workspace`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - `cargo check -p octoii-edge --target wasm32-unknown-unknown`
   - `cargo check -p octoii-runtime --target aarch64-apple-ios --lib`
   - `cargo fmt --all -- --check`

---

## 1. Pillar 1 — True Self-Contained `Extension` & `Registrar` Architecture

### Root Cause Being Replaced
Previously `octoii-ext-std` used a monolithic 1150-line `ToolRuntime::run` switch, a central `declarations.rs`, a central `effect_of()` match, a central `audience()` match, hollow `macro_rules! extension!` wrappers, and a duplicate `Audience::Explorer` allowlist hardcoded inside `script.rs`.

### Target Design
1. **One Concept, One Place**:
   - Delete `ToolRuntime::run(...)`, `extensions.rs::effect_of(...)`, `extensions.rs::audience(...)`, `macro_rules! extension!`, and the central hardcoded `declarations()` table.
   - Each tool is a dedicated, self-contained `impl Tool` struct inside its own module (`coding.rs`, `artifact.rs`, `view.rs`, `web_fetch.rs`, `web_search.rs`, `watch.rs`, `thread.rs`, `delegate.rs`, `question.rs`, `process.rs` / `terminal.rs`, `memory.rs`, `skills.rs`, `mcp.rs`, `script.rs`) implementing `declaration()`, `effect()`, `audience()`, `exposure()`, and `exec()`.
2. **Composable Narrow Capability Injection (`ToolServices`)**:
   - Extensions receive lightweight shared services (`ToolServices<E, S>`: confined + optional unrestricted `Executor`, workspace root, `ScopeStorage` + `BlobStager`, `LiveEventBus`, `ProcessRegistry`, `ShellCapture`, `MemoryHost`, `ThreadHost`, `WebSearchProvider`, `McpRegistry`, clock) instead of a god-object dispatcher.
3. **Registrar-Driven `ExecuteExtension` (Zero Hardcoded Tool Lists)**:
   - `Registrar` exposes `tool_declarations(&self, audience: Audience) -> Vec<ToolDeclaration>` (or finalized snapshot) after all standard + host extensions (`octoii-ext-std` + `octoii-ext-host`, e.g., `browser`) have registered.
   - `ExecuteExtension` reads the finalized `Registrar` catalog (filtering `tool.exposure() != Exposure::Direct` and `tool.audience().admits(audience)`) instead of a hardcoded list.
   - Result: `Audience::Explorer` is enforced in one place (`Tool::audience()` + `permissions::weigh`), and `browser` or any future custom extension is automatically callable inside `tools.*` and discoverable via `search(query, limit?)`.

---

## 2. Pillar 2 — Dedicated `script/<outer_call_id>` Checkpoints, Batch Replay & Kernel Hardening

### 2.1 Multi-Script Support & Batch-Exact Deterministic Replay
- **Storage layout**:
  - `AgentState` stays tiny O(1) control metadata: replaces `active_script_state: Option<ScriptState>` with `active_scripts: BTreeMap<String, ScriptSlot>` keyed by `outer_call_id` (`ScriptSlot { outer: ToolEffectInput, checkpoint_key: Bytes, pending: BTreeMap<String, u32>, pending_batch: Vec<SettledCall>, now_ms: i64 }`).
  - Each active script persists its durable `ScriptCheckpoint` under its own fenced key `script/<outer_call_id>` (read via `AgentMachine::read_keys` on demand; deleted when the script completes, throws, or cancels). Large script sources or frozen tool catalogs live as FastCDC `BlobCap`s referenced by `ScriptCheckpoint`, keeping Prolly-tree records strictly below Siphon's 64 KiB node boundary!
- **Batch-Exact Replay (`batches: Vec<SettledBatch>`)**:
  - When a script yields `Progress::Waiting(calls)`, all newly emitted calls are recorded and routed through `AgentMachine`'s single permission/review/approval pipeline.
  - As calls in the active step settle, their outcomes collect in `pending_batch`. Once `pending` drains (or when a step batch completes), `AgentMachine` commits a `SettledBatch { time_ms, settlements: Vec<SettledCall> }` into `script/<outer_call_id>` and reschedules the outer `execute` effect.
  - On replay in `script.rs`, the engine executes `Script::start(&source, &host, began_ms)` and replays each historical `SettledBatch` with `script.settle(&batch_settlements, batch.time_ms)` while **tracking any still-unsettled calls emitted during earlier batches** (never overwriting/dropping newly emitted calls across interleaved `await` patterns such as `const p1 = a(); const p2 = b(); await p1; await c(); await p2;`).
- **Parallel `execute` Calls**: Two or more `execute` calls in the same `AssistantTurn` run and suspend independently under their own `outer_call_id` slots without clobbering each other.

### 2.2 `AgentMachine` & Compaction/Review Hardening
- **Modular `octoii-core/src/agent/`**: Split the 1067-line `agent.rs` cleanly into `agent/{mod,state,transition,script,io}.rs`.
- **Monotonic Approval IDs**: Add `next_approval_seq: u64` to `AgentState` so every `ApprovalRequest` (direct tool ask, failed auto-review fallback, queued question) receives a globally unique ID within the thread even when multiple approvals queue concurrently before `next_seq` advances.
- **Window-Bounded `compact()` & `review()`**:
  - `compact()` MUST filter events through `Window::entries()` (`*seq >= window.start && *seq < cut.from && Some(*seq) != cut.kept_user`, automatically excluding prior `CompactionRecap` records) so a 2nd, 3rd, … Nth compaction never re-feeds already-compacted seq `0..window.start` history!
  - `Auto` mode `review()` MUST read from `Window::new(&timeline, active_window_start)` (plus recap if present, capped cleanly for the reviewer model) instead of serializing the entire raw `seq 0..` timeline.

---

## 3. Pillar 3 — Modular `octoii-runtime` & `Send + Sync` `RuntimeHandle` Facade

### 3.1 Clean Internal Module Decomposition
Break the 1533-line `execute.rs` monolith into focused modules:
- `facade.rs` — `RuntimeHandle` (`Clone + Send + Sync`) + single-threaded `LocalSet` worker owning `Node` + automatic `ReactiveStore` bindings (`bind_catalog` + per-opened-thread `bind_thread`).
- `node.rs` — `Node`, `NodeConfig`, `ExecutionHost`, `WorkspaceTools`.
- `session.rs` — `OpenThread`, `ThreadSession`, `TurnOutcome`, `drive()`, inbox forwarding, signal flushing.
- `runner/mod.rs`, `runner/llm.rs`, `runner/compact.rs`, `runner/review.rs`, `runner/tool.rs`, `runner/files.rs` — cleanly separated `EffectRunner` handlers.
- `history.rs` — `ThreadEvent` → `LlmMessage` conversion, `ViewRef` evidence projection, deferred steer pairing, multimodal `result_content`.
- Keep `profile.rs`, `reader.rs`, `reactive.rs`, `sync.rs`, `membership.rs`, `remote.rs`, `coordination.rs`, `executor.rs`, `services.rs`, `memory.rs`, `threads.rs`.

### 3.2 `RuntimeHandle` (`Clone + Send + Sync`) for Octara `0.0.9` (macOS & iOS) & CLI
- Because Siphon `Scope`/`DurableEngine` traits stay `!Send` for `wasm32`, `RuntimeHandle` is the **sole thread-safe application boundary**:
  - Starts a dedicated `LocalSet` worker (either on a dedicated OS thread or injected into a caller's `LocalSet`) owning `Node` and `ReactiveStore`.
  - Exposes `Send + Sync` async methods:
    - `reactive(&self) -> ReactiveStore`
    - `create_thread`, `open_thread` (ensures `ReactiveStore::bind_thread` is active), `delete_thread`
    - `submit`, `steer`, `cancel`, `resolve_approval`, `queue`
    - `focus_thread`, `focus_view`, `search`, `sync_now`
    - `shutdown(&self)` (graceful drain & resource cleanup)
- Preserves `ReadProfile` (`TokioPackReader`) for concurrent read-only CLI inspection while `octoii-daemon` holds the writer lock on the same profile.

---

## 4. Pillar 4 — 120Hz O(1) Structural-Sharing `ReactiveStore`

- **Zero Double-Cloning / Structural Sharing**:
  - Hold `Arc<Projection>` inside the store; `Projection` holds `catalog: Arc<CatalogProjection>` and `threads: BTreeMap<String, Arc<ThreadProjection>>` (and each terminal buffer is a bounded ring/chunked buffer inside `Arc<Vec<u8>>` or `Arc<TerminalBuffer>`).
  - Mutate via `Arc::make_mut` so publishing a `TokenDelta` or `TerminalChunk` clones **only** the single modified `ThreadProjection` (and the outer `Projection` map spine), then sends the exact same `Arc<Projection>` to `watch::Sender` without a second deep clone.
- **Complete UI State Projection**:
  - `ThreadProjection` projects:
    - `meta: Option<ThreadMeta>` (from key `meta`)
    - `phase: AgentPhase`, `pending_approval: Option<ApprovalRequest>`, `active_watches: BTreeMap<String, WatchEntry>`, `active_window_start: u64` (from key `state`)
    - `events: BTreeMap<u64, Arc<ThreadEvent>>` (from `e/*`)
    - `views: BTreeMap<String, Arc<DurableView>>` (from `v/*`)
    - `live`: streaming `text`, `reasoning`, `tools`, `terminals`, `committed_watermark`, `committed_generation`, `active_generation`
  - `bind_thread` decodes `meta`, `state`, `e/*`, and `v/*` incrementally on every `KeyDiff`, and skips re-parsing unchanged keys.
- **Octara `0.0.9` Integration Invariant**:
  - `ReactiveStore` stays `Clone + Send + Sync` with `subscribe() -> watch::Receiver<Arc<Projection>>` and `snapshot() -> Arc<Projection>`, ready for Octara `TaskCx` / `Signal` / `StateList` / `TextBuffer` projection in O3/O4.

---

## 5. Pillar 5 — On-Demand `octoii-daemon` Scheduler & Process Lifecycle Cleanup

- **On-Demand Thread Activation (`octoii-daemon/src/scheduler.rs`)**:
  - Replace the unconditional "spawn a permanent `run_thread` worker for every non-archived thread" loop with lightweight demand inspection:
    - Inspect each non-archived thread scope cheaply via `ScopeReader` (`state` + `inbox/` prefix scan + Siphon pending alarm/signal check) WITHOUT creating a `ThreadSession`, `Registrar`, git worktree, `ShellCapture`, or acquiring a Lease!
    - Spawn a `ThreadSession` worker **only** when the thread has pending work (non-empty `inbox/`, non-empty `pending_effects`, a due Siphon `Alarm`, or `phase` is `RunningLlm` / `RunningTools`).
    - Once the thread settles to `Idle`, `Dormant`, or `WaitingApproval` with no pending `inbox/` or `pending_effects`, the worker cleanly flushes signals, updates `Catalog` summary, releases its Lease and session resources, and exits!
- **Process Registry Hygiene (`octoii-ext-std/src/process.rs`)**:
  - When `ShellArgs::Status` observes `exit.is_some()`, finish capture, return the final report, and **remove the exited handle from `self.shells`** (so the 64-handle cap only counts genuinely live shells).
  - Implement `Drop` on `Processes` / `ProcessRegistry` to terminate remaining child processes/PTYs and abort/drain lingering PTY reader pump tasks if a `ThreadSession` is dropped without `delete()`.

---

## 6. Pillar 6 — `octoii-tunnel 0.0.1` P2P Transport Integration (Zero-Cert `RemoteExec` & Peer Sync)

### 6.1 Dependencies & Identity Unification
- Add `octoii-tunnel = "0.0.1"` to `[workspace.dependencies]` (and `octoii-edge` under `[target.'cfg(not(target_arch = "wasm32"))'.dependencies]`, keeping `octoii-edge` `wasm32-unknown-unknown` 100% clean!).
- Delete legacy manual X.509 mTLS `RemoteExec` ceremony (`rcgen` dev-dep, `rustls-pemfile`, `remote_tls`, `--server-ca` / `--certificate` / `--key` / `--remote-cert` / `--remote-key` / `--remote-client-ca` CLI flags) — zero backwards-compatibility shims per `AGENTS.md`!
- Convert directly between Siphon Ed25519 keys and `octoii-tunnel`:
  - `Keypair::from_bytes(signing_key.to_bytes())`
  - `DeviceId(*peer_id.as_bytes())` / `PeerId::from_bytes(device_id.0)`
- Extend `octoii_core::catalog::DeviceProfile` with `#[serde(default)] pub relays: Vec<String>` and `#[serde(default)] pub direct_addrs: Vec<String>` so devices advertise tunnel reachability in the E2EE `Catalog` Scope.

### 6.2 `octoii-edge` Tunnel Protocols (`crates/octoii-edge/src/tunnel.rs` & `remote.rs`)
- **ALPNs**:
  - `pub const SYNC_ALPN: &[u8] = b"octoii/sync/v1";`
  - `pub const EXEC_ALPN: &[u8] = b"octoii/exec/v1";`
- **`RosterAuthorizer` (`impl octoii_tunnel::Authorizer`)**:
  - Dynamically checks whether `DeviceId(*peer.as_bytes())` is an authorized active member in the node's current signed `DeviceRoster` (for `SYNC_ALPN`, `EXEC_ALPN`, and `ICE_ALPN`); denies unknown or revoked devices at connection accept!
- **`RemoteExec` over `octoii-tunnel` (`EXEC_ALPN`)**:
  - Refactor `octoii-edge/src/remote.rs` so `RemoteExecHandler` implements `octoii_tunnel::ProtocolHandler` on `EXEC_ALPN`:
    - Each `EXEC_ALPN` stream opens with a bounded handshake frame carrying `workspace_id: String` (UTF-8, max 128 bytes);
    - Server resolves the workspace via an injected `WorkspaceResolver` (checking `workspace_id` is a registered local workspace on this host and returning its `PathPolicy`-confined `LocalExecutor`), replies with status, then runs the existing `ProcessSession` `RemoteFrame` loop over `FramedStream` (preserving full concurrent split-PTY / command / file / glob / grep semantics!).
  - Client `RemoteExecutor::connect_tunnel(tunnel: &Tunnel, target: PeerAddr, workspace_id: &str)` dials `EXEC_ALPN`, opens a `FramedStream`, completes the workspace handshake, and exposes the exact `siphon_sandbox::Executor` trait + live `Session::watch_path()` telemetry!
- **Direct Peer Sync over `octoii-tunnel` (`SYNC_ALPN`)**:
  - `PeerSyncHandler` implements `octoii_tunnel::ProtocolHandler` on `SYNC_ALPN`, serving encrypted `SyncHubHandler` requests over `FramedStream` directly between online devices (same zero-trust signed `HubCredential` + `SyncHubHandler` protocol, zero extra protocol dialect!).
  - `EdgeSyncClient::tunnel(tunnel: Arc<Tunnel>, peer: PeerAddr)` lets `LocalProfile::sync` sync scopes directly peer-to-peer over Direct LAN / ICE / Relay without requiring an external HTTP/TCP hub!

### 6.3 `octoii-runtime`, `octoii-daemon`, & `apps/octoii-cli` Integration
- **`octoii-runtime`**:
  - Replace certificate-based `RemoteClientConfig` in `remote.rs` with key-addressed `PeerTunnelConfig { relays: Vec<String>, direct_addrs: Vec<SocketAddr> }` (defaulting to the workspace host's `DeviceProfile` in `Catalog`, with optional local overrides).
  - Lazily bind one shared `Arc<Tunnel>` per `LocalProfile` / `Node` using `profile.sync_signer()` (`DeviceId` == `PeerId`), exposing `tunnel.disconnect(peer_id)` immediately on `LocalProfile::revoke_device`!
  - Surface live peer path telemetry (`PeerPath { via: Via, rtt_ms: u64 }`) in `ReactiveStore::CatalogProjection` (`peer_paths: BTreeMap<String, PeerPath>`) via `Session::watch_path()` so Octara `0.0.9` UI can render live Direct / ICE / Relay badges.
- **`octoii-daemon`**:
  - Replace `RemoteExecConfig` (TCP + TLS certs) with `TunnelServeConfig { relays: Vec<String>, stun: Vec<String> }`: binds one `Tunnel` with `Router` serving both `EXEC_ALPN` (all registered local workspaces on this host, each sandboxed via `sandbox::executor`) and `SYNC_ALPN` (direct peer sync), guarded by live `RosterAuthorizer` (refreshed whenever `Catalog` rosters change, disconnecting newly revoked peers immediately!).
  - Advertises the daemon's active `relays` and local `direct_addrs` in its `Catalog` `DeviceProfile`.
- **`apps/octoii-cli`**:
  - `octoii daemon [--sync <HUB_URL>] [--relay <RELAY_URL>...] [--webhook-listen <ADDR>]` (no more 5 TLS cert flags!)
  - `octoii workspaces remote <workspace_id> [--relay <URL>...] [--direct <ADDR>...]` (binds/overrides tunnel reachability for a remote workspace; zero cert files!)
  - `octoii sync <endpoint>` continues supporting HTTP/WS/TCP hubs AND adds `--peer <device_id> [--relay <URL>...] [--direct <ADDR>...]` for direct P2P sync via `octoii-tunnel`!

### 6.4 Required Tests for Pillar 6
- Key-addressed `RemoteExec` over `octoii-tunnel` (`EXEC_ALPN`): two devices with `DeviceRoster` run `read_file`, `write_file`, `spawn_cmd`, and split `open_pty` across a real `Tunnel`, observing live `Session::watch_path()`; unknown workspace ID rejected; unauthorized `PeerId` rejected by `RosterAuthorizer`; revoking the client device calls `tunnel.disconnect(peer_id)` and immediately terminates active remote sessions!
- Direct peer-to-peer Siphon sync over `octoii-tunnel` (`SYNC_ALPN`): two `LocalProfile` nodes sync `Catalog` + `Thread` scopes directly peer-to-peer over `Tunnel` (with zero HTTP/TCP hub) and converge byte-for-byte!
- `ReactiveStore` updates `peer_paths` cleanly via `Arc` structural sharing when `watch_path()` reports a path change.
- Cross-target verification: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo check -p octoii-edge --target wasm32-unknown-unknown`, `cargo check -p octoii-runtime --target aarch64-apple-ios --lib`, `cargo fmt --all -- --check`, `git diff --check`.

---

## 7. Pillar 7 — Resident Desktop Daemon (Local UDS + `TokioPackReader` Direct-Read) & Shared `Octara 0.0.9` UI (O3–O4)

### 7.1 Local Daemon UDS Control Plane & Dual-Backend `RuntimeHandle`
To guarantee that **desktop background services stay running even when `octoii-desktop` is closed (`⌘W` / `⌘Q`)**, zero GPU memory is held while closed, and `octoii-cli` never fights `octoii-desktop` for Siphon's single writer lock:

- **Socket & Security (`crates/octoii-daemon/src/ipc.rs`)**:
  - Listens on Unix Domain Socket `<data_dir>/daemon.sock` (permissions `0600`, peer UID verification on accept; probes stale socket on startup before unlinking and cleans up on graceful exit).
  - Binary length-prefixed framing (`serde` / `postcard`, zero HTTP/JSON overhead) carrying strictly:
    1. **Control RPCs**: `status`, `create_thread`, `create_thread_in_workspace`, `open_thread`, `delete_thread`, `submit`, `steer`, `cancel`, `resolve_approval`, `queue`, `sync_now`, `sync_peer`, plus profile management (`set_secret`, `set_mcp`, `remove_mcp`, `register_workspace`, `set_remote_workspace`, `add_device`, `revoke_device`).
    2. **Ephemeral Event Push**: per-thread `LiveEnvelope` (`TokenDelta`, `ReasoningDelta`, `ToolProgress`, `TerminalChunk`, `TurnStateChanged`, `ViewTouched`), live `PeerPath` updates, and lightweight `ScopeChanged(ScopeId)` wakeups.
- **Zero Bulk History Over IPC (`crates/octoii-runtime/src/ipc.rs` + `facade.rs`)**:
  - `RuntimeHandle` remains the sole `Clone + Send + Sync` facade for `octoii-ui`, `octoii-desktop`, `octoii-mobile`, and `octoii-cli`, backed by two clean modes:
    - `RuntimeHandle::start(config, host)` — **InProcess** `LocalSet` worker (used by iOS `octoii-mobile`, isolated standalone CLI, and tests).
    - `RuntimeHandle::connect_daemon(data_dir)` — **LocalDaemon** client (used by macOS `octoii-desktop` and concurrent `octoii-cli`):
      - Opens local Siphon `ReadProfile` (`TokioPackReader`) **directly in-process** to hydrate and incrementally diff `Catalog`, `ThreadMeta`, `AgentState`, `e/*` events, `v/*` views, `a/*` artifacts, and `SearchIndex` into the local O(1) `ReactiveStore` whenever `ScopeChanged` wakes the reader.
      - Routes write commands and subscribes to ephemeral `LiveEnvelope` / `PeerPath` updates over `<data_dir>/daemon.sock`.
      - If `daemon.sock` is absent or stale, `octoii-desktop` auto-spawns `octoii-daemon` detached (or starts the installed LaunchAgent) and waits for socket readiness.
- **macOS Resident Lifecycle (`launchd`)**:
  - `octoii daemon install | uninstall | status` manages `~/Library/LaunchAgents/com.octoii.daemon.plist` (`KeepAlive`, `RunAtLoad`, pointed at the active binary and `--data-dir`).
  - Closing or quitting `octoii-desktop` cleanly disconnects its UDS session and exits the UI process (using stock `octara-host-native 0.0.3` with zero upstream patches), releasing 100% of Metal/GPU/AppKit memory while `octoii-daemon` stays alive in the background serving `octoii-tunnel` (`SYNC_ALPN` + `EXEC_ALPN`), Watches/Alarms, and active turns.

### 7.2 Shared Platform-Agnostic UI (`crates/octoii-ui` on `Octara 0.0.9`)

Use `octara-picker` and `octara-webview` with default features disabled in shared UI. The macOS entry enables the `platform` feature and registers the modules with `AppDefinition::with_module`. Cargo builds use macOS 15.4 and iOS 18.4 deployment targets from `.cargo/config.toml`.
Visual reference: `/Users/devxiyang/code/archive/reference/octoii-v1/apps/web/src` (`theme/{colors,metrics}.css`, `styles/language.css`, `components/{frame,sidebar,thread/details,thread/calls,asks,composer,panel/right-panel}`) fused with Codex's multi-agent command-center workflow.

- **Strict Dependency Hygiene**: depends only on `octara = "0.0.3"`, `octara-kit = "0.0.3"`, `octara-icons = "0.0.3"`, `octoii-core`, and `octoii-runtime` — zero `octara-host-native`, zero `octoii-daemon`, zero `octoii-ext-host`, zero OS FFI; compiles cleanly for both macOS and `aarch64-apple-ios`.
- **Theme & Restraint (`theme.rs`)**:
  - System, Light, and Dark appearance with paired `codex-theme-v1` presets led by ChatGPT and optional independent Light and Dark customization. Derive levels from surface, ink, accent, and contrast. Appearance settings cover opacity, UI, content, and code sizes, reduced motion, reading width, diff markers, and theme import and copy.
- **120Hz Reactive Bridge (`bridge.rs`)**:
  - Runs an Octara `TaskCx` subscribed to `ReactiveStore::subscribe()`, using `Arc::ptr_eq` on `catalog` and each `threads[id]` to commit only changed rows into Octara `StateList` / `Signal` via `WriteCx` (never rebuilding full thread/message lists on `TokenDelta` or `TerminalChunk`).
- **Command-Center Sidebar (`sidebar.rs`)**:
  - Top borderless navigation rows: `New thread (⌘N)`, dynamic `Needs you` Focus Triage row (visible ONLY when pending approvals/questions > 0; subtle amber dot + count, zero box border), `Automations` (Watches & Alarms), and `Skills & MCP`.
  - Project/Workspace-grouped parallel thread tree (local workspaces and remote `octoii-tunnel` workspaces unified in one tree, remote hosts softly labeled e.g. `VPS · ICE 14ms`), each thread row showing live status dot + right-aligned `+add −del` or running duration/relative time, plus folded `Settled` shelf.
  - Quiet footer: `Settings` button + `● Daemon · N peers` button opening an on-demand **Daemon & Peers Popover** (resident status, UDS health, peer tunnel paths `Direct/ICE/Relay + RTT`, sync trigger) — never polluting the code/chat panes.
- **Conversation Column, Thread Details Float & AskDock (`thread.rs`, `details.rs`, `composer.rs`)**:
  - Header: thread title + workspace/host context, `Open ▾` (external editor/terminal/folder hook), `+add −del` button toggling the `Changes` tab, `DetailsButton`, and `PanelRight (⌘⌥B)` toggle.
  - **Adaptive Floating Thread Details (`details.rs`)**: when toggled on wide conversation panes (`>= 52rem`), renders a floating card beside the conversation (`DetailsFloat`, `w: 17.5rem`, rounded-lg, floating shadow); on narrow panes / mobile, opens as a `Popover` from `DetailsButton`. Four hairline-divided sections: (1) Workspace & Host (machine, tunnel path, copyable path, memory), (2) Extensions (git branch/changes, active terminals, active watches), (3) Lineage (parent thread + delegated sub-threads with jump links), (4) Context & Spending (`Window` fullness meter vs `model.context_length` + token usage).
  - Virtualized transcript (`virtual_each_with_copy`) with borderless right-aligned `bg-muted` user bubbles, quiet `28px` `work-line`s with circular `tool-mark`s and hairline `WorkBranch`es (collapsible thinking, tools, and QuickJS `execute` stretches), streaming `octara-kit::markdown`, inline `[title](octoii-view://<id>)` chips, a Turn Change Summary card (`N files changed +add −del`), and a `Now` live sub-thread strip at the foot.
  - **`AskDock` replaces `Composer`**: whenever `pending_approval` is present, `AskDock` occupies the exact bottom card slot (showing command/effect, Auto Reviewer note, optional `"What to do instead"` input, `Deny` / `Allow` / `More (Always)` menu) — never competing with an active Composer.
  - **`Composer`**: rounded-lg card with `ViewRef` chips & file/image dropzone (`file_dropzone`), borderless textarea (`@` mentions, steer/queue while running, `⌘.` stop), bottom controls (`+` Attach, Model picker, Mode picker `Default/Auto/Full`, circular Send/Stop button), and quiet environment strip beneath (`Local / Worktree / Remote ▾` + git branch + host).
- **Evidence-Backed Focus Triage (`triage.rs`)**:
  - Triggered by `Needs you`: left queue of all pending approvals/questions across local and remote devices; centered decision sheet displaying command/effect, Auto Reviewer rationale, recent check summary + key diff hunk, and single-key `Allow (Y)` / `Deny (N)` / `Always (A)` actions.
- **Browser-Style Tabbed Right Panel (`panel.rs`, `views.rs`)**:
  - Dynamic browser-style `Tab` bar matching Octoii v1 (`right-panel.tsx`): each open view (`Changes`, `File`, `Surface`, `Terminal`, `Browser`, `Artifact`) is a tab with icon, truncated label, close `×` (on hover / always on touch), `+` open menu, `FillPanel` maximize toggle (expands panel over center pane to avoid cramped diffs), and `HidePanel (⌘⌥B)`.
  - Inside `Changes` tab: Codex-style scope switcher (`Last turn | Uncommitted | Branch`), clean diff viewer, click-line inline **Point-to-Prompt comment box** creating a frozen `ViewRef` in the Composer, and bottom `Revert / Commit` controls.
  - `Surface` (`detail | table | metrics | checklist`), `File`, `Artifact` (lazy `BlobCap`), `Terminal` (virtualized monospace lines from `LiveProjection.terminals`), and `Browser` (`octara` `NativeSlot` / `WKWebView` island when host supports native views, else frozen `ViewRef` preview).
- **Command Palette & Settings (`palette.rs`, `settings.rs`)**:
  - `⌘K` `octara-kit::command_palette` (instant `< 3ms` thread search, switch workspace/model/mode, jump to Triage/Automations/Skills/Settings, trigger P2P sync).
  - Settings modal/view: General (theme/palette/chat width), Models & Providers/Secrets, Skills & MCP servers (`stdio`/`http`), Workspaces (local + remote tunnel reachability), Devices (enrollment, grants, revocation, live paths), and macOS background daemon (`launchd`) status toggle.
- **Responsive Mobile (`Breakpoint::Compact`, verified at `390×844`)**:
  - Sidebar collapses to a left-edge swipe-in `Drawer` cleanly beneath the status bar; `DetailsButton` opens a `Popover`; `RightPanel` opens as a full-screen sheet with native swipe-back (`navigation.back`); `AskDock` sits cleanly in the bottom thumb zone.

### 7.3 Thin Platform Shells (`apps/octoii-desktop` & `apps/octoii-mobile`)
- **`apps/octoii-desktop` (O3.2, macOS)**: thin `octara-host-native = "0.0.3"` binary connecting via `RuntimeHandle::connect_or_spawn_daemon` (auto-launching `octoii-daemon` if needed; closing/quitting UI disconnects cleanly while `octoii-daemon` stays resident), wiring macOS `NSMenu` commands (`⌘N`, `⌘K`, `⌘B`, `⌘⌥B`, `⌘L`, `⌘.`), external `Open in Editor / Terminal / Finder` actions, `WKWebView` native island + `NativeSnapshot` capture into `ViewRef`, and deterministic `octara-inspect` verification at both `1280×800` and `390×844`.
- **`apps/octoii-mobile` (O4, iOS)**: thin `octara-host-native = "0.0.3"` (UIKit Scene) app embedding `octoii-runtime` in-process (`RuntimeHandle::start` with `MobileExecution`, `< 24 MB` `NodeCache`, offline `commit_non_fenced` `inbox/`, `octoii-tunnel` `RemoteExec` to Mac/VPS hosts, UIKit scene lifecycle suspend/resume) with minimal XcodeGen/Swift entry bundle.

---

## 8. Runtime Boundaries (Preserved)

- Siphon's 64 KiB Prolly-node boundary bounds durable control records: tool results above 16 KiB spill cleanly to complete FastCDC artifact resources; control payloads stay below 48 KiB; large `execute` sources/catalogs use FastCDC `BlobCap` references; at most 32 concurrent calls per script batch; QuickJS itself retains its separate 64 MiB / 1,000,000-step default limits.
- Cross-Thread relay envelopes travel through the ordinary non-fenced inbox and retain the original Siphon `SignalId`; lease holders call Siphon `enqueue_signal` before deleting the envelope so native receipts handle crash retries.
- Permission classification is lexical (`octoii-shell` + `permissions.rs`); the executor's FD-bound `PathPolicy` enforces actual filesystem access.
- Model image derivatives honor `octoii-ai` catalogue `InputLimits` without modifying frozen source blobs; attachments and artifacts share the lazy `BlobCap` reader.

---

## 9. Verification Checklist (Before Local Completion)

1. `cargo test --workspace` — 100% green, covering Pillars 1–6 (completed in O1–O2) PLUS Pillar 7 (O3–O4):
   - **Local UDS Daemon + `TokioPackReader` Direct-Read**: `RuntimeHandle::connect_daemon` streams live `TokenDelta`/`TerminalChunk`/`PeerPath`, submits/approves/cancels turns, reads durable history/views/artifacts directly via `TokioPackReader`, survives UI disconnect/reconnect with active background turn uninterrupted, and allows concurrent `octoii-cli` reads & writes while `octoii-desktop` is open;
   - **Shared `crates/octoii-ui` & `apps/octoii-desktop` (`octara-inspect`)**: deterministic UI tests verifying thread creation/switching, 120Hz streaming transcript, inline approval resolution, Unified View Stage (`surface`/`file`/`diff`/`terminal`), `⌘K` palette, and responsive layouts at both `1280×800` and `390×844`.
2. `cargo clippy --workspace --all-targets -- -D warnings` — zero warnings.
3. `cargo check -p octoii-edge --target wasm32-unknown-unknown` — passes cleanly (zero `octoii-tunnel` dependency).
4. `cargo check -p octoii-runtime -p octoii-ui --target aarch64-apple-ios --lib` — passes cleanly.
5. `cargo fmt --all -- --check` & `git diff --check` — passes cleanly.
6. Clean local milestone commits prepared on `main` (do NOT push; report back to controller for review before pushing).
