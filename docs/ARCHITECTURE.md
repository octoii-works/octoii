# Octoii v2 Architecture (0→1 on Siphon + Octara)

> **Status**: Initial 0→1 Architecture Specification  
> **Foundation**: Built cleanly on **Siphon `0.0.1`** (`devxiyang/siphon`) and **Octara `0.0.1`** (`devxiyang/octara`), Rust Edition `2024` / `rust-version = "1.100"`, with zero backwards-compatibility constraints.

---

## 1. Product Vision & Paradigm Shift

Octoii is a **Raycast-feel, native, ultra-fast, persistent, multi-device personal AI Agent** designed for macOS, iOS, and always-on headless execution nodes (Linux VPS / optional Cloudflare Durable Objects).

### From Client–Server Monolith to Local-First Peer Architecture

| Dimension | Legacy v1 Mindset | Octoii v2 (0→1 on Siphon + Octara) |
|---|---|---|
| **UI ↔ Core Boundary** | Web/Electron ──HTTP/SSE──▶ `octoii-node` daemon | **Single native Rust binary** (`octoii-core` + `siphon-db` + `Octara` in-process, zero HTTP/JSON glue) |
| **Offline & Mobile UX** | Dependent on live server connection | **Offline-first peer**: read threads, search via GCS/Trigram, inspect cached Views, queue prompts/approvals offline, sync in 1 RTT |
| **Multi-Machine Sync** | Ad-hoc cloud sync/tunnel API | **Native Siphon E2EE Sync** (Negentropy + 1-RTT Push-Delta + Snap Sync over Cloudflare DO/R2 or iroh P2P) |
| **Cross-Device Handoff** | Single-node bound execution | **Per-Thread Lease/Epoch fencing** + `EffectOutcome::Interrupted` (close MacBook → VPS/DO resumes cleanly with zero split-brain) |
| **UI Reactivity** | Polling + SSE state reconciliation | **`siphon-db::watch_range` → Octara Signals** (120Hz zero-copy reactive updates) |
| **Workspace Complexity** | 22 product crates + 12 vendored kernel crates + Web/Electron | **4 core crates + 3 thin native apps** |

---

## 2. Clean Three-Layer Ecosystem Boundaries

```text
┌─────────────────────────────────────────────────────────────────────────┐
│                       Octoii (Product Layer)                            │
│  Catalog/Thread/Memory Schemas · AgentMachine · Tools · View/ViewRef ·  │
│  Multi-Device Capability Routing · Octara App Screens                   │
├─────────────────────────────────┬───────────────────────────────────────┤
│          Octara (UI)            │           Siphon (Substrate)          │
│ Pure Rust 120Hz wgpu · Signals  │ siphon-store (E2EE/Pack/Sync/Auth)    │
│ macOS AppKit · iOS UIKit · IME  │ siphon-db (Prolly/Blob/Merge/Indexes) │
│ Zero Electron / Zero DOM        │ siphon-durable (Lease/Signal/Effect)  │
│                                 │ siphon-sandbox (Stateless Executor)   │
└─────────────────────────────────┴───────────────────────────────────────┘
```

- **Siphon `0.0.1`** owns zero product semantics (no Thread, Turn, Ask, Tool, LLM, View, or Git concepts). Consumed as a standard Cargo dependency pinned to `tag = "v0.0.1"` from `ssh://git@github.com/devxiyang/siphon.git` (never vendored into `octoii-next`; use uncommitted local `.cargo/config.toml` `[patch]` when co-developing).
- **Octara `0.0.1`** owns rendering, Signals, layout, input/IME, and native OS chrome. Consumed directly from public **`crates.io`** (`octara = "0.0.1"`, `octara-kit = "0.0.1"`, `octara-host-native = "0.0.1"`, `octara-inspect = "0.0.1"`).
- **Octoii** owns strictly product domain logic and never duplicates storage, sync, encryption, or scheduling primitives.

---

## 3. Data Model — Pure Siphon `Scope` Mapping

Octoii's entire persistent state maps cleanly onto **3 domain-level Siphon `Scope` types** (plus optional companion `siphon-fs` workspace scopes):

