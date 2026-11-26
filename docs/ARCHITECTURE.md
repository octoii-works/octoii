# Octoii v2 Architecture (0→1 on Siphon `v0.0.3` + `octoii-ai 0.0.2` + Octara `0.0.2`)

> **Status**: Finalized v2.2 Architecture Specification (5-Pillar Clean Redesign + `octoii-tunnel 0.0.1` P2P Transport)  
> **Foundations**: **Siphon `v0.0.3`** (`devxiyang/siphon`) · **`octoii-ai 0.0.2`** (`crates.io`) · **`octoii-tunnel 0.0.1`** (`crates.io`) · **QuickJS-NG `v0.18.0`** (isolated in `octoii-script`) · **Octara `0.0.2`** (`crates.io`, O3–O4)  
> **Toolchain**: Rust Edition `2024`, MSRV `1.100`, zero backwards-compatibility constraints.

---

## 1. Product Vision & Paradigm Shift

Octoii is a **Raycast-feel, native, ultra-fast, persistent, multi-device personal AI Agent** for macOS, iOS, CLI, and always-on headless execution nodes (Linux VPS / optional Cloudflare Durable Objects).

Octoii v2 fuses two proven strengths into one clean architecture:
1. **Local-First Peer Substrate (Siphon `v0.0.3` + Octara `0.0.2`)**: single native Rust binary embedding storage, E2EE multi-machine sync, Lease/Epoch fencing, and 120Hz GPU UI directly in-process—eliminating the legacy HTTP/SSE node monolith, Electron/Web shell, and vendored storage kernels.
2. **Battle-Tested Product Depth**: full `octoii-ai` multimodal & catalogue integration, deterministic batch-replayable QuickJS-NG `execute` sandbox, Effect + Shell-AST permission & second-model review engine, zero-copy `Window`/`Compaction`, self-contained `Extension`/`Registrar` composition, and a `Send + Sync` `RuntimeHandle` + structural-sharing `ReactiveStore` designed directly for Octara `0.0.2` (`TaskCx` / `Signal` / `StateList` / `TextBuffer`).

---

## 2. Clean Ecosystem & Layered Architecture

```text
                       ┌───────────────────────────────────────────────┐
                       │                     apps/                     │
                       │  octoii-desktop (Octara 0.0.2 macOS, O3)      │
                       │  octoii-mobile  (Octara 0.0.2 iOS, O4)        │
                       │  octoii-cli     (local PackStore/Reader)      │
                       │  Only touches: RuntimeHandle + ReactiveStore  │
                       └───────────────────────┬───────────────────────┘
                                               │
         ┌─────────────────────────────────────┴─────────────────────────────────────┐
         ▼                                                                           ▼
┌──────────────────────────────────────────┐   ┌──────────────────────────────────────────┐
│             octoii-runtime               │   │              octoii-daemon               │
│  (All-platform embeddable local node)    │   │  (Always-on headless host: VPS / macOS)  │
│  · facade/actor: RuntimeHandle           │   │  · On-Demand Lease Scheduler             │
│    (Clone+Send+Sync) ⇄ LocalSet Worker   │   │    (activates ThreadSession ONLY on      │
│  · reactive: Arc structural-sharing      │   │     inbox/effects/alarm; releases idle)  │
│    Projection (Catalog + full Thread     │   │  · RemoteExec and peer sync tunnel       │
│    meta/state/events/views/live)         │   │  · WebhookService & GitHub PR pollers    │
│  · session: ThreadSession & LiveEventBus │   │  · HostExecution (sandbox + browser/git) │
│  · runner/: llm|compact|review|tool|files│   └────────────────────┬─────────────────────┘
│  · LocalProfile (TokioPackStore/Reader   │                        │
│    + shared Arc<NodeCache>) & Sync       │                        │
└────────────────────┬─────────────────────┘                        │
                     └─────────────────────────┬────────────────────┘
                                               ▼
┌─────────────────────────────────────────────────────────────────────────────────────────┐
│                                      octoii-core                                        │
│  · Siphon Scope Schemas (Catalog / Thread / Memory + offline non-fenced inbox/ +        │
│    per-script checkpoints script/<outer_call_id>)                                       │
│  · AgentMachine (siphon_durable::DurableHandler) — modular state/transition/script/io   │
│  · Zero-Copy Window & Compaction (shared by llm, compact, and auto-mode review!)        │
│  · octoii-ai 0.0.2 Integration (InputContent, Model Catalogue, Credentials, OAuth)      │
│  · Effect + Shell-AST + Mode (default/auto-Review/full-access) + Grants Permissions     │
│  · Unified View / ViewRef / 4 SurfaceContent Primitives                                 │
│  · Extension / Registrar / Teller / WorkspacePreparer / CapabilityRouter                │
└────────────────────┬──────────────────────────────────────────────┬─────────────────────┘
                     ▼                                              ▼
┌──────────────────────────────────────────┐   ┌──────────────────────────────────────────┐
│         octoii-extensions & libs         │   │               octoii-edge                │
│  · octoii-script (QuickJS-NG v0.18.0)    │   │  · Zero-trust SyncHubHandler (wasm32!)   │
│  · octoii-shell  (Shell AST parser)      │   │  · HubCoordinatedRefStore (Lease CAS)    │
│  · octoii-ext-std (self-contained exts;  │   │  · HTTP / WebSocket / TCP (+ iroh P2P)   │
│    zero ToolRuntime god-object; execute  │   │  · Key-addressed RemoteExec and peer sync│
│    derives tools directly from Registrar)│   │  · HubRosterVerifier (authority-pinned)  │
│  · octoii-ext-host (optional heavy exts: │   └──────────────────────────────────────────┘
│    browser and native host drivers)      │
└──────────────────────────────────────────┘
═══════════════════════════════════════════════════════════════════════════════════════════
 External Cargo Foundations:  siphon v0.0.3 (git tag) | octoii-ai 0.0.2 | octara 0.0.2
```

