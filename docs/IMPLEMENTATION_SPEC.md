# Octoii v2 — Implementation Specification (Non-Octara Complete Stack)

> **Foundations**:
> - `siphon-*`: `git = "ssh://git@github.com/devxiyang/siphon.git", tag = "v0.0.3"`
> - `octoii-ai`: `"0.0.2"` (`crates.io`)
> - `quickjs-ng`: `v0.18.0` (embedded C11 inside `crates/octoii-script` only)
> - `octara`: `"0.0.1"` (`crates.io`, deferred to O3–O4 desktop/mobile apps)

---

## 0. Target Workspace Layout (Non-Octara Complete Stack)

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
│   ├── octoii-core/       # Scope schemas, AgentMachine, octoii-ai 0.0.2, Permissions/Grants/Review,
│   │                      # Window/Compaction, View/ViewRef, Extension/Registrar, Routing, DST
│   ├── octoii-ext-std/    # Standard cross-platform extensions (base, memory, skills, coding/PDF,
│   │                      # artifact, view, web_fetch, web_search, watch, thread, delegate,
│   │                      # question, terminals w/ split PTY streaming, mcp, git context/diff/worktree)
│   ├── octoii-ext-host/   # Optional desktop/host extensions (browser and native host drivers)
│   ├── octoii-edge/       # Zero-trust SyncHubHandler (wasm32), HubCoordinatedRefStore, transports, mTLS RemoteExec
│   ├── octoii-runtime/    # All-platform embeddable local node (TokioPackStore/Reader, shared NodeCache,
│   │                      # Profile, DeviceRoster, Sync, ThreadSession, ReactiveStore)
│   └── octoii-daemon/     # Thin headless always-on host (Lease loop, RemoteExecServer, WebhookService, pollers)
└── apps/
    └── octoii-cli/        # Fast CLI over octoii-runtime (read-only concurrent with running daemon!)
```

### Mandatory Engineering Rules
1. Follow `AGENTS.md` strictly: Clean Code, zero boolean flag parameters, KISS/YAGNI, zero legacy shims, inline `#[cfg(test)] mod tests`.
2. **Pin all 5 Siphon crates to `tag = "v0.0.3"`** — never vendor Siphon. Use Siphon `v0.0.3`'s real APIs:
   - `ScopeReader::new(access, refs, auth, config, cache: Arc<NodeCache>)` + `Scope::new(reader, signer, pool)`
   - `Scope::begin_non_fenced()` & `Scope::commit_non_fenced(...)` for offline `inbox/` writes on foreign-leased scopes
   - `TokioPackStore::open` (writer) & `TokioPackReader::open` + `refresh()` (concurrent readers; I/O offloaded to Tokio blocking pool)
   - `DurableEngine::run()` native concurrent effects, instant cancellation, and release-before-`LeaseLost` (no `Spawner`)
   - `PtyProcess::into_parts() -> (PtyReader, PtyControl)` with `PtyReader::read_timeout` for live streaming PTYs
   - `ChunkCap` by reference / explicit clone; keys auto-zeroized on drop
3. **Use `octoii-ai = "0.0.2"`** for all model calls, multimodal `InputContent`, `FileRef`, `Usage`, `catalogue::Model`, `Credentials`, and `Transport`. Delete hand-rolled `openai.rs`, `anthropic.rs`, and `sse.rs`.
4. **Zero warnings**: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, and `octoii-edge` `wasm32` check must pass cleanly.

---

## 1. `crates/octoii-script` (QuickJS-NG `v0.18.0` Deterministic Engine)

- Build **`quickjs-ng v0.18.0`** C11 sources (`dtoa.c`, `libregexp.c`, `libunicode.c`, `quickjs.c` + minimal `src/engine.c` wrapper) via `cc` in `build.rs` (zero external system C deps; builds cleanly on macOS, iOS, Linux, Windows).
- Public Rust API:
  - `Limits { memory_max: usize (64 MiB default), steps_max: u64 (1_000_000 default) }`
  - `Search` trait: synchronous `search(&self, query: &str, limit: usize) -> String` (query up to 1024 UTF-8 bytes, limit default 5, clamped `1..=20`)
  - `Host<'a> { namespace: &'a str, functions: &'a [&'a str], limits: Limits, seed: u64, search: Option<&'a dyn Search> }`
  - `Progress { Waiting(Vec<Call>), Returned(Option<String>), Threw(Thrown), OutOfSteps }`
  - `Script::start(source, host, time_ms)` + `Script::settle(settlements, time_ms)` — deterministic across restarts when replayed with identical `source`, `seed`, `search` data, and `(time_ms, settlement)` history.
  - Exposes `tools.*` async bindings, `search(query, limit?)`, `text(value)`, `image(block)`, and `console.log`.