### 3.1 `Catalog` Scope (1 per user, Negentropy 1-RTT reconciled)
- `t/<thread_id>` → `ThreadSummary { title, pinned, archived, status, workspace_id?, active_view_id?, updated_hlc }`
- `w/<workspace_id>` → `WorkspaceSpec { name, root_path, host_device_id, sync_scope_id? }`
- `d/<device_id>` → `DeviceProfile { name, os, capabilities: [Sandbox | Browser | AlwaysOn | Mobile], last_seen_hlc }`
- `cfg/providers/<id>`, `cfg/mcp/<id>`, `cfg/prefs` → user configuration (synced E2EE)
- `secret/<key_id>` → **E2EE Secrets Vault** (API keys, tokens, MCP credentials automatically encrypted and synced across authorized Mac / iPhone / VPS devices; zero manual `.env` juggling)

**MergePolicy**: `LwwHlc` per key (non-overlapping updates auto-merge cleanly).

### 3.2 `Thread` Scope (1 independent Merkle root per Thread)
Each Thread is an isolated Siphon `Scope`—zero cross-thread write contention, per-thread selective sharing via Siphon `ScopeKey`, and lazy/partial sync on iOS.

| Key Prefix | Contents | `MergePolicy` |
|---|---|---|
| `meta/` | Thread config (`model`, `workspace_id`, `parent_thread_id`, `audience`, `title`, `pinned`) | `LwwHlc` |
| `e/<seq:u64_be>` | **Unified Causal Event Log**: `UserMessage`, `AssistantTurn`, `ToolCall`, `ToolResult`, `ViewUpdated`, `ApprovalRequested`, `ApprovalResolved`, `InterruptNotice`, `CompactionCheckpoint` | `FencedOnly` (strict single-writer Lease/Epoch) |
| `inbox/<hlc>_<device>` | **Lock-Free User Dropbox**: prompts, steers, stop requests, approvals queued by *any* authorized device (e.g., offline iPhone) without stealing the execution Lease | Auto-merge (non-conflicting unique keys; Lease holder drains into `e/`) |
| `v/<view_id>` | **Durable Unified `View` Records** (`surface`, `file`, `diff`, `artifact`, `browser`, `terminal` metadata + `surface` content; heavy screenshots/HTML/PDFs referenced via `BlobCap`) | `FencedOnly` |
| `a/<artifact_id>` | **Artifact Manifests** pointing to FastCDC deduplicated `BlobCap` files | `FencedOnly` |
| `m/<key>` | Thread working memory / checklists / scratchpad | `FencedOnly` |
| `\x00siphon/...` | Siphon's own durable `Signal` / `Alarm` / `Effect` outbox (committed in the exact same atomic Root CAS as `e/` and `v/`) | `FencedOnly` |

> **Why `inbox/` matters**: When your VPS holds the execution Lease running Turn 5 and you tap "Approve" or send a steering message from your iPhone, the iPhone writes to `inbox/<hlc>_<device>` (zero Lease contention, works completely offline). Siphon merges it cleanly and delivers a `Signal` to the Lease holder within `< 50 ms` on reconnect.

### 3.3 `Memory` Scope (Long-Term Personal Knowledge, Rules & Skills)
- `mem/<id>` → durable user preferences, facts, learned project conventions, reusable skills.
- Indexed locally via Siphon `DerivedIndex`:
  - `TrigramIndex` for `< 3 ms` substring/keyword retrieval;
  - Optional local Vector `DerivedIndex` for semantic recall (never bloats sync bandwidth);
  - BIP-158 `GcsFilterIndex` for zero-knowledge mobile light search.

### 3.4 Optional `Workspace` Scope (`siphon-fs` Companion)
- When enabled on a coding workspace, `siphon-fs` synchronizes the clean working tree (respecting `.gitignore`/`.siphonignore`, excluding `target/`/`node_modules/`, decoupling `.git/`, using `FSEvents` + local `StatCache` + atomic temp `rename` + 3-way code line merge) across Mac ↔ VPS at `< 100 ms`.

---

## 4. Execution Kernel — `AgentMachine` (`siphon_durable::DurableHandler`)

Octoii's execution engine is a single, explicit, deterministic **`AgentMachine`** implementing `siphon_durable::DurableHandler`. There is no replay coroutine stack, no fake VFS process table, and no custom scheduler.

### 4.1 Four Atomic State Transitions (`handle(tx, event) -> Vec<Directive>`)
1. **User Input / Steer / Approval (`Signal` or `inbox/` drain)**:
   - Atomically moves pending `inbox/` items into `e/<seq>` (including `ViewRef` attachments and lightweight `active_view` context), transitions thread state to `Running`, and emits `Directive::ScheduleEffect { kind: "llm.turn", ... }`.
