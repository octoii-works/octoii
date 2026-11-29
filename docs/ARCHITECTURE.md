# Octoii v2 Architecture (0→1 on Siphon `v0.0.3` + `octoii-ai 0.0.2` + Octara `0.0.12`)

> **Status**: Finalized v2.3 Architecture Specification (5-Pillar Kernel + `octoii-tunnel 0.0.1` + Resident Desktop Daemon & Shared Octara `0.0.12` UI)
> **Foundations**: **Siphon `v0.0.3`** (`devxiyang/siphon`) · **`octoii-ai 0.0.2`** (`crates.io`) · **`octoii-tunnel 0.0.1`** (`crates.io`) · **QuickJS-NG `v0.18.0`** (isolated in `octoii-script`) · **Octara `0.0.12`** (`crates.io`, O3–O4)
> **Toolchain**: Rust Edition `2024`, MSRV `1.100`, zero backwards-compatibility constraints.

---

## 1. Product Vision & Paradigm Shift

Octoii is a **Raycast-feel, native, ultra-fast, persistent, multi-device personal AI Agent** for macOS, iOS, CLI, and always-on headless execution nodes (Linux VPS / optional Cloudflare Durable Objects).

Octoii v2 fuses two proven strengths into one clean architecture:
1. **Local-First Peer Substrate (Siphon `v0.0.3` + `octoii-tunnel 0.0.1` + Octara `0.0.12`)**: zero Electron, zero local HTTP monolith, zero vendored storage kernels. On macOS desktop, a tiny resident `octoii-daemon` (`launchd` / `SMAppService`) stays running even when the UI app is closed—keeping `octoii-tunnel` P2P/RemoteExec, Watches, Alarms, and background turns alive at `< 20 MB` and 0 GPU—while `octoii-desktop` and `octoii-cli` read Siphon packs directly in-process via lock-free `TokioPackReader` and stream live turns/commands over a binary local Unix Domain Socket (`< 0.1 ms`). On iOS, `octoii-mobile` embeds `octoii-runtime` + Siphon directly in-process as an offline-capable light peer.
2. **Battle-Tested Product Depth**: full `octoii-ai` multimodal & catalogue integration, deterministic batch-replayable QuickJS-NG `execute` sandbox, Effect + Shell-AST permission & second-model review engine, zero-copy `Window`/`Compaction`, self-contained `Extension`/`Registrar` composition, and a dual-backend `Send + Sync` `RuntimeHandle` + structural-sharing `ReactiveStore` designed directly for shared `crates/octoii-ui` on Octara `0.0.12` (`TaskCx` / `Signal` / `StateList` / `TextBuffer`).

---

## 2. Clean Ecosystem & Layered Architecture

```text
macOS desktop / CLI ── octoii-client ── UDS ── octoii-daemon
                            │                        │
                         pack reader              octoii-runtime
                            │                        │
iOS host ── octoii-client + octoii-runtime::start     │
                            │                        │
                         octoii-core ··· Siphon schemas and execution rules

Application API: RuntimeHandle, RuntimeOp, RuntimeReply, RuntimeEvent
Execution: octoii-runtime::hosting::execute_op drives the same Node in both hosts
Durable data: TokioPackReader projects local Siphon scopes in the client
Host services: daemon scheduler, P2P transport, webhooks, observer pollers
```