### Layer Boundary Invariants
- **Siphon `v0.0.3`** owns zero product semantics (no Thread, Turn, Ask, Tool, LLM, View, or Git concepts). Consumed via Cargo `git = "ssh://git@github.com/devxiyang/siphon.git", tag = "v0.0.3"` (never vendored).
- **`octoii-ai 0.0.2`** owns LLM wire protocols, model catalogue, multimodal `InputContent`, `Usage`, `Credentials`, and provider drivers. Consumed directly from public `crates.io`.
- **`octara 0.0.2`** owns 120Hz GPU rendering, explicit capability contexts (`BuildCx`/`WriteCx`/`TaskCx`), Signals/`StateList`/`TextBuffer`, layout, IME, `octara-kit`, `octara-host-native`, `octara-inspect`, and native macOS/iOS shells. Consumed directly from public `crates.io`.
- **`octoii-runtime` vs `octoii-daemon`**: `octoii-mobile` (iOS) and `octoii-desktop` (macOS) embed `octoii-runtime` + `octoii-ext-std` via `RuntimeHandle` + `ReactiveStore` (`Clone + Send + Sync`), never leaking `Rc`/`LocalSet` into UI code and never pulling in daemon HTTP/Webhook servers or desktop-only extensions.

---

## 3. Data Model — Pure Siphon `v0.0.3` Scope Mapping

### 3.1 `Catalog` Scope (1 per user, Negentropy 1-RTT reconciled)
- `t/<thread_id>` → `ThreadSummary { id, scope_id, title, pinned, archived, status, workspace_id?, active_view_id?, updated_hlc }`
- `w/<workspace_id>` → `WorkspaceSpec { id, name, root_path, host_device_id, sync_scope_id? }`
- `d/<device_id>` → `DeviceProfile { id, name, os, capabilities, last_seen_hlc }`
- `grant/<project_id>` → persistent per-project permission `Grants { commands, paths, tools }`
- `cfg/providers/<id>`, `cfg/mcp/<id>`, `cfg/prefs`, `secret/<key_id>` (E2EE Secrets Vault synced automatically across Mac / iPhone / VPS)

**MergePolicy**: `LwwHlc` across catalog keys.

