# Octoii v2 Architecture (0→1 on Siphon `v0.0.3` + `octoii-ai` + Octara `0.0.1`)

> **Status**: Finalized v2 Architecture Specification  
> **Foundations**: **Siphon `v0.0.3`** (`devxiyang/siphon`) · **`octoii-ai 0.0.2`** (`crates.io`) · **QuickJS-NG `v0.18.0`** (isolated in `octoii-script`) · **Octara `0.0.1`** (`crates.io`, O3–O4)  
> **Toolchain**: Rust Edition `2024`, MSRV `1.100`, zero backwards-compatibility constraints.

---

## 1. Product Vision & Paradigm Shift

Octoii is a **Raycast-feel, native, ultra-fast, persistent, multi-device personal AI Agent** for macOS, iOS, CLI, and always-on headless execution nodes (Linux VPS / optional Cloudflare Durable Objects).

Octoii v2 fuses two proven strengths into one clean architecture:
1. **Local-First Peer Substrate (Siphon `v0.0.3` + Octara `0.0.1`)**: single native Rust binary embedding storage, E2EE multi-machine sync, Lease/Epoch fencing, and 120Hz GPU UI directly in-process—eliminating the legacy HTTP/SSE node monolith, Electron/Web shell, and vendored 34k-LOC Beak/Siphon kernel.
2. **Battle-Tested Product Depth**: full `octoii-ai` multimodal & catalogue integration, deterministic replayable QuickJS-NG `execute` sandbox, Effect + Shell-AST permission & second-model review engine, zero-copy `Window`/`Compaction`, and clean `Extension`/`Registrar` composition.

---

## 2. Clean Ecosystem & Layered Architecture

```text
                       ┌───────────────────────────────────────────────┐
                       │                     apps/                     │
                       │  octoii-desktop (Octara macOS, O3)            │
                       │  octoii-mobile  (Octara iOS, O4, lightweight) │
                       │  octoii-cli     (local PackStore/Reader)      │
                       └───────────────────────┬───────────────────────┘
                                               │
         ┌─────────────────────────────────────┴─────────────────────────────────────┐
         ▼                                                                           ▼
┌──────────────────────────────────────────┐   ┌──────────────────────────────────────────┐
│             octoii-runtime               │   │              octoii-daemon               │
│  (All-platform embeddable local node)    │   │  (Always-on headless host: VPS / macOS)  │
│  · LocalProfile (TokioPackStore/Reader   │   │  · Multi-Thread Lease scheduler loop     │
│    + shared Arc<NodeCache>)              │   │  · RemoteExecServer (mTLS)               │
│  · DeviceRoster enroll / revoke          │   │  · WebhookService & GitHub PR pollers    │
│  · Sync coordinator & lazy BlobCap read  │   │  · Local WorkspacePreparer host          │
│  · ThreadSession & LiveEventBus            │   └────────────────────┬─────────────────────┘
│  · ReactiveStore (merges KeyDiff +       │                        │
│    LiveEventBus + local focus for Octara)│                        │
└────────────────────┬─────────────────────┘                        │
                     └─────────────────────────┬────────────────────┘
                                               ▼
┌─────────────────────────────────────────────────────────────────────────────────────────┐
│                                      octoii-core                                        │
│  · Siphon Scope Schemas (Catalog / Thread / Memory + offline non-fenced inbox/)         │
│  · AgentMachine (siphon_durable::DurableHandler) + Zero-Copy Window & Compaction        │
│  · octoii-ai 0.0.2 Integration (InputContent, Model Catalogue, Credentials, OAuth)      │
│  · Effect + Shell-AST + Mode (default/auto-Review/full-access) + Grants Permissions     │
│  · Unified View / ViewRef / 4 SurfaceContent Primitives                                 │
│  · Extension / Registrar / Context Teller / WorkspacePreparer / CapabilityRouter        │
└────────────────────┬──────────────────────────────────────────────┬─────────────────────┘
                     ▼                                              ▼
┌──────────────────────────────────────────┐   ┌──────────────────────────────────────────┐
│         octoii-extensions & libs         │   │               octoii-edge                │
│  · octoii-script (QuickJS-NG v0.18.0)    │   │  · Zero-trust SyncHubHandler (wasm32!)   │
│  · octoii-shell  (Shell AST parser)      │   │  · HubCoordinatedRefStore (Lease CAS)    │
│  · octoii-ext-std (core lightweight exts)│   │  · HTTP / WebSocket / TCP (+ iroh P2P)   │
│  · octoii-ext-host (optional heavy exts: │   │  · mTLS RemoteExec client & server       │
│    browser and native host drivers)   │   └──────────────────────────────────────────┘
└──────────────────────────────────────────┘
═══════════════════════════════════════════════════════════════════════════════════════════
 External Cargo Foundations:  siphon v0.0.3 (git tag) | octoii-ai 0.0.2 | octara 0.0.1
```

