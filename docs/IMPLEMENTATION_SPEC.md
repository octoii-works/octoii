# Octoii v2 — Implementation Specification (O1–O2 on Siphon `v0.0.1`)

> **Scope**: Everything **except** Octara desktop/mobile native UI (`O3–O4`, awaiting `octara 0.0.1` on `crates.io`).  
> **Foundation**: Strictly built on `siphon-*` crates pinned to `git = "ssh://git@github.com/devxiyang/siphon.git", tag = "v0.0.1"` (zero vendoring, zero C SQLite, zero Electron/Web).

---

## 0. Workspace Layout (O1–O2)

```text
octoii-next/
├── Cargo.toml
├── AGENTS.md
├── docs/
│   ├── ARCHITECTURE.md
│   └── IMPLEMENTATION_SPEC.md
├── crates/
│   ├── octoii-core/     # O1: Scope schemas, AgentMachine (DurableHandler), View/ViewRef, LLM providers,
│   │                    #     Tool declarations/registry, Capability router, Dual-channel live events, DST
│   ├── octoii-tools/    # O2: Coding (siphon-sandbox), PDF read, artifact (BlobCap), view, web_fetch (SSRF),
│   │                    #     watch (Alarm/Signal), execute script runtime + search(), thread/terminal/browser/mcp
│   ├── octoii-edge/     # O2: Zero-trust Sync Hub (Cloudflare DO/R2 compatible Sans-I/O + HTTP/WS client),
│   │                    #     iroh/TCP peer sync & RemoteExec framing bridge over siphon_sandbox::remote
│   └── octoii-daemon/   # O2: Always-on headless node (PackStore + Tokio + Lease engine + Sync + RemoteExec host)
└── apps/
    └── octoii-cli/      # O2: Fast pure-Rust CLI directly over local PackStore (no mandatory local daemon)
```

### Mandatory Engineering Rules
1. Follow `AGENTS.md` strictly: Clean Code, no boolean flag parameters, KISS/YAGNI, zero legacy v1 compatibility shims, inline `#[cfg(test)] mod tests`.
2. **Respect Siphon `v0.0.1`'s exact public API**:
   - `siphon_store`: `ChunkStore`, `RefStore`, `PackStore`, `MemStore`, `TieredStore`, `FaultInjectingStore`, `PersonalMembership`, `StaticMembership`, `AuthVerifier`, `ScopeKeyResolver`, `ScopeId`, `DeviceId`, `ChunkCap`, `HlcTimestamp`, `Durability`.
   - `siphon_db`: `Scope`, `ScopeConfig`, `ScopeSnapshot`, `ScopeTx`, `BlobStore`, `BlobCap`, `KeyDiff`, `KeyRange`, `MergePolicies`, `MergePolicy`, `FlatStateIndex`, `TrigramIndex`, `GcsFilterIndex`, `sync::*`.
   - `siphon_durable`: `DurableEngine`, `DurableHandler` (**note `read_keys(&self, event)` + synchronous `handle(&mut self, tx, event)`!**), `DurableEvent`, `EffectOutcome::Interrupted`, `Directive`, `Clock`, `Spawner`, `EffectRunner`, `SignalRouter`.
   - `siphon_sandbox`: `Executor`, `DynExecutor`, `LocalExecutor`, `PathPolicy`, `PlatformSandbox`, `CommandSpec`, `PtySize`, `remote::*`.
   - `siphon_tokio`: `TokioClock`, `TokioSpawner`, `TokioWorkPool`.
3. **Zero warnings**: `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` must pass cleanly.

---

## 1. Milestone O1: `octoii-core` + Full-Stack Multi-Device Simulation

### 1.1 Scope Schemas & Canonical Keys (`schema.rs`, `catalog.rs`, `memory.rs`)
Use deterministic compact serialization (e.g. `serde` + `postcard` or canonical JSON where human readability/tool JSON interop matters; keep keys strictly ordered UTF-8 / big-endian binary).