- Tests: loops, `Promise.all`, deterministic `Math.random()` & `Date.now()` replay across engine restarts, `search()` binding, `OutOfSteps` & memory limit enforcement, error stack formatting.

---

## 2. `crates/octoii-shell` (Shell AST Permission Parser)

- Pure-Rust shell command line parser (`Line::read(line: &str) -> Result<ParsedLine>`) handling pipelines, `&&`/`||`/`;`, subshells, env prefixes, quoting, and redirections.
- Extracts:
  - `commands: Vec<String>` (normalized command invocations)
  - `patterns: Vec<String>` (canonical grant patterns such as `git push *`, `cargo test *`)
  - `is_read_only: bool` (conservative static classification: only provably read-only commands without output redirections classify as read-only; unknown/unparseable syntax never bypasses approval!)
- Tests: compound lines, pipes, redirections (`>`/`>>`), command substitution `$()`, env vars, quoting, grant pattern matching.

---

## 3. `crates/octoii-core` (Upgraded Product Kernel)

### 3.1 `octoii-ai 0.0.2` Model Layer (`llm.rs`)
- Replace hand-rolled `openai.rs`, `anthropic.rs`, `sse.rs` with a clean adapter over **`octoii-ai = "0.0.2"`**:
  - Maps `ThreadEvent`s + `ViewRef` evidence (`BlobCap` → `FileRef` / `InputContent::Image` / text) into `octoii_ai::vocabulary::Request`.
  - Streams `octoii_ai` deltas directly into `LiveEventBus` (`TokenDelta`, `ReasoningDelta`) and returns `AssistantTurn { text, reasoning, tool_calls, usage: octoii_ai::vocabulary::Usage }`.
  - Exposes `ModelCatalogue` (`octoii_ai::catalogue::Model` with `context_length`, `Features`, `InputLimits`) and `Credentials` / `Transport` injection (with deterministic `MockTransport` / `MockLlmProvider` for unit tests and DST).

### 3.2 Effect-Based Permission, Grants & Second-Model Review Engine (`permissions.rs`)
- `Mode`: `Default | Auto | FullAccess` (stored in `ThreadMeta`).
- `Effect`: `Reads | Browses | Calls | Delegates | External | Edits(Vec<PathBuf>) | Runs { line: String, cwd: Option<PathBuf> } | Acts { tool: String }`.
- `Writes`: `Workspace | Anywhere`.
- `Verdict`: `Go(Writes) | Ask | Review`.
- `Grants { commands: Vec<String>, paths: Vec<String>, tools: Vec<String> }` persisted per project in `Catalog` (`grant/<project_id>`), with `patterns_of(&Effect)` and `Grants::cover(&Effect)` (using `octoii-shell::Line::read` + `globset`).
- `Mode::Auto` routes `Verdict::Review` to a dedicated `"llm.review"` `DurableEngine` effect judged by a reviewer model before executing the tool!

### 3.3 Zero-Copy Window & Automatic Context Compaction (`compaction.rs`)
- Constants: `RESERVE_TOKENS = 16 * 1024`, `KEPT_TOKENS = 20_000`.
- `tokens(window)` uses last assistant reply's real `Usage` + `bytes / 4` estimation for trailing events.
- `is_full(window, model.context_length)` triggers an atomic `"llm.compact"` effect (also triggered on provider context-overflow error).
- `cut(window) -> Option<Cut>` cuts strictly before `UserMessage` or `AssistantTurn` boundaries, never splitting a `ToolCall` from its `ToolResult`, keeping the initiating `UserMessage`, and appending a `CompactionRecap` event that advances `state.active_window_start` without mutating or copying historical `e/<seq>` entries.

### 3.4 `Extension` & `Registrar` Contracts (`extension.rs`)
- `Extension` trait (`name`, `title`, `description`, `build(self: Box<Self>, registrar: &mut Registrar)`).
- `Registrar` registers:
  - Tools (`Tool` trait declaring `Effect`, `Exposure`, `Audience`, JSON Schema, `exec`)
  - Context Tellers (`Teller` producing ordered prompt sections per turn)
  - Providers (`octoii_ai::models::Provider`)
  - `WorkspacePreparer` (e.g., git worktree preparation on Thread start)
  - `on_thread_deleted` cleanup callbacks.