### 3.2 `Thread` Scope (1 independent Merkle root per Thread)
All scopes share a single bounded `Arc<NodeCache>` through Siphon `v0.0.3`'s `ScopeReader` + `Scope` split, backed by `TokioPackStore` (writer) and `TokioPackReader` (concurrent read-only CLI/UI handles).

| Key Prefix | Contents | `MergePolicy` |
|---|---|---|
| `meta` | `ThreadMeta { thread_id, title, model, mode, workspace_id, parent_thread_id, audience, system_prompt_hash, created_hlc }` | `LwwHlc` |
| `state` | Compact O(1)-preloadable `AgentState` (`phase`, `next_seq`, `next_approval_seq`, `active_window_start`, `pending_effects`, `active_watches`, `pending_approval`, `active_scripts: BTreeMap<String, ScriptSlot>`) — never bloated by script source or checkpoints! | `FencedOnly` |
| `script/<outer_call_id>` | Per-script durable `ScriptCheckpoint` (`source` / `BlobCap`, `seed`, `began_ms`, `catalog: BlobCap`, `batches: Vec<SettledBatch>`, `outer`), isolated per concurrent `execute` call and deleted upon completion/cancellation | `FencedOnly` |
| `views/index`, `artifacts/index` | Compact O(1)-preloadable indexes of durable Views & Artifacts | `FencedOnly` |
| `e/<seq:u64_be>` | **Unified Causal Event Log**: `UserMessage` (multimodal `InputContent` + `ViewRef` + `active_view`), `AssistantTurn`, `ToolCall`, `ToolResult`, `ScriptToolCall`, `ScriptToolResult`, `ViewUpdated`, `ApprovalRequested`, `ApprovalResolved`, `WatchRegistered`/`Triggered`/`Cancelled`, `InterruptNotice`, `CompactionRecap`, `TurnCancelled`, `TurnFailed` | `FencedOnly` |
| `inbox/<hlc>_<device>` | **Offline Lock-Free User Dropbox**: prompts, steers, stops, approvals, and cross-thread relay envelopes written via Siphon `v0.0.3` `Scope::begin_non_fenced` / `commit_non_fenced` **even when the cached head carries another device's active Lease**! | Auto-merge (non-`FencedOnly`; Lease holder drains into `e/` on sync) |
| `v/<view_id>` | Durable unified `View` records (`surface`/`file`/`diff`/`artifact`/`browser`/`terminal`; heavy assets as `BlobCap`) | `FencedOnly` |
| `a/<artifact_id>` | Immutable FastCDC `BlobCap` artifact manifests | `FencedOnly` |
| `m/<key>` | Thread working memory / checklists / scratchpad | `FencedOnly` |
| `\x00siphon/...` | Siphon's atomic `Signal` / `Alarm` / `Effect` outbox (committed in the same fenced Root CAS) | `FencedOnly` |

### 3.3 `Memory` Scope & Optional `Workspace` Scope
- `Memory` Scope (`mem/<id>`): long-term user memory, learned rules, and reusable skills indexed locally with `TrigramIndex` (`< 3 ms`), `FlatStateIndex`, and BIP-158 `GcsFilterIndex` (zero-knowledge mobile light search).
- Optional `Workspace` Scope (`siphon-fs` companion): `< 100 ms` working-tree sync across Mac ↔ VPS (excluding build artifacts, git-safe).

---

## 4. Execution Kernel — `AgentMachine`, `octoii-ai`, Permissions & Compaction

### 4.1 `AgentMachine` (`siphon_durable::DurableHandler`)
Structured cleanly into `agent/{mod,state,transition,script,io}.rs` and running on Siphon `v0.0.3`'s concurrent `DurableEngine::run()`:
- **Concurrent Tool & Multi-Script Effects**: `DurableEngine` drives multiple parallel tool effects (including multiple concurrent `execute` calls!) independently. Each active script has its own `ScriptSlot` in `AgentState.active_scripts` and its own `script/<outer_call_id>` checkpoint key—never clobbering sibling scripts or bloating `state`.
- **Monotonic Approval IDs**: `AgentState.next_approval_seq` guarantees unique `ApprovalRequest.id` values even when multiple reviews/approvals/questions queue up before the first is resolved.
- **Instant Cancellation & Explicit Interrupts**: `Directive::CancelEffect` drops in-flight futures immediately; after crash or Mac → VPS Lease handoff, `EffectOutcome::Interrupted { started_epoch }` is surfaced explicitly and never blindly replayed.
- **Subagents & Child Threads**: Cross-scope `Directive::SendSignal` coordinates parent/child Thread Scopes. Inbox relay envelopes retain the native `SignalId`; lease holders enqueue them through Siphon before deleting the envelope, so native receipts cover crash retries across devices.