### Layer Boundary Invariants
- **Siphon `v0.0.3`** owns zero product semantics (no Thread, Turn, Ask, Tool, LLM, View, or Git concepts). Consumed via Cargo `git = "ssh://git@github.com/devxiyang/siphon.git", tag = "v0.0.3"` (never vendored).
- **`octoii-ai 0.0.2`** owns LLM wire protocols, model catalogue, multimodal `InputContent`, `Usage`, `Credentials`, and provider drivers. Consumed directly from public `crates.io`.
- **`octara 0.0.1`** owns 120Hz GPU rendering, Signals, layout, IME, and native macOS/iOS shells. Consumed directly from public `crates.io`.
- **`octoii-runtime` vs `octoii-daemon`**: `octoii-mobile` (iOS) and `octoii-desktop` (macOS) embed `octoii-runtime` + `octoii-ext-std`, never pulling in daemon HTTP/Webhook servers or desktop-only extensions.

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
| `state` | Compact O(1)-preloadable `AgentState` (`phase`, `next_seq`, `active_window_start`, `pending_effects`, `active_watches`, `pending_approval`, `active_script_state`) | `FencedOnly` |
| `views/index`, `artifacts/index` | Compact O(1)-preloadable indexes of durable Views & Artifacts | `FencedOnly` |
| `e/<seq:u64_be>` | **Unified Causal Event Log**: `UserMessage` (multimodal `InputContent` + `ViewRef` + `active_view`), `AssistantTurn`, `ToolCall`, `ToolResult`, `ViewUpdated`, `ApprovalRequested`, `ApprovalResolved`, `WatchRegistered`/`Triggered`/`Cancelled`, `InterruptNotice`, `CompactionRecap` | `FencedOnly` |
| `inbox/<hlc>_<device>` | **Offline Lock-Free User Dropbox**: prompts, steers, stops, approvals written via Siphon `v0.0.3` `Scope::begin_non_fenced` / `commit_non_fenced` **even when the cached head carries another device's active Lease**! | Auto-merge (non-`FencedOnly`; Lease holder drains into `e/` on sync) |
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
Runs on Siphon `v0.0.3`'s concurrent `DurableEngine::run()`:
- **Concurrent Tool Effects & Instant Cancellation**: `DurableEngine` drives multiple parallel tool effects concurrently, cancels in-flight futures immediately upon `Directive::CancelEffect`, and drops all in-flight futures before delivering `DurableEvent::LeaseLost` on takeover.
- **Explicit `EffectOutcome::Interrupted { started_epoch }`**: After crash or Mac → VPS Lease handoff, interrupted effects are surfaced explicitly to the model/user and never blindly replayed.
- **Dual-Channel Streaming vs Durability**: Ephemeral 120Hz token deltas, tool progress, and live split-PTY terminal chunks flow over `LiveEventBus` (never committing per-token to Prolly Tree); durable commits happen strictly at semantic transition boundaries.
- **Subagents & Child Threads**: Cross-scope `Directive::SendSignal` coordinates parent/child Thread Scopes. Inbox relay envelopes retain the native `SignalId`; lease holders enqueue them through Siphon before deleting the envelope, so native receipts cover crash retries across devices.