### 3.5 Offline `inbox/` via Siphon `v0.0.3` `commit_non_fenced`
- Offline/non-lease-holder peers write `inbox/<hlc>_<device>` via **`Scope::begin_non_fenced()` + `Scope::commit_non_fenced()`** even when their cached head already holds another device's active Lease!
- Assert in `sim.rs` DST that:
  1. An offline iPhone that ALREADY synced Mac's active Lease head can still publish an `inbox/` message/approval offline;
  2. Trying to mutate `e/` or `state` via `commit_non_fenced` is strictly rejected by Siphon `v0.0.3`;
  3. On reconnect, VPS (or Mac) merges the offline `inbox/` cleanly without losing or disturbing its active Lease epoch, and all 3 devices converge byte-for-byte!

---

## 4. `crates/octoii-ext-std` & `crates/octoii-ext-host`

Compose standard and host capabilities through `Extension`-based packages:
- **`octoii-ext-std`** (cross-platform, iOS-safe):
  - `BaseExtension` (environment & instructions teller)
  - `MemoryExtension` (`Memory` Scope read/write + `TrigramIndex` recall teller)
  - `SkillsExtension` (reusable skill discovery & teller)
  - `CodingExtension` (`read` text/image/PDF via `lopdf`, `write`, `edit`, `glob`, `grep`, `shell` with separate stdout/stderr capture & timeout→continuable background handle)
  - `ExecuteExtension` (deterministic QuickJS-NG `v0.18.0` via `octoii-script`, persisting `ScriptState { began_ms, settled }` in Thread state for deterministic replay across approvals/crashes + synchronous `search(query, limit?)` over budgeted MCP catalog)
  - `ArtifactExtension` (`files` + `local_files` → FastCDC `BlobCap`, returns `view_id`)
  - `ViewExtension` (`present`/`update`/`show`/`list`/`close`, 4 `SurfaceContent` primitives)
  - `WebFetchExtension` (DNS-level SSRF + redirect checks + HTML→Markdown) & `WebSearchExtension` (pluggable search provider trait)
  - `WatchExtension` (`github_pr`, `timer` on Siphon `Alarm`, `webhook`, `cancel`)
  - `ThreadExtension` (`read | send`), `DelegateExtension`, `QuestionExtension`
  - `TerminalExtension` — **upgraded to Siphon `v0.0.3` `PtyProcess::into_parts() -> (PtyReader, PtyControl)`**: dedicated reader pump calls `PtyReader::read_timeout` and streams **`LiveEvent::TerminalChunk`** into `LiveEventBus` while `PtyControl` handles `write`, `resize`, `try_wait`, and `terminate` concurrently with zero blocking/deadlock on macOS!
  - `McpExtension` (budgeted catalog + stdio/HTTP JSON-RPC client)
  - `GitExtension` (repo context teller, worktree `WorkspacePreparer`, `diff` View reader — no model-facing `tools.git`)
- **`octoii-ext-host`** (optional heavy desktop/VPS extensions, excluded from iOS):
  - `BrowserExtension` (`BrowserDriver` trait + `open(url | artifact)` returning `view_id` + sandboxed HTML/CDP driver)

---

## 5. `crates/octoii-runtime`, `crates/octoii-daemon`, `crates/octoii-edge`, & `apps/octoii-cli`

- **`octoii-runtime`** (split cleanly out of `octoii-daemon`; all-platform embeddable for macOS/iOS Octara, CLI, and daemon):
  - `LocalProfile` backed by **`TokioPackStore`** (writer) and **`TokioPackReader`** (concurrent read-only handles!) + shared **`Arc<NodeCache>`** across `Catalog`, `Memory`, and all open `Thread` `ScopeReader`s.
  - `DeviceRoster` enrollment/revocation (`PersonalMembership`), `Sync` coordinator + lazy `BlobCap` reads, `ThreadSession` driving `DurableEngine::run()` with concurrent effects and instant stop/cancel.
  - **`ReactiveStore`** (`CatalogProjection` + `ThreadProjection`): merges durable `siphon-db::KeyDiff` + ephemeral `LiveEventBus` (`TokenDelta`, `ReasoningDelta`, `ToolProgress`, `TerminalChunk`, `ViewTouched`) + local viewport focus etiquette into a single UI-ready subscription stream for Octara Signals and CLI.