- **`Catalog` Scope (`ScopeId` derived deterministically for user catalog)**:
  - `t/<thread_id_hex>` → `ThreadSummary { id, scope_id, title, pinned, archived, status, workspace_id, active_view_id, updated_hlc }`
  - `w/<workspace_id>` → `WorkspaceSpec { id, name, root_path, host_device_id, sync_scope_id }`
  - `d/<device_id_hex>` → `DeviceProfile { id, name, os, capabilities, last_seen_hlc }`
  - `cfg/providers/<name>`, `cfg/mcp/<name>`, `cfg/prefs`
  - `secret/<name>` → `SecretRecord { value, updated_hlc }` (stored encrypted automatically by Siphon E2EE!)
  - `MergePolicies`: `LwwHlc` across catalog prefixes.

- **`Thread` Scope (1 independent `ScopeId` per Thread)**:
  - **Fixed O(1)-preloadable control keys** (declared in `AgentMachine::read_keys()`!):
    - `meta` → `ThreadMeta { thread_id, title, model, workspace_id, parent_thread_id, audience: Audience, system_prompt_hash, created_hlc }`
    - `state` → `AgentState { phase: Idle | RunningLlm | RunningTools | WaitingApproval | Dormant, next_seq: u64, active_turn_id: Option<u64>, pending_effects: BTreeMap<EffectId, PendingEffectMeta>, active_watches: BTreeMap<WatchId, WatchRecord>, pending_approval: Option<ApprovalRequest> }`
    - `views/index` → `ViewIndex { views: BTreeMap<ViewId, ViewSummary> }`
    - `artifacts/index` → `ArtifactIndex { artifacts: BTreeMap<ArtifactId, ArtifactSummary> }`
  - **Append-only Causal Timeline** (`MergePolicy::FencedOnly`):
    - `e/<seq:u64_be>` → `ThreadEvent` (`UserMessage { parts, active_view, sender_device }`, `AssistantTurn { text, reasoning?, tool_calls, usage }`, `ToolResult { call_id, tool_name, output, is_error, interrupted, view_id? }`, `ViewUpdated { view_id, kind, revision, title }`, `ApprovalRequested`, `ApprovalResolved`, `WatchRegistered`, `WatchTriggered`, `WatchCancelled`, `InterruptNotice { effect_id, started_epoch, summary }`, `CompactionCheckpoint`)
  - **Lock-Free Multi-Device User Dropbox** (auto-merged across offline devices without Lease contention!):
    - `inbox/<hlc_be>_<device_hex>` → `InboxItem` (`SubmitMessage`, `Steer`, `Cancel`, `ResolveApproval`)
    - Also delivered via `siphon_durable::Signal` (`topic = "octoii.inbox"`) so online Lease holders wake immediately, and Lease acquisition drains any offline-merged `inbox/` items!
  - **Durable Views & Artifacts** (`MergePolicy::FencedOnly`):
    - `v/<view_id>` → `DurableView { id, kind, title, revision, open, content: ViewPayload }`
    - `a/<artifact_id>` → `ArtifactManifest { id, title, files: BTreeMap<String, ArtifactEntry { media_type, size, blob: BlobCap }> }`
  - **Working Memory** (`MergePolicy::FencedOnly`):
    - `m/<key>` → arbitrary thread working memory bytes.

- **`Memory` Scope**:
  - `mem/<id>` → `MemoryEntry { id, scope_tag, title, body, updated_hlc }`
  - Local `DerivedIndex` integration: `TrigramIndex` + `FlatStateIndex` + `GcsFilterIndex` (BIP-158 light filter for mobile).

### 1.2 Unified `View`, `SurfaceContent`, & `ViewRef` (`view.rs`)
Strictly match `docs/ARCHITECTURE.md` §7:
- `ViewKind`: `Surface | File | Diff | Artifact | Browser | Terminal`
- Flat `ViewTarget`:
  - `File { path, start_line?, end_line? }`
  - `Diff { old?, new?, path? }`
  - `Artifact { artifact_id, path? }`
  - `Browser { page }`
  - `Terminal { terminal }`
- `SurfaceContent` (`#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]`):
  - `Detail { summary?, markdown, metadata: Vec<MetadataItem> }`
  - `Table { columns: Vec<TableColumn>, rows: Vec<TableRow>, caption? }`
  - `Metrics { items: Vec<MetricItem> }`
  - `Checklist { items: Vec<ChecklistItem> }` (status: `Pass | Fail | Skipped | Pending`)