### 4.2 `octoii-ai 0.0.2` Integration
Replaces all hand-rolled HTTP/SSE provider code:
- Uses `octoii_ai::vocabulary` (`Request`, `InputContent`, `FileRef`, `ImageDetail`, `Usage`) so images, PDFs, and frozen `ViewRef` screenshots flow natively into turns.
- Uses `octoii_ai::catalogue::Model` (`context_length`, `Features`, `InputLimits`) to drive automatic compaction thresholds and image resizing.
- Uses `octoii_ai::models::{Models, Provider}`, `Credentials`, and `Transport` (supporting OpenAI, Anthropic, Ollama, OAuth sign-in, and custom extension-contributed providers, plus mock `Transport` for deterministic DST).

### 4.3 Effect-Based Permission & Second-Model Review Engine
Carried forward from battle-tested Octoii product semantics:
- Every tool declares its **`Effect`** (using `octoii-shell` AST parsing for shell command lines):
  - `Effect::Reads` | `Effect::Browses` | `Effect::Calls` | `Effect::Delegates` | `Effect::External` | `Effect::Edits(Vec<PathBuf>)` | `Effect::Runs { line, ... }` | `Effect::Acts { tool }`
- Three explicit thread modes (`Mode`):
  - **`Default`**: reads, workspace/scratchpad/memory edits, and sandboxed commands writing within workspace go ahead; writes beyond sandbox, unsandboxed commands, and external acts return `Verdict::Ask`.
  - **`Auto`**: reads, workspace edits, and read-only shell command lines go ahead; everything else returns `Verdict::Review` (evaluated by a dedicated second reviewer model effect before execution!).
  - **`FullAccess`**: everything goes ahead.
- **Persistent Per-Project `Grants { commands, paths, tools }`**: Stored in `Catalog/grant/<project_id>` (E2EE synced across devices); `"always"` approval extracts canonical command patterns (e.g., `git push *`), path globs, or tool names.
- **Zero-Bypass `Audience::Explorer`**: Read-only subagents cannot invoke mutating tools or bypass `PathPolicy`.

### 4.4 Zero-Copy Window & Automatic Context Compaction
- Tracks exact active window token count from the last assistant turn's `octoii_ai::vocabulary::Usage` (`context_tokens + output_tokens`) plus byte-based estimation (`bytes / 4`) for subsequent entries.
- Triggers compaction when `tokens(window) + RESERVE_TOKENS (16K) > model.context_length` (or when a provider refuses a request as too long).
- Cuts strictly on step boundaries (`UserMessage` / `AssistantTurn`), keeping at most `KEPT_TOKENS (20K)` of latest work while **never separating a `ToolCall` from its `ToolResult`** and preserving the initiating `UserMessage` of the active turn.
- Appends a single `CompactionRecap` event and advances `state.active_window_start` without mutating or copying historical `e/<seq>` entries.

---

## 5. Deterministic QuickJS-NG `execute` Engine (`octoii-script`)

Replaces the temporary JSON step pipeline with a full, deterministic JavaScript async runtime built on **`quickjs-ng v0.18.0`**:
- **API & Guarantees**:
  - Executes `code: String` as the body of an `async` function with bound host tools under `tools.*`, synchronous `search(query, limit?)` over the turn's budgeted MCP catalog (default 5, max 20 matches), `text(value)`, `image(block)`, and `console.log`.
  - Strictly bounded by `Limits { memory_max (64 MiB), steps_max (1_000_000) }`, deterministic `seed: u64`, and host-supplied `time_ms: i64`.
  - Steps synchronously to `Progress::Waiting(Vec<Call>) | Returned(Option<String>) | Threw(Thrown) | OutOfSteps`.
- **Crash & Approval Replayability**:
  - Each settled inner tool call is persisted in `ScriptState { began_ms, settled: Vec<Settled> }` with its exact `time_ms` and outcome.
  - Across human approvals, crashes, or cross-machine Lease handoffs, the script deterministically replays settled calls in microseconds on a fresh QuickJS-NG engine until reaching unsettled calls—giving full JS loops and `Promise.all` with zero nondeterministic replay drift.