- **`octoii-daemon`** (thin always-on headless host depending on `octoii-runtime` + `octoii-ext-host`):
  - Multi-thread Lease scheduler loop using `HubCoordinatedRefStore`
  - `RemoteExecServer` (mTLS over `octoii-edge`)
  - `WebhookService` + background `watch` pollers (`github_pr`)
- **`octoii-edge`**:
  - Upgrade to Siphon `v0.0.3` (`ScopeReader`, `ParentCommit`, `ChunkCap` refs) while keeping `SyncHubHandler` `wasm32`-clean!
- **`apps/octoii-cli`**:
  - Built on `octoii-runtime`; read commands (`threads`, `views`, `search`, `devices`) open **`TokioPackReader`** so CLI works seamlessly **concurrently while `octoii-daemon` holds the writer lock on the same local profile**!

---

### Implemented runtime boundaries

- Public runtime APIs use `OpenThread`, `ThreadSession`, and `TurnOutcome`: `Node::open_thread`, `Node::thread_session`, and `Node::submit`. `AgentMachine` remains the deterministic, zero-I/O Thread state machine. Permission classification is lexical; the executor's FD-bound `PathPolicy` enforces actual filesystem access.
- Cross-Thread relay envelopes travel through the ordinary non-fenced inbox and retain the original Siphon `SignalId`. The lease holder calls Siphon's `enqueue_signal` before deleting the envelope. Siphon receipts cover retries after a sender or receiver crash; Octoii adds no duplicate receipt store.
- Each Thread has its own live bus. Stream generations and commit watermarks reconcile tokens with committed replies and cancellation, while device-local focus stays outside replicated state.
- Siphon's 64 KiB Prolly-node boundary also bounds durable control records. Tool results above 16 KiB become complete FastCDC artifact resources; control payloads stay below 48 KiB. Execute uses a frozen BlobCap catalogue snapshot, a 24 KiB source/checkpoint budget, and at most 32 calls per batch. Requests that exceed control budgets return explicit errors. QuickJS itself retains its separate 64 MiB / 1,000,000-step default limits.
- Model image derivatives honor catalogue image dimensions and byte limits without modifying frozen source blobs. Model attachments and artifacts use the same lazy, retained-key BlobCap reader.

---

## 6. Verification Checklist (Before Final Push)
1. `cargo test --workspace` — 100% green, including:
   - Siphon `v0.0.3` concurrent local access: live `octoii-daemon` holding writer lock + concurrent `octoii-cli` / `TokioPackReader` reading newly committed threads/views/search results!
   - Siphon `v0.0.3` offline `inbox/` on cached foreign-leased Thread (`commit_non_fenced`) + strict rejection of `FencedOnly` writes + 3-device byte-for-byte convergence!
   - Siphon `v0.0.3` split PTY live streaming: concurrent `LiveEvent::TerminalChunk` streaming + `write` + `resize` + `terminate` + hang-free macOS process-group reaping under heavy output!
   - `octoii-ai 0.0.2` multimodal `InputContent` + `catalogue::Model` + streaming mock `Transport` tests (zero hand-rolled `openai`/`anthropic`/`sse` files remaining)!
   - `octoii-script` QuickJS-NG `v0.18.0` deterministic replay across settled calls, `Promise.all`, `search()`, memory/step limits!
   - `octoii-shell` + `permissions.rs` (`default` / `auto` second-model `Verdict::Review` / `full-access` / persistent `Grants` / `Audience::Explorer` zero-bypass)!
   - `compaction.rs` step-boundary cuts never splitting `ToolCall`/`ToolResult` + zero-copy recap!
   - `ReactiveStore` merging durable `KeyDiff` + ephemeral `LiveEventBus` cleanly!
   - Hub-coordinated dual-daemon Lease arbitration + signed `DeviceRoster` revocation + mTLS `RemoteExec` loopback + `octoii-edge` `wasm32` check!
2. `cargo clippy --workspace --all-targets -- -D warnings` — zero warnings.
3. Zero `vendor/siphon/` — all 5 Siphon crates pinned to `tag = "v0.0.3"`; `octoii-ai` pinned to `"0.0.2"`.
4. Clean milestone commits prepared locally for controller review; push only after that review authorizes it.