- `ViewRef { view_id, kind, anchor: ViewAnchor, evidence: ViewEvidence, note? }`
- `ActiveViewContext { view_id, kind, location }`
- Card formatting & parsing helpers for `:view{id=<id>}`, `::view{id=<id>}`, and `:thread{id=<id>}`.

### 1.3 `AgentMachine` (`agent.rs`)
Implements `siphon_durable::DurableHandler`:
- `read_keys(&self, event)` returns the exact fixed control keys (`meta`, `state`, `views/index`, `artifacts/index`, plus specific target key if `event` references a specific `view_id` or `inbox` key).
- `handle(&mut self, tx, event)` executes pure, deterministic, synchronous state transitions:
  - `LeaseAcquired { epoch }` → resumes pending work or returns idle.
  - `LeaseLost` → clean local yield.
  - `Signal { topic, payload }`:
    - `"octoii.user.message"` / `"octoii.user.steer"` → append `UserMessage` to `e/<seq>`, advance `next_seq`, schedule `"llm.turn"` (or record pending steer if mid-turn).
    - `"octoii.user.cancel"` → emit `Directive::CancelEffect` for all in-flight effects, return to `Idle`.
    - `"octoii.approval.resolve"` → record `ApprovalResolved`, dispatch approved tool calls or return denial to LLM.
    - `"octoii.watch.trigger"` / `"octoii.thread.signal"` → append wakeup event, schedule `"llm.turn"`.
  - `Alarm { id, scheduled_at }` → match active `WatchRecord` timer, clear it, append `WatchTriggered`, schedule `"llm.turn"`.
  - `EffectFinished { id, outcome }`:
    - `"llm.turn"`:
      - `Completed` → append `AssistantTurn`; if tool calls exist, check approval policy & emit parallel `Directive::ScheduleEffect` per tool call (each stamped with `DeviceSelector` routing metadata); otherwise transition to `Idle`.
      - `Failed` → record error and return to `Idle`.
      - `Interrupted { started_epoch }` → append `InterruptNotice`, transition to `Idle` (or explicit resumable state; never blindly duplicate side effects).
    - `"tool.<name>"`:
      - `Completed` → decode `ToolEffectOutput` (result + optional `ViewMutation` / `ArtifactMutation` / `WatchDirective` / `CrossScopeSignal`), apply view/artifact mutations atomically into `tx`, emit any `SetAlarm`/`SendSignal` directives, and once all `pending_effects` in the turn finish, schedule next `"llm.turn"` (unless waiting on `watch` / `question` → transition to `Dormant`).
      - `Interrupted { started_epoch }` → append `ToolResult { interrupted: true, ... }` + `InterruptNotice` so the model explicitly sees the interruption and decides how to recover.

### 1.4 Dual-Channel Live Streaming (`stream.rs`)
- `LiveEventBus`: lock-free/bounded broadcast channel emitting `LiveEvent` (`TokenDelta`, `ReasoningDelta`, `ToolProgress`, `TerminalChunk`, `ViewTouched`, `TurnStateChanged`) for 120Hz UI / CLI rendering without touching Prolly Tree per token.
- `Durable` commits occur strictly at `DurableEngine` transition boundaries (plus optional coarse checkpointing if configured).

### 1.5 Pluggable `LlmProvider` (`llm.rs`) & Compact Tool Declarations (`declarations.rs`)
- `LlmProvider` async trait (`complete_turn(request, live_sink) -> Result<LlmResponse>`):
  - `OpenAiProvider` (HTTP/SSE streaming, Responses / Chat Completions compatible, pure-Rust `reqwest` with `rustls-tls` — zero OpenSSL C deps!).
  - `AnthropicProvider` (HTTP/SSE streaming, Messages API, pure-Rust `reqwest` + `rustls-tls`).
  - `MockLlmProvider` (deterministic scripted/fault-injectable provider for unit tests & DST!).
- `declarations.rs`: compact TypeScript declaration generator for `<script_tools>` with deduplicated top-level `$defs` type aliases, minimal return shapes, and 8 KB MCP catalog budget (overflowing MCP tools emit compact 1-line index + `search(query, limit?)` hint).