### 4.2 `octoii-ai 0.0.2` Integration
Replaces all hand-rolled HTTP/SSE provider code:
- Uses `octoii_ai::vocabulary` (`Request`, `InputContent`, `FileRef`, `ImageDetail`, `Usage`) so images, PDFs, and frozen `ViewRef` screenshots flow natively into turns.
- Uses `octoii_ai::catalogue::Model` (`context_length`, `Features`, `InputLimits`) to drive automatic compaction thresholds and image resizing.
- Uses `octoii_ai::models::{Models, Provider}`, `Credentials`, and `Transport` (supporting OpenAI, Anthropic, Ollama, OAuth sign-in, and custom extension-contributed providers, plus mock `Transport` for deterministic DST).

### 4.3 Effect-Based Permission & Second-Model Review Engine
- Every tool declares its **`Effect`** (using `octoii-shell` AST parsing for shell command lines):
  - `Effect::Reads` | `Effect::Browses` | `Effect::Calls` | `Effect::Delegates` | `Effect::External` | `Effect::Edits(Vec<PathBuf>)` | `Effect::Runs { line, ... }` | `Effect::Acts { tool }`
- Three explicit thread modes (`Mode`):
  - **`Default`**: reads, workspace/scratchpad/memory edits, and sandboxed commands writing within workspace go ahead; writes beyond sandbox, unsandboxed commands, and external acts return `Verdict::Ask`.
  - **`Auto`**: reads, workspace edits, and read-only shell command lines go ahead; everything else returns `Verdict::Review` (evaluated by a dedicated second reviewer model effect using the active compacted `Window`, never an unbounded raw timeline!).
  - **`FullAccess`**: everything goes ahead.
- **Persistent Per-Project `Grants { commands, paths, tools }`**: Stored in `Catalog/grant/<project_id>` (E2EE synced across devices); `"always"` approval extracts canonical command patterns (e.g., `git push *`), path globs, or tool names.
- **Zero-Bypass `Audience::Explorer`**: Read-only subagents cannot invoke mutating tools or bypass `PathPolicy`; enforced once via `Tool::audience()` + `permissions::weigh` (never duplicated across ad-hoc allowlists).

### 4.4 Zero-Copy Window & Automatic Context Compaction
- Tracks exact active window token count from the last assistant turn's `octoii_ai::vocabulary::Usage` (`context_tokens + output_tokens`) plus byte-based estimation (`bytes / 4`) for subsequent entries.
- Triggers compaction when `tokens(window) + RESERVE_TOKENS (16K) > model.context_length` (or when a provider refuses a request as too long).
- Cuts strictly on step boundaries (`UserMessage` / `AssistantTurn`), keeping at most `KEPT_TOKENS (20K)` of latest work while **never separating a `ToolCall` from its `ToolResult`** and preserving the initiating `UserMessage` of the active turn.
- Both `compact` and `review` read exclusively from `Window::entries()` (strictly `*seq >= window.start`, excluding prior `CompactionRecap` records), so repeated compactions and long-session reviews stay strictly bounded forever without mutating historical `e/<seq>` entries.

---

## 5. Deterministic QuickJS-NG `execute` Engine (`octoii-script`)

Built on **`quickjs-ng v0.18.0`** (strictly isolated C11 inside `crates/octoii-script`):
- **API & Guarantees**:
  - Executes `code: String` as the body of an `async` function with bound host tools under `tools.*`, synchronous `search(query, limit?)` over the turn's frozen tool/MCP catalog (default 5, max 20 matches), `text(value)`, `image(block)`, and `console.log`.
  - Strictly bounded by `Limits { memory_max (64 MiB), steps_max (1_000_000) }`, deterministic `seed: u64`, and host-supplied `time_ms: i64`.