- **Compact `<script_tools>` Declarations**:
  - Deduplicated top-level TypeScript `$defs` type aliases and minimal return shapes keep prompt overhead compact, with an 8 KB MCP catalog budget overflowing into 1-line index entries discoverable via `search(query, limit?)`.

---

## 6. Clean `Extension` & `Registrar` Composition

`octoii-core` knows **none** of the concrete extensions. Every capability plugs in via `Extension::build(self: Box<Self>, registrar: &mut Registrar)`:
- **Tools** (`Exposure::Direct | Script | Both`, `Audience::All | Working | Root`)
- **Providers** (custom `octoii_ai::models::Provider` implementations supplied by extensions)
- **Context Tellers** (`Teller` contributing prompt sections such as environment, instructions, repo status, memory, skills)
- **Workspace Preparers** (`WorkspacePreparer`, e.g., `git` isolated worktree creation on Thread start)
- **Cleanup Hooks** (`on_thread_deleted` releasing terminals, browser pages, scratchpads)

### Pragmatic Crate Grouping (Platform-Clean, Low Cargo Friction)
- **`octoii-ext-std`** (lightweight, compiles cleanly on macOS, iOS, Linux, Windows):
  - `base` (environment & instructions teller), `memory` (Memory Scope recall & write), `skills` (reusable skill discovery), `coding` (`read` incl. text/image/paginated PDF via `lopdf`, `write`, `edit`, `glob`, `grep`, `shell` with timeout→continuable background & separate stdout/stderr capture), `artifact` (inline + workspace binary `local_files` → FastCDC `BlobCap`), `view`, `web_fetch` (DNS-level SSRF + HTML→Markdown), `web_search`, `watch` (`github_pr` / `timer` on Siphon `Alarm` / `webhook` / `cancel`), `thread` (`read | send`), `delegate`, `question`, `terminals` (using Siphon `v0.0.3` split `PtyProcess::into_parts()` → `(PtyReader, PtyControl)` for true concurrent `LiveEvent::TerminalChunk` streaming!), `mcp` (budgeted search + JSON-RPC client), `git` (repo context teller, worktree `WorkspacePreparer`, `diff` View reader — no model-facing `tools.git`).
- **`octoii-ext-host`** (optional heavy host/desktop-only extensions, excluded from iOS builds):
  - `browser` (CDP / `WKWebView` driver, `open(url | artifact)` returning `view_id`).

---

## 7. Unified `View`, `ViewRef` & `ReactiveStore` for Octara (120Hz)

### 7.1 Unified `View` & `ViewRef`
- **6 `ViewKind`s**: `surface | file | diff | artifact | browser | terminal` with flat `ViewTarget`.
- **4 Raycast-Style `SurfaceContent` Primitives** (`detail | table | metrics | checklist`, `deny_unknown_fields`, read-only safe interactions, zero side-effecting buttons).
- **Unified `ViewRef { view_id, kind, anchor, evidence, note? }`** (freezing text snippet or screenshot `BlobCap` at submission time) + lightweight `active_view` context attached on message submission + `:view{id=...}` / `::view{id=...}` / `:thread{id=...}` grammar.

### 7.2 `octoii-runtime::ReactiveStore` (Single UI Binding Surface)
Eliminates manual reconciliation of durable vs. streaming state in UI code:
- **`CatalogProjection`**: Subscribes to `Catalog` Scope `KeyDiff` + local `TrigramIndex` / `FlatStateIndex` (`< 3 ms` `⌘K` search) and exposes sorted thread lists, workspace/device statuses, and unread/running indicators.
- **`ThreadProjection`**: Atomically fuses committed `Thread` Scope `e/<seq>` + `v/<view_id>` `KeyDiff`s with ephemeral `LiveEventBus` deltas (`TokenDelta`, `ReasoningDelta`, `ToolProgress`, `TerminalChunk`) and device-local viewport focus etiquette (background threads never steal focus; Mac & iPhone keep independent view focus).
- **Runtime API**: `Node::open_thread` returns `OpenThread`; `Node::thread_session` creates a persistent `ThreadSession`; `Node::submit` returns `TurnOutcome`. Each Thread owns an independent live bus, with stream generations and durable watermarks preventing late deltas from reviving completed or cancelled turns.
- **Direct Octara Signal Binding**: `octoii-desktop` (macOS) and `octoii-mobile` (iOS) bind Octara Signals directly to `CatalogProjection` & `ThreadProjection` in-process (zero local HTTP/JSON, `< 100 ms` cold start, `< 24 MB` iOS cache budget + BIP-158 `GcsFilterIndex`).