### Layer Boundary Invariants
- **Siphon `v0.0.3`** owns zero product semantics (no Thread, Turn, Ask, Tool, LLM, View, or Git concepts). Consumed via Cargo `git = "ssh://git@github.com/devxiyang/siphon.git", tag = "v0.0.3"` (never vendored).
- **`octoii-ai 0.0.2`** owns LLM wire protocols, model catalogue, multimodal `InputContent`, `Usage`, `Credentials`, and provider drivers. Consumed directly from public `crates.io`.
- **`octoii-tunnel 0.0.1`** owns key-addressed QUIC multi-ALPN transport (Direct LAN / ICE / Relay) and connection-level `Authorizer` / `disconnect(peer)`. Consumed directly from public `crates.io`.
- **Octara `0.0.12`** owns Apple Metal rendering and native scrolling, capability contexts (`BuildCx`/`WriteCx`/`TaskCx`), Signals/`StateList`/`TextBuffer`, its ECS `LayoutKernel`, editor input, and the direct AppKit and UIKit hosts. `Cargo.lock` resolves 17 Octara packages from public `crates.io`. The published archives record release commit `1834cac2` in their Cargo VCS metadata. [Published crate](https://crates.io/crates/octara/0.0.12) · [Release source](https://github.com/octoii-works/octara/commit/1834cac2fe06d76be69af9eae0c2f1004308f9d0)
- **Shared UI and platform shells**. The Octara UI depends on `octoii-client` and `octoii-core` for application data. The macOS shell uses the client for the local daemon connection and LaunchAgent controls. The iOS host attaches an embedded runtime to the same handle. Each client session reads durable data through `TokioPackReader`.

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

## 7. Unified `View`, `ViewRef`, `ReactiveStore` & `RuntimeHandle` for Octara `0.0.12`

### 7.1 Unified `View` & `ViewRef`
- **6 `ViewKind`s**: `surface | file | diff | artifact | browser | terminal` with flat `ViewTarget`.
- **4 Raycast-Style `SurfaceContent` Primitives** (`detail | table | metrics | checklist`, `deny_unknown_fields`, read-only safe interactions, zero side-effecting buttons).
- **Unified `ViewRef { view_id, kind, anchor, evidence, note? }`** (freezing text snippet or screenshot `BlobCap` at submission time) + lightweight `active_view` context + Markdown view and thread links (`octoii-view://<id>` and `octoii-thread://<id>`) and two-line view cards (`:::view{id=<id>}\n:::`).

### 7.2 Client projections and live streams

`octoii-client::ReactiveStore` publishes structural-sharing catalog and thread projections. The client reads the catalog, thread metadata and state, events, views, artifact manifests, and inbox entries from local Siphon packs through `TokioPackReader`. Bound scopes advance through verified heads and key diffs. A separate runtime live subscription carries token, reasoning, tool, and terminal updates. The app uses durable event sequence and live commit watermarks to hand off provisional transcript rows when their durable events arrive.

- **History pages**. Binding a thread projects its recent events. Each page seeks backward through at most 256 causal event sequence positions and stops after 48 user turns. The same Siphon reader supplies older pages through an exclusive sequence cursor. The transcript requests them when scrolling upward near the top, or when restoring a bookmark older than the loaded page. Returning to the tail or leaving the thread can trim the in-memory projection to the latest 120 turns or 768 events, whichever limit comes first. [Reader](../crates/octoii-client/src/reader.rs) · [Projection](../crates/octoii-client/src/reactive.rs)
- **Read-side retention**. The client retains bound projections for the focused thread, running threads, and threads with a pending approval. It keeps up to 10 additional recently used idle threads on desktop and 3 on iOS. LRU eviction releases the bound snapshot and projection while preserving authenticated Siphon reference watermarks and the catalog entries for reopening threads. [Read connection](../crates/octoii-client/src/connection.rs)

### 7.3 Runtime contract and host adapters

- `octoii-client` owns `RuntimeHandle`, `RuntimeOp`, `RuntimeReply`, and `RuntimeEvent`. The handle uses one reader session to bind and refresh scopes for either backend.
- `octoii-runtime::start` installs the embedded backend for iOS and tests. Its reader shares the local execution node’s cache. `RuntimeHandle::connect_daemon` and `connect_or_spawn_daemon` connect the stock macOS and CLI shells to the resident writer.
- Both hosts call `execute_op` on the same `Node`. UDS encodes the shared operations and replies as bounded postcard frames and publishes live and scope-change events. A completed turn returns its durable sequence range, which the client resolves in its own pack reader.
- The CLI’s normal writes connect to the local daemon. Thread lists, search, view manifests, and local artifact ranges are read-only. Host operations serve explicit workspace edits, attachment staging, and bounded artifact reads through a configured hub.
- The daemon owns the local writer lock, scheduler, and background services. Disconnecting a client releases its readers and live subscriptions. The daemon continues active turns.

### 7.4 Shared `crates/octoii-ui` & Desktop / Mobile UX Model (`Octara 0.0.12`)

Shared UI depends on the platform-neutral picker and WebView APIs. The macOS entry enables and registers both native modules. Apple builds target macOS 15.4 and iOS 18.4. Octara executes the render plan on Apple through `octara-render-metal` and presents through a `CAMetalLayer`. [Octara GPU implementation](https://github.com/octoii-works/octara/tree/1834cac2fe06d76be69af9eae0c2f1004308f9d0/crates/octara-gpu)

- **Layout ownership**. Strict containment bounds independently sized controls and the settings modal. Content containment isolates independently painted content such as transcript panes, workspace views, and popovers while preserving intrinsic sizing. Sidebar rows keep their keyboard targets and mount their content near the viewport. A fixed sidebar action slot lets Octara toggle hover visibility without mounting a new action group.
- **Native host ownership**. The AppKit host owns window chrome, input, drag regions, and file drops. Octoii's host hook translates window activation and document selection into unread state and reply citations. The modifier monitor feeds the live composer action, and the notification bridge routes native notifications to threads. The Browser uses the macOS WKWebView underlay so Octara draws and hit-tests open dialogs and popovers above it. The separate evidence capture operation encodes PNG directly in AppKit.
- **Editor protocol**. Octara applies `Edit`, `Select`, and semantic `Command` events against a session and document revision. `KeyIntercept` carries product shortcuts on non-composing keys. The composer uses Kit and Markdown primitives for input and keeps Steer, Queue, and draft recall in the application.
- **Shared UI**. Uses Octara 0.0.12 and the `octoii-client` and `octoii-core` interfaces on both macOS and iOS. The dependency graph runs from `octoii-ui` through independent `octoii-ui-views` and `octoii-ui-settings` to `octoii-ui-core`.
  - `octoii-ui-core` owns state, the client projection bridge, platform interfaces, design primitives, and Markdown presentation. Markdown delegates product view rendering to the caller.
  - `octoii-ui-views` owns panel state, durable cards, and the Diff, Files, Terminal, Browser, Surface, and Artifact views. The app binds one panel state per window.
  - `octoii-ui-settings` owns settings, integrations, and automations. `octoii-ui` assembles the window, sidebar, conversation, composer, and command palette.
- **Projection bridge**. An Octara `TaskCx` watches `ReactiveStore::subscribe()`, compares `Arc::ptr_eq` on `catalog` and per-thread `Arc<ThreadProjection>`, and commits incremental mutations into Octara `StateList` and `Signal` via `WriteCx`.
- **Design Language (Octoii v1 Restraint × Codex Command-Center × v2 Multi-Device)**:
  - Defaults to the paired ChatGPT Light and Dark themes with System appearance, a translucent sidebar, contrast-derived surfaces, and `codex-theme-v1` import and export. Preserves single-edge alignment, quiet `work-line` + hairline `WorkBranch`, and strict *"a box only for what asks the person to act, and for code; nothing is said twice"* restraint.
  - **Sidebar**. Project groups and the Settled shelf distinguish working, waiting, newly completed unread, and archived threads. The waiting count and `⌘⇧A` open the next pending thread. Approval stays in the original conversation's AskDock with `Y / N / A` actions. Settings, Automations, and Daemon / Peers occupy the icon footer. Pairing and revocation use the signed roster. The undo notice lasts five seconds. Archive writes immediately and Undo restores it. Delete writes when its five-second grace period expires in the open window.
  - **Conversation**. One active transcript per window flattens assistant Markdown into virtual block rows keyed by source event and block index. Octara’s native scroll viewport and `ExtentCache` preserve the visible anchor as content streams or older pages are prepended. A thread switch replaces the transcript while preserving the surrounding controls and the previous thread’s reading position. Back to bottom resumes tail following. Selected assistant text produces a frozen `ViewRef` with an expandable excerpt. The environment toolbar changes the current worktree’s branch and opens a new draft for a different registered workspace. [Viewport](../crates/octoii-ui/src/thread/viewport.rs)
  - **Markdown cache**. The window’s `DocumentCache` has capacities of 512 parsed document entries and 1,536 highlighted code block entries on desktop and 144 document entries and 384 highlighted block entries on iOS. The native host can warm nearby code highlights and shape text in the background. [Window cache](../crates/octoii-ui/src/shell/mod.rs) · [Prefetch](../crates/octoii-ui/src/thread/viewport.rs)
  - **Composer**. A single active editor binds to the selected thread’s persisted draft. The desktop host recalls the directional caret selection in memory when an editor session remounts. During a turn, Enter steers the next model step and Cmd/Ctrl+Enter adds a durable follow-up for the next turn boundary. The queue supports edit, promote, and cancel. Stop interrupts the current turn and keeps follow-ups. The same inbox stream carries detached proposals across restart and shows them when a remote workspace has no observed path. The slash and mention menus share the composer completion surface. [Draft actions](../crates/octoii-ui-core/src/actions.rs) · [Caret recall](../crates/octoii-ui/src/composer/carets.rs)
  - **Browser-Style Tabbed Right Panel (`RightPanel`)**: dynamic multi-tab strip matching Octoii v1 (`Tabs` with icon, truncated label, close `×`, `+` menu to open `Changes` / `Files` / `Terminal` / `Browser (WKWebView)` / `Surface` / `Artifact`, `FillPanel` maximize, `HidePanel ⌘⌥B`); inside the `Changes` tab, scoped diff switcher (`Last turn | Uncommitted | Branch`), inline point-to-prompt line comments generating frozen `ViewRef`s, and `Revert / Commit` actions.
  - **Command Palette and Settings**. The palette groups commands, recent choices, and threads. It can drill down into model, approval mode, or workspace choices. Settings owns skill editing and deletion, MCP health and tool discovery, and device administration. Automations reads persisted watches across unopened threads and supports one-time, interval, local daily, and external triggers, with pause, resume, run now, and delete. The native macOS app bundle supplies background completion and approval notifications and routes notification clicks to the thread.
  - **Mobile (`apps/octoii-mobile`, `Breakpoint::Compact`)**: swipe-in Sidebar Drawer, airy Conversation with thumb-zone `AskDock`, on-demand Thread Details Popover, and full-screen Right Panel sheet with native UIKit swipe-back, `< 24 MB` `NodeCache`, offline `inbox/`, and `octoii-tunnel` `RemoteExec`.

### 7.5 Desktop UI scenarios

Eleven scenario modules use Octara Inspect with the product UI and a resident daemon over its local socket. They cover appearance, browser, composer actions, editor sessions, navigation, previews, reconnect, settings and automations, transcript history and streaming, visual capture, and workspaces. The harness drives wide and compact viewport fixtures, with mock model responses and platform modules. [Scenario harness](../apps/octoii-desktop/src/ui_tests.rs)

---

## 8. Multi-Device Sync, `octoii-tunnel 0.0.1` P2P Transport & Deployment Topologies

- **Identity Unification (Zero X.509 Certs)**: Each device's Siphon Ed25519 `SigningKey` / `DeviceId` maps 1:1 to `octoii_tunnel::Keypair` / `PeerId`. `DeviceProfile` in `Catalog` (`d/<device_id>`) advertises optional `relays` and `direct_addrs` (E2EE synced automatically across devices).
- **Single-Tunnel Multi-ALPN Mesh (`octoii-edge::tunnel` over `octoii-tunnel 0.0.1`)**:
  - **`SYNC_ALPN` (`b"octoii/sync/v1"`)**: Direct peer-to-peer Siphon sync (`SyncFrame` over `FramedStream`) over Direct LAN / ICE / Relay with zero cloud round-trip when both peers are online.
  - **`EXEC_ALPN` (`b"octoii/exec/v1"`)**: Key-addressed `RemoteExec` (`siphon-sandbox::RemoteFrame` over `FramedStream`) replacing manual TCP + X.509 mTLS certificates. One daemon tunnel serves all local workspaces registered on that host, each strictly confined by `PathPolicy` + `PlatformSandbox`.
  - **`RosterAuthorizer` & Instant Revocation**: Incoming QUIC handshakes are gated directly by Siphon's signed `DeviceRoster` (`AuthVerifier`) before reaching any protocol handler or ICE state; `LocalProfile::revoke_device` calls `tunnel.disconnect(peer_id)` to immediately sever all live `RemoteExec` and P2P sync streams.
  - **Live Path Telemetry**: `Session::watch_path()` surfaces `Direct` / `ICE` / `Relay` + RTT into the client’s `ReactiveStore` for Octara `0.0.12` UI indicators.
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
│   ├── octoii-edge           # Zero-trust SyncHub (wasm32), HubCoordinatedRefStore, RemoteExec & peer sync
│   ├── octoii-client         # Runtime contract, pack reader, projection, UDS, LaunchAgent controls
│   ├── octoii-runtime        # Execution node, sessions, profile writer, sync, embedded backend
│   ├── octoii-daemon         # Always-on resident host (On-Demand Lease Scheduler, Tunnel SYNC+EXEC,
│   │                         # local UDS binary control plane, webhooks)
│   ├── octoii-ui-core        # Shared UI state, design system, Markdown, platform interfaces
│   ├── octoii-ui-views       # Right panel and inline product views
│   ├── octoii-ui-settings    # Configuration, integrations, and automations
│   └── octoii-ui             # Window, sidebar, and conversation (Desktop + Mobile)
└── apps/
    ├── octoii-cli            # Fast pure-Rust CLI (TokioPackReader direct-read + local daemon UDS)
    ├── octoii-desktop        # (O3) macOS Octara 0.0.12 thin GPU shell over resident octoii-daemon
    └── octoii-mobile         # (O4) iOS Octara 0.0.12 thin GPU shell embedding octoii-runtime in-process
```

### Rollout Milestones
- **O1–O2 (Completed — v2.0–v2.2 Core Kernel + MCP + `octoii-tunnel 0.0.1`)**:
  - Siphon `v0.0.3` + `octoii-ai 0.0.2` (all 10 built-in drivers + env fallback) + `octoii-script` + `octoii-shell` + permissions/compaction/extensions + `octoii-runtime` split + MCP persistent stdio/HTTP clients + `octoii-tunnel 0.0.1` zero-cert P2P sync & `RemoteExec`.
  - 5-Pillar Clean Architecture Pass: true self-contained extensions, dedicated `script/<outer_call_id>` batch-exact checkpoints, `Send + Sync` `RuntimeHandle`, O(1) structural-sharing `ReactiveStore`, and on-demand `octoii-daemon` scheduler.
- **O3 (Resident Desktop Daemon + Shared `octoii-ui` + `octoii-desktop`, macOS Octara `0.0.12`)**:
  - Serve bounded binary control frames at `daemon.sock`. Share the runtime contract, LaunchAgent controls, and direct-read client between the GUI and CLI.
  - Build shared `crates/octoii-ui` and thin macOS `apps/octoii-desktop` on Octara `0.0.12` with a three-pane desktop layout, compact layout, `⌘K` launcher, Unified View Stage with `WKWebView`, and Settings. The scenario harness uses `1280×800` and `390×844` viewport fixtures.
- **O4 (`octoii-mobile`, iOS Octara `0.0.12` + `octoii-tunnel` + `siphon-fs`)**:
  - Package `apps/octoii-mobile` (UIKit Scene + XcodeGen/Swift entry bundle) over shared `crates/octoii-ui` and in-process `octoii-runtime` (`< 24 MB` cache, GCS search, lazy `BlobCap`, thumb `ViewRef` & approvals, `octoii-tunnel` `RemoteExec` to Mac/VPS) plus optional `< 100 ms` `siphon-fs` workspace sync.