- **Batch-Exact Crash & Approval Replayability**:
  - Persists per-script checkpoints under `script/<outer_call_id>` with `batches: Vec<SettledBatch>` (each batch records the step's `time_ms` and all `(call_id, outcome)` settled in that step, plus any pending/unsettled calls already emitted in earlier steps).
  - Replaying `Script::start` followed by each `Script::settle(&batch, batch.time_ms)` preserves exact `Promise.all`, `Promise.race`, and interleaved `await` semantics (`const p1 = a(); const p2 = b(); await p1; await c(); await p2;`) without ever dropping newly emitted calls or deadlocking.
- **Registrar-Driven Tool Surface**:
  - `ExecuteExtension` builds its JS `tools.*` surface and `search()` catalog directly from the live `Registrar` (all registered tools where `exposure != Exposure::Direct` and `audience.admits(thread_audience)`), so host extensions like `browser` and future extensions automatically work in scripts with zero hardcoded lists.

---

## 6. True Self-Contained `Extension` & `Registrar` Architecture

`octoii-core` knows **none** of the concrete extensions, and `octoii-ext-std` has **zero monolithic `ToolRuntime` dispatcher**:
- Every concrete `Tool` implementation owns its own `declaration()`, `effect()`, `audience()`, `exposure()`, and `exec()` in **one place**.
- `Extension::build(self: Box<Self>, registrar: &mut Registrar)` registers Tools, Context Tellers (`Teller`), custom Providers (`octoii_ai::models::Provider`), `WorkspacePreparer`, and `ThreadCleanup` hooks.
- Shared runtime capabilities are injected via narrow, composable services (`ToolServices`: workspace executors, scope/blob storage, `LiveEventBus`, `ProcessRegistry` with automatic exit reaping & `Drop` cleanup, `MemoryHost`, `ThreadHost`, `McpRegistry`).
- **Platform-Clean Grouping**:
  - **`octoii-ext-std`** (lightweight, `aarch64-apple-ios`-verified): `base`, `memory`, `skills`, `coding` (`read` incl. text/image/paginated PDF via `lopdf`, `write`, `edit`, `glob`, `grep`, `shell` with separate stdout/stderr capture & timeout→continuable background handle), `execute` (QuickJS-NG `v0.18.0` wired to `Registrar`'s final tool catalog), `artifact`, `view`, `web_fetch` (DNS-level SSRF + HTML→Markdown), `web_search`, `watch`, `thread`, `delegate`, `question`, `terminal` (Siphon `v0.0.3` `PtyProcess::into_parts()` live `LiveEvent::TerminalChunk` streaming), `mcp`, `git` (repo context teller, worktree `WorkspacePreparer`, `diff` View reader — no model-facing `tools.git`).
  - **`octoii-ext-host`** (optional heavy host/desktop-only extensions, excluded from iOS): `browser` (CDP / `WKWebView` driver, `open(url | artifact)` returning `view_id`).

---

## 7. Unified `View`, `ViewRef`, `ReactiveStore` & `RuntimeHandle` for Octara `0.0.2`

### 7.1 Unified `View` & `ViewRef`
- **6 `ViewKind`s**: `surface | file | diff | artifact | browser | terminal` with flat `ViewTarget`.
- **4 Raycast-Style `SurfaceContent` Primitives** (`detail | table | metrics | checklist`, `deny_unknown_fields`, read-only safe interactions, zero side-effecting buttons).
- **Unified `ViewRef { view_id, kind, anchor, evidence, note? }`** (freezing text snippet or screenshot `BlobCap` at submission time) + lightweight `active_view` context + `:view{id=...}` / `::view{id=...}` / `:thread{id=...}` grammar.

### 7.2 `octoii-runtime::ReactiveStore` (120Hz O(1) Structural Sharing)
Designed for direct binding to **Octara `0.0.2`** (`TaskCx` → `WriteCx` → `Signal` / `StateList` / `TextBuffer`):
- **O(1) Structural Sharing**: Stores `Arc<Projection>` with `catalog: Arc<CatalogProjection>` and `threads: BTreeMap<String, Arc<ThreadProjection>>`, mutating via `Arc::make_mut` so every 120Hz `TokenDelta` or `TerminalChunk` updates only the affected thread with zero double-cloning and zero copying of unrelated threads or idle PTY buffers.
- **Complete UI Projection**: `ThreadProjection` projects:
  - `meta: Option<ThreadMeta>` (title, model, mode, workspace, audience)
  - `phase: AgentPhase`, `pending_approval: Option<ApprovalRequest>`, `active_watches: BTreeMap<String, WatchEntry>`
  - `events: BTreeMap<u64, Arc<ThreadEvent>>`, `views: BTreeMap<String, Arc<DurableView>>`
  - `live`: streaming `text`, `reasoning`, `tools`, bounded terminal ring buffers, `committed_watermark`, `committed_generation`, `active_generation`
- **Device-Local Focus Etiquette**: `foreground` thread and `focused_views` stay strictly local (never replicated; background threads never steal focus).

### 7.3 `RuntimeHandle` (`Clone + Send + Sync`) & `LocalSet` Worker Boundary
Because Siphon `Scope`/`DurableEngine` futures stay `!Send` for `wasm32` compatibility, `octoii-runtime` encapsulates `LocalProfile`, `Node`, `ThreadSession`, and `Registrar` behind a **`Clone + Send + Sync` `RuntimeHandle`** backed by a single-threaded `LocalSet` worker:
- Apps (`octoii-desktop`, `octoii-mobile`, `octoii-cli`) only ever hold `RuntimeHandle` + `ReactiveStore` (and `ReadProfile` for concurrent read-only CLI inspection while `octoii-daemon` holds the writer lock).
- Clean modular layout inside `octoii-runtime`: `facade.rs` (`RuntimeHandle` + worker), `node.rs`, `session.rs` (`OpenThread`, `ThreadSession`, `TurnOutcome`), `runner/{mod,llm,compact,review,tool,files}.rs`, `history.rs`, `reactive.rs`, `profile.rs`, `reader.rs`, `sync.rs`, `membership.rs`, `remote.rs`.

---

## 8. Multi-Device Sync, `octoii-tunnel 0.0.1` P2P Transport & Deployment Topologies

- **Identity Unification (Zero X.509 Certs)**: Each device's Siphon Ed25519 `SigningKey` / `DeviceId` maps 1:1 to `octoii_tunnel::Keypair` / `PeerId`. `DeviceProfile` in `Catalog` (`d/<device_id>`) advertises optional `relays` and `direct_addrs` (E2EE synced automatically across devices).
- **Single-Tunnel Multi-ALPN Mesh (`octoii-edge::tunnel` over `octoii-tunnel 0.0.1`)**:
  - **`SYNC_ALPN` (`b"octoii/sync/v1"`)**: Direct peer-to-peer Siphon sync (`SyncFrame` over `FramedStream`) over Direct LAN / ICE / Relay with zero cloud round-trip when both peers are online.
  - **`EXEC_ALPN` (`b"octoii/exec/v1"`)**: Key-addressed `RemoteExec` (`siphon-sandbox::RemoteFrame` over `FramedStream`) replacing manual TCP + X.509 mTLS certificates. One daemon tunnel serves all local workspaces registered on that host, each strictly confined by `PathPolicy` + `PlatformSandbox`.
  - **`RosterAuthorizer` & Instant Revocation**: Incoming QUIC handshakes are gated directly by Siphon's signed `DeviceRoster` (`AuthVerifier`) before reaching any protocol handler or ICE state; `LocalProfile::revoke_device` calls `tunnel.disconnect(peer_id)` to immediately sever all live `RemoteExec` and P2P sync streams.
  - **Live Path Telemetry**: `Session::watch_path()` surfaces `Direct` / `ICE` / `Relay` + RTT into `octoii-runtime` (`ReactiveStore`) for Octara `0.0.2` UI indicators.
- **Zero-Trust Offline Edge Hub (`octoii-edge::SyncHubHandler`)**: `wasm32`-verified (zero `octoii-tunnel` dependency on `wasm32`), runs **only** `AuthVerifier` (never `ScopeKeyResolver`), deployable either as standalone `octoii-hub` or Cloudflare Workers + Durable Objects + R2 for offline mailboxes and hub-coordinated Lease arbitration (`HubCoordinatedRefStore`).
- **On-Demand `octoii-daemon` Scheduler**: Watches `Catalog` and thread scopes lightly; activates a `ThreadSession` (acquiring Lease, preparing workspace/extensions) **only** when a thread has pending `inbox/` items, unfinished `pending_effects`, a due Siphon `Alarm`, or a non-`Idle`/`Dormant` phase, and tears down the session + stops lease renewal as soon as the thread settles back to `Idle`/`Dormant`.

---

## 9. Workspace Blueprint & Phased Rollout

```text
octoii/
├── Cargo.toml
├── AGENTS.md
├── docs/
│   ├── ARCHITECTURE.md
│   └── IMPLEMENTATION_SPEC.md
├── crates/
│   ├── octoii-script         # QuickJS-NG v0.18.0 deterministic replayable JS sandbox
│   ├── octoii-shell          # Shell command AST parser for Effect permission weighing
│   ├── octoii-core           # Scope schemas, modular AgentMachine, octoii-ai 0.0.2, Permissions,
│   │                         # Window/Compaction, View/ViewRef, Extension/Registrar, Routing
│   ├── octoii-ext-std        # Self-contained standard extensions (all platforms incl. iOS)
│   ├── octoii-ext-host       # Optional heavy host extensions (browser and native host drivers)
│   ├── octoii-edge           # Zero-trust SyncHub (wasm32), HubCoordinatedRefStore, RemoteExec
│   ├── octoii-runtime        # Embeddable local node (RuntimeHandle Send+Sync facade, Node/Session,
│   │                         # runner/, TokioPackStore/Reader, Sync, O(1) ReactiveStore)
│   └── octoii-daemon         # Thin headless host (On-Demand Lease Scheduler, RemoteExecServer, Webhooks)
└── apps/
    ├── octoii-cli            # Fast pure-Rust CLI over octoii-runtime (concurrent reader capable)
    ├── octoii-desktop        # (O3) macOS native Octara 0.0.2 GPU app
    └── octoii-mobile         # (O4) iOS native Octara 0.0.2 GPU app
```

### Rollout Milestones
- **O1–O2 (v2.1 Clean Non-UI Stack on Siphon `v0.0.3` + `octoii-ai 0.0.2` + QuickJS-NG `v0.18.0`)**:
  - Siphon `v0.0.3` + `octoii-ai 0.0.2` + `octoii-script` + `octoii-shell` + permissions/compaction/extensions + `octoii-runtime` split (completed in v2.0).
  - **v2.1 Clean Architecture Pass**: True self-contained extensions (remove `ToolRuntime` god-object; Registrar-driven `execute`), dedicated `script/<outer_call_id>` batch-exact checkpoints, modular `octoii-runtime` + `Send + Sync` `RuntimeHandle`, O(1) structural-sharing `ReactiveStore` with full `meta`/`state` projection, and on-demand `octoii-daemon` scheduler + process lifecycle cleanup.
- **O3 (`octoii-desktop`, macOS Octara `0.0.2`)**: Bind `RuntimeHandle` + `ReactiveStore` into Octara `0.0.2` (`TaskCx` / `Signal` / `StateList` / `TextBuffer` / `octara-kit` / `octara-host-native`), ship Raycast-feel 3-pane desktop app, `⌘K` launcher, and unified View Stage.
- **O4 (`octoii-mobile`, iOS Octara `0.0.2` + `iroh` P2P + `siphon-fs`)**: Ship offline-first iPhone app (`< 24 MB` cache, GCS search, lazy `BlobCap`, thumb `ViewRef` & approvals) and optional `< 100 ms` workspace sync.