### 1.6 Capability Routing (`routing.rs`)
- `DeviceSelector`: `Local`, `WorkspaceHost(WorkspaceId)`, `Capability(DeviceCapability)`, `CloudEdge`.
- `CapabilityRouter`: resolves target device from `Catalog` `DeviceProfile`s and dispatches `"tool.*"` effects to local or remote `EffectRunner`s.

### 1.7 Full-Stack Multi-Device Simulation Tests (`sim.rs`)
Using `siphon_store::{MemStore, FaultInjectingStore, PersonalMembership}`, `siphon_db::sync`, and `siphon_durable::DurableEngine`:
- Simulate 3 devices (`Mac`, `iPhone`, `VPS`) + untrusted Relay:
  1. `Mac` starts a multi-step agent turn with tool calls;
  2. `Mac` crashes mid-tool (`kill -9` / Lease expiry);
  3. `iPhone` is offline, queues a steering message + approval into `inbox/`;
  4. `VPS` acquires Lease (`epoch + 1`), sees `EffectOutcome::Interrupted`, syncs `iPhone`'s offline message on reconnect, completes the turn with a `surface` View + `BlobCap` Artifact;
  5. Assert all 3 devices converge to the exact same byte-for-byte Prolly Tree root hash, zero split-brain commits, zero blind tool replay, and `iPhone` can read the View & lazily fetch the `BlobCap`!

---

## 2. Milestone O2: `octoii-tools`, `octoii-edge`, `octoii-daemon`, `octoii-cli`

### 2.1 `octoii-tools`
Implements the complete validated tool set on `siphon_sandbox::Executor` + `siphon_db::BlobStore`:
- **Coding (6 tools, `Both`)**:
  - `read`: text (line offset/limit), image metadata + `BlobCap`, and paginated PDF extraction (pure-Rust `lopdf`!).
  - `write`, `edit` (exact unique replacement), `glob`, `grep` — strictly mediated by `siphon_sandbox::Executor` (`PathPolicy`, zero TOCTOU).
  - `shell`: executes via `Executor::spawn_cmd`; on timeout, preserves running process handle & captured stdout/stderr as a continuable background handle (queryable output, status, cancel with verified process-group reaping).
- **`artifact` (`Both`)**: `create` / `update` / `read` / `list` supporting inline UTF-8 `files` AND `local_files` (read through `Executor` with regular-file & size limits, stored as FastCDC `BlobCap`, returns `view_id`).
- **`view` (`Both`, `Audience::Working`, read-only)**: `present` / `update` / `show` (validates `file` readability via `Executor`) / `list` / `close`.
- **`web_fetch` (`Both`)**: HTTP(S) only, DNS-level SSRF check blocking loopback/private/link-local/unspecified/ULA IPs on both initial host and every redirect hop, bounded streaming byte cap, clean HTML→Markdown text conversion.
- **`watch` (`Both`, `Audience::Root`)**: `github_pr { repository, pull_request, head, check_run? }`, `timer { after_seconds? | until?, reason }` (backed directly by Siphon `Alarm`!), `webhook { filter }`, `cancel { id }`.
- **`execute` (`Direct`)**: deterministic script runner supporting multi-step tool composition + synchronous `search(query, limit?)` over the request's bound MCP catalog.
- **`question` & `delegate` (`Direct`)**, **`tools.thread` (`read | send`)**, **`tools.terminal` (PTY session manager returning `view_id`)**, **`tools.browser` (`BrowserDriver` trait with `open(url | artifact)` returning `view_id` + pluggable CDP/mock driver)**, **`tools.mcp` (`McpClient` trait + stdio/HTTP JSON-RPC client)**.
- **Strict `Audience::Explorer` enforcement**: zero bypasses — Explorer subagents can only invoke read-only tools.

### 2.2 `octoii-edge`
- **Zero-Trust Sync Protocol Transport**:
  - `SyncHubHandler` (pure Rust, runtime-agnostic, runs ONLY `AuthVerifier`, NEVER `ScopeKeyResolver` — ready for both standalone HTTP/WS server and Cloudflare Durable Objects + R2 Mode A!).
  - `EdgeSyncClient` (HTTP/WebSocket client over `reqwest`/WebSocket or direct TCP/QUIC peer transport) bridging `siphon_db::sync` frames (`Negentropy`, `Push-Delta`, `Pipelined Merkle Diff`, `Snap Sync`).