---

## 8. Multi-Device Sync, RemoteExec & Deployment Topologies

- **Zero-Trust Edge Hub (`octoii-edge::SyncHubHandler`)**: `wasm32`-verified, runs **only** `AuthVerifier` (never `ScopeKeyResolver`), deployable either as standalone `octoii-hub` or Cloudflare Workers + Durable Objects (WebSocket Hibernation + atomic CAS) + R2 (zero-egress encrypted chunks).
- **Hub-Coordinated Multi-Device Leases (`HubCoordinatedRefStore`)**: Prevents split-brain effect execution across multiple online daemons while `Scope::commit_non_fenced` preserves true offline `inbox/` queuing on mobile devices.
- **mTLS `RemoteExec` & Capability Routing**: `DeviceSelector` (`Local` | `WorkspaceHost` | `Capability` | `CloudEdge`) transparently routes `siphon-sandbox` workspace calls between Mac/iPhone/VPS over authenticated `RemoteExec` (and future `iroh` P2P direct streams).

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
│   ├── octoii-core           # Scope schemas, AgentMachine, octoii-ai 0.0.2, Permissions,
│   │                         # Window/Compaction, View/ViewRef, Extension/Registrar, Routing
│   ├── octoii-ext-std        # Standard lightweight extensions (all platforms incl. iOS)
│   ├── octoii-ext-host       # Optional heavy host extensions (browser and native host drivers)
│   ├── octoii-edge           # Zero-trust SyncHub (wasm32), HubCoordinatedRefStore, RemoteExec
│   ├── octoii-runtime        # Embeddable local node (TokioPackStore/Reader, Profile, Sync,
│   │                         # ThreadSession, ReactiveStore for Octara Signals & CLI)
│   └── octoii-daemon         # Thin always-on headless host (Lease loop, RemoteExecServer, Webhooks)
└── apps/
    ├── octoii-cli            # Fast pure-Rust CLI over octoii-runtime (concurrent reader capable)
    ├── octoii-desktop        # (O3) macOS native Octara 0.0.1 GPU app
    └── octoii-mobile         # (O4) iOS native Octara 0.0.1 GPU app
```

### Rollout Milestones
- **O1–O2 (v2.0 Complete Non-UI Stack on Siphon `v0.0.3` + `octoii-ai 0.0.2` + QuickJS-NG `v0.18.0`)**:
  - Upgrade Siphon to `v0.0.3` (concurrent `TokioPackReader`, offline `commit_non_fenced` `inbox/`, split `PtyProcess` streaming, concurrent `DurableEngine` effects, shared `Arc<NodeCache>`).
  - Replace hand-rolled LLM code with **`octoii-ai 0.0.2`** (multimodal `InputContent`, model `catalogue`, `Credentials`).
  - Add **`octoii-script`** (QuickJS-NG `v0.18.0` deterministic replayable `execute`) + **`octoii-shell`** + **Effect/Mode/Review/Grants** permission engine + **Zero-Copy Window/Compaction** + **`Extension`/`Registrar`** composition.
  - Split **`octoii-runtime`** (with **`ReactiveStore`**) cleanly out of **`octoii-daemon`** and verify full-stack multi-device DST + end-to-end tests.
- **O3 (`octoii-desktop`, macOS Octara `0.0.1`)**: Bind `ReactiveStore` directly to Octara Signals, ship Raycast-feel 3-pane desktop app, `⌘K` launcher, and unified View Stage.
- **O4 (`octoii-mobile`, iOS Octara `0.0.1` + `iroh` P2P + `siphon-fs`)**: Ship offline-first iPhone app (`< 24 MB` cache, GCS search, lazy `BlobCap`, thumb `ViewRef` & approvals) and optional `< 100 ms` workspace sync.