2. **`EffectFinished("llm.turn")`**:
   - `Completed`: appends `AssistantTurn` + `ToolCall`s to `e/`, emits parallel `Directive::ScheduleEffect { kind: "tool.<name>", ... }` for each tool call (or transitions to `Idle` if no tools were called).
   - `Interrupted { started_epoch }`: records explicit `InterruptNotice` so the user/model knows the prior node died or lost its Lease mid-generation; never silently corrupts history.
3. **`EffectFinished("tool.*")`**:
   - Atomically commits `ToolResult`, any created/updated `View` (`v/<view_id>`), and any `Artifact` (`a/<artifact_id>`) in the **same `ScopeTx` Root CAS**.
   - On `Interrupted { started_epoch }`: surfaces an explicit interrupted tool result to the model (zero blind replay of side effects like `shell`, `write`, or HTTP mutations).
   - Once all tools in the batch settle: either schedules the next `"llm.turn"`, enters approval wait, or enters durable dormancy via `Directive::SetAlarm` / external `Signal` wait (`watch`) with **0 CPU and 0 RAM**.
4. **`Alarm` / External `Signal` (Timers, GitHub PR Checks, Webhooks, Child Threads)**:
   - Wakes the Thread in `O(1)` time—hours or days later, on whichever authorized device acquires the Lease—appends the wakeup event to `e/`, and resumes `"llm.turn"`.

### 4.2 Dual-Channel Separation: Ephemeral Live Streams vs. Durable Checkpoints
**Hard performance rule**: Never commit individual LLM tokens or raw PTY bytes into the Prolly Tree.
- **Ephemeral Live Channel**:
  - Locally: lock-free in-process broadcast directly feeding Octara Signals at 120Hz.
  - Remotely: transient WebSocket frames through Cloudflare DO or direct iroh QUIC datagrams/streams (best-effort, non-persistent).
- **Durable Siphon Checkpoints**:
  - Committed atomically at semantic boundaries (Turn start, Tool batch dispatch, Tool result + View update, Turn completion, and optional coarse 3–5s recovery checkpoints during long generations).

### 4.3 Subagents & Child Threads
- Spawning a child/delegated Thread creates a new `Thread` Scope linked via `meta/parent_thread_id`.
- Completion or inter-thread messaging uses Siphon's native cross-scope `Directive::SendSignal { target, topic, payload }`—zero custom parent–child IPC glue.

---

## 5. Multi-Device Capability Routing & Deployment Topologies

### 5.1 Device-Aware `Effect` Routing
Every `Effect` carries an explicit routing target (`DeviceSelector`):
- `Local` — execute on the device currently holding the Thread Lease.
- `WorkspaceHost(workspace_id)` — route `read`/`write`/`edit`/`glob`/`grep`/`shell`/`terminal` via `siphon-sandbox`'s stateless `Executor` (`LocalExec` or `RemoteExec` over iroh QUIC / DO relay) to the machine holding the workspace files.
- `Capability(Browser | LinuxSandbox | Gpu)` — dispatch to any online authorized device advertising that capability in `Catalog/d/`.
- `CloudEdge` — eligible for 24×7 execution on an authorized Cloudflare Durable Object (e.g., pure LLM calls, `web_fetch`, `watch` timers/webhooks when MacBook is asleep).

### 5.2 Reference Multi-Device Topology
```text
  [iPhone: octoii-mobile]        [Mac: octoii-desktop]        [VPS: octoii-daemon]
   Octara UI + Siphon             Octara UI + Siphon           Headless Siphon
   (<24MB cache, GCS,             (Full PackStore + mmap,      (Always-on Lease taker,
    lazy BlobCap, offline)         LocalExec, Browser)          Linux Landlock RemoteExec)
            │                              │                              │
            └──────────────┬───────────────┴──────────────┬───────────────┘
                           │  iroh P2P (direct LAN/WAN)   │
                           ▼                              ▼
              [Cloudflare Edge (Mode A: Zero-Trust Sync Hub)]
               Durable Object (AuthVerifier + CAS + WS Hibernation)
               R2 Bucket (Zero-Egress Encrypted wire_chunk store)
               *(Optional Mode B DO for explicitly delegated 24×7 Scopes)*
```