- **RemoteExec Bridge**:
  - Client & server framing over `siphon_sandbox::remote` so a Mac/iPhone/Cloud node can transparently execute `Executor` operations (`read_file`, `write_file`, `glob`, `grep`, `spawn_cmd`, `open_pty`) on a remote Linux VPS / Mac host.

### 2.3 `octoii-daemon`
- Always-on headless execution node (`siphon-tokio` + `PackStore` + `PersonalMembership` + `DurableEngine` loop):
  - Runs local `AgentMachine` for eligible scopes (respecting `Lease` / `Epoch` handoff);
  - Serves `RemoteExec` requests for locally registered workspaces (`LocalExecutor` + `PathPolicy` + `PlatformSandbox`);
  - Runs continuous background sync against `octoii-edge` / peers and background `watch` observers (`github_pr` poller, timers via Siphon `Alarm`).

### 2.4 `octoii-cli`
- Fast pure-Rust CLI directly opening the local `PackStore` (zero mandatory daemon required for local reads/search/offline queuing!):
  - `octoii init` — initialize local identity (`MasterRootKey` + `DeviceKeypair`) & `PackStore`
  - `octoii new [--workspace <path>] [--model <id>]` — create a new Thread Scope
  - `octoii chat <thread_id> [message]` — interactive streaming chat + live tool/view rendering (works both online & offline queue!)
  - `octoii threads` — list `Catalog` threads
  - `octoii views <thread_id>` — inspect durable Views (`detail`/`table`/`metrics`/`checklist`/`file`/`diff`/`artifact`)
  - `octoii search <query>` — instant `< 3ms` search via local `TrigramIndex`
  - `octoii secrets set/list` — manage E2EE secrets vault in `Catalog`
  - `octoii devices` — list/add/revoke authorized devices in `PersonalMembership`
  - `octoii sync` — trigger one-shot or continuous sync against an `octoii-edge` hub or peer
  - `octoii daemon` — launch `octoii-daemon` headless node

---

## 3. Verification Checklist (Before Final Push)
1. `cargo test --workspace` — 100% green, including:
   - Full-stack multi-device `SimCluster` DST (Mac crash + iPhone offline steer/approval + VPS Lease takeover + `Interrupted` recovery + byte-for-byte convergence)
   - Zero-bypass `Audience::Explorer` tests
   - SSRF protection & redirect tests for `web_fetch`
   - PDF pagination & out-of-policy rejection tests for `read`
   - `artifact` workspace binary bundling + source-deletion durability tests
   - `shell` timeout→background continuation & process-group reaping tests
   - `octoii-edge` end-to-end encrypted sync + `RemoteExec` loopback integration tests
   - `octoii-cli` end-to-end smoke tests over real `PackStore`
2. `cargo clippy --workspace --all-targets -- -D warnings` — zero warnings.
3. Verify zero `vendor/siphon/` and clean `Cargo.toml` pinning `siphon-*` to `tag = "v0.0.1"`.
4. Clean milestone commits pushed to `origin/main`.


## 4. Siphon v0.0.2 follow-up

- **Concurrent local access.** Siphon v0.0.1 opens a PackStore with an exclusive process lock. A standalone CLI and a running daemon must take turns opening the same profile. Siphon v0.0.2 should expose a safe concurrent-reader and writer contract for this use case.
- **Offline writes on an already leased thread.** Siphon v0.0.1 fences the entire Thread ref. A device whose cached head carries a lease owned by another device cannot publish an `inbox/` row offline. The crash simulation exercises an inbox branch created from a pre-lease snapshot. Siphon v0.0.2 should expose a publication path for offline inbox inputs that preserves fencing for execution state.
- **Interruptible PTY I/O.** The pinned `PtyProcess` exposes blocking reads and requires exclusive mutable access for reads, writes, resize, and termination. Its native handle exposes no readiness polling or split I/O. A streaming reader would prevent terminal controls from running while the read is blocked. On macOS, an undrained terminal can also block process reaping while the master remains open. Siphon v0.0.2 should expose interruptible PTY reads alongside the existing process-group lifecycle controls.