---

## 6. Refined Tool Surface (Zero-Bloat, Validated Design)

Carrying forward the validated T1–T6 tool discipline cleanly from day one:

| Exposure | Tools | Core Contract |
|---|---|---|
| **`Both`** (Direct + `execute` script, 10 tools) | `read`, `write`, `edit`, `glob`, `grep`, `shell` | Backed by `siphon-sandbox::Executor` (`PathPolicy`, zero TOCTOU). `read` natively supports text, images, and paginated PDF. `shell` smoothly transitions timed-out commands into continuable background handles with verified process-group reaping. |
| | `artifact` | Creates/updates immutable `BlobCap` bundles from inline UTF-8 `files` and/or workspace binary `local_files` (PNG/PDF/ZIP/HTML+assets). Modifying/deleting source files never invalidates published artifacts. |
| | `view` | Manages unified `View`s (`present` / `update` / `show` / `list` / `close`). Read-only effect (`PathPolicy` verified on `show(file)`), never triggers intrusive write-approval popups. |
| | `web_fetch` | Read-only HTTP(S) fetch with DNS-level SSRF protection (blocks loopback/private/link-local), bounded streaming reads, and HTML→Markdown conversion. |
| | `watch` | Generic durable waits (`github_pr` / `timer` / `webhook` / `cancel`) backed directly by Siphon `Alarm` + external `Signal` observers. |
| **`Direct`** (3 tools) | `execute`, `question`, `delegate` | `execute` uses compact deduplicated `$defs` TypeScript type aliases and a deterministic synchronous `search(query, limit?)` over budgeted MCP catalogs (~8 KB prompt budget). |
| **`Script`** (3 + MCP) | `tools.browser`, `tools.terminal`, `tools.thread`, `tools.mcp.*` | `browser.open` accepts either `url` or `artifact` (no separate `preview`); `tools.thread` unifies `read` and `send`; no model-facing `tools.git` (normal git runs via `shell`). |

- **Strict Read-Only Explorer Boundary**: Subagents with `Audience::Explorer` retain zero-bypass read-only admission (cannot invoke mutating tools or escape `PathPolicy`).

---

## 7. Unified `View` & `ViewRef` System

All human–agent shared inspection objects live under a single durable `View` contract (`v/<view_id>`), rendered natively by Octara:

### 7.1 Six Unified `View` Kinds & Flat `ViewTarget`
| `kind` | Payload / Source | Native Octara Rendering |
|---|---|---|
| `surface` | Strongly-typed declarative UI stored in Thread KV (in-place `update`) | Pure Rust Octara 120Hz native components |
| `file` | Flat `ViewTarget::File { path, start_line?, end_line? }` | Octara native read-only code/Markdown/image/PDF viewer |
| `diff` | Flat `ViewTarget::Diff { old?, new?, path? }` | Octara native unified/split Diff viewer |
| `artifact` | FastCDC `BlobCap` bundle (`artifact_id`) | Isolated native `WKWebView` preview or download card |
| `browser` | Live remote/local browser page (`page`) | Native browser view / live frame stream |
| `terminal` | Persistent PTY session (`terminal`) | Octara `wgpu` terminal grid |

### 7.2 Four Raycast-Style `SurfaceContent` Primitives
Strictly typed (`#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]`), zero arbitrary CSS/Flexbox JSON, zero side-effecting buttons (safe to inspect historically on any device):
1. **`detail`**: `{ summary?, markdown, metadata: Vec<MetadataItem> }`
2. **`table`**: `{ columns, rows, caption? }`
3. **`metrics`**: `{ items: Vec<MetricItem> }`
4. **`checklist`**: `{ items: Vec<ChecklistItem { id, label, status: pass|fail|skipped|pending, scope?, detail?, target? }> }`

Every item supports a stable `id`, optional read-only jump `target: Option<ViewTarget>`, and one-click reference into the Composer as a `ViewRef`.

### 7.3 Unified `ViewRef`, Active View Context & Focus Etiquette
- **`ViewRef { view_id, kind, anchor, evidence, note? }`**: Replaces all ad-hoc selection/element/terminal feedback payloads. `evidence` freezes the quoted snippet or screenshot `BlobCap` at submission time so historical references never drift.
- **Lightweight `active_view`**: Attached only when the user submits a message (zero continuous scroll telemetry), giving the agent deterministic awareness of what the user is looking at.
- **Card Grammar**: Unified `:view{id=<view_id>}` (inline) and `::view{id=<view_id>}` (block card); `:thread{id=<thread_id>}` for cross-thread references.
- **Focus Etiquette**: Background threads never steal window focus; desktop and iOS maintain independent local viewport focus.

---

## 8. Octara Native Client Architecture (macOS & iOS)

- **Direct Reactive Binding**:
  - `siphon-db::watch_range` feeds typed `KeyDiff` deltas directly into Octara Signals in-process.
  - `Catalog` + local `FlatStateIndex` / `TrigramIndex` power instant `⌘K` global search (`< 3 ms`) and zero-flicker thread switching.
- **Performance & Footprint Budgets**:
  - Desktop cold start to interactive first frame: **`< 100 ms`**
  - UI frame budget: **`120Hz` (`<= 8.33 ms/frame`)**
  - Global `⌘K` search across 100k items: **`< 3 ms`**
  - iOS idle/active RAM budget: **`< 24 MB`** (bounded S3-FIFO node cache + lazy `BlobCap` download + BIP-158 `GcsFilterIndex`)
- **Layouts**:
  - **macOS (`octoii-desktop`)**: Raycast-feel 3-pane layout—Left sidebar + global Quick Launcher (`⌘K`), Center quiet conversation timeline + Composer with `ViewRef` chips, Right unified View Stage (`⌘1..9` switching, `Esc` dismiss; `WKWebView` isolated strictly to `artifact`/`browser`).
  - **iOS (`octoii-mobile`)**: Instant local-cache first frame, narrow-screen native `surface` and View cards, tap-to-expand full-screen View sheet, one-handed thumb Composer with `ViewRef` quoting and one-tap approvals.

---

## 9. Clean Workspace Blueprint & Roadmap

```text
octoii-next/
├── Cargo.toml
├── AGENTS.md
├── docs/
│   ├── ARCHITECTURE.md
│   └── IMPLEMENTATION_SPEC.md    # Written once Siphon v1 public Rust API stabilizes
├── crates/
│   ├── octoii-core               # Scope schemas, AgentMachine (DurableHandler), LLM providers,
│   │                             # View/ViewRef/Surface models, Capability router, Prompt builder
│   ├── octoii-tools              # Coding (siphon-sandbox), web_fetch, browser, watch, mcp, artifact, execute
│   ├── octoii-edge               # Cloudflare Workers/DO/R2 + iroh P2P sync & RemoteExec bridge
│   └── octoii-daemon             # Headless always-on worker & RemoteExec host (Linux VPS / macOS)
└── apps/
    ├── octoii-desktop            # macOS (and Linux/Windows) native Octara GPU app
    ├── octoii-mobile             # iOS (and Android) native Octara GPU app
    └── octoii-cli                # Ultra-fast terminal CLI/TUI over local Siphon PackStore
```

### Phased Rollout (O1–O4)
- **O1 — Core Kernel & Full-Stack DST**: Align `docs/IMPLEMENTATION_SPEC.md` against **Siphon `0.0.1`**, implement `octoii-core` (Scope schemas, `AgentMachine`, dual-channel streaming, `View`/`ViewRef`, LLM provider trait), and verify multi-device handoff (Mac crash + iPhone offline steer + VPS Lease takeover + `Interrupted` recovery) inside Siphon's `SimCluster`.
- **O2 — Tools, Daemon, Edge Sync & CLI**: Implement `octoii-tools`, `octoii-daemon`, `octoii-edge` (Cloudflare DO/R2 Mode A sync hub + iroh P2P + `RemoteExec`), and `octoii-cli` for daily dogfooding across Mac ↔ Linux VPS.
- **O3 — `octoii-desktop` (macOS Octara `0.0.1` Native App)**: Bind `siphon-db::watch_range` directly to Octara `0.0.1` (`octara`, `octara-kit`, `octara-host-native`, `octara-inspect`) Signals, ship the Raycast-feel 3-pane desktop app + unified View Stage + `⌘K` launcher.
- **O4 — `octoii-mobile` (iOS Octara `0.0.1` Native App) & `siphon-fs`**: Ship the offline-capable iPhone client (`< 24 MB` RAM, GCS light search, lazy `BlobCap`, thumb `ViewRef` & approvals) and optional `< 100 ms` multi-machine workspace sync.
