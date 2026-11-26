# Octoii v2.1 — Implementation Specification (Clean Non-Octara Stack)

> **Foundations**:
> - `siphon-*`: `git = "ssh://git@github.com/devxiyang/siphon.git", tag = "v0.0.3"`
> - `octoii-ai`: `"0.0.2"` (`crates.io`)
> - `quickjs-ng`: `v0.18.0` (embedded C11 inside `crates/octoii-script` only)
> - `octara`: `"0.0.2"` (`crates.io`, O3–O4 desktop/mobile apps; `octoii-runtime` exposes a `Send + Sync` `RuntimeHandle` + O(1) `ReactiveStore` ready to bind into Octara `TaskCx` / `Signal` / `StateList` / `TextBuffer`)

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
│   ├── octoii-edge/       # Zero-trust SyncHubHandler (wasm32), HubCoordinatedRefStore, transports, mTLS RemoteExec
│   ├── octoii-runtime/    # All-platform embeddable local node:
│   │                      # facade.rs (Send+Sync RuntimeHandle ⇄ LocalSet worker),
│   │                      # node.rs, session.rs (OpenThread/ThreadSession/TurnOutcome),
│   │                      # runner/{mod,llm,compact,review,tool,files}.rs, history.rs,
│   │                      # reactive.rs (O(1) Arc structural sharing + full meta/state/live projection),
│   │                      # profile.rs, reader.rs, sync.rs, membership.rs, remote.rs
│   └── octoii-daemon/     # Thin headless always-on host (On-Demand Lease Scheduler, RemoteExecServer, Webhooks, pollers)
└── apps/
    └── octoii-cli/        # Fast CLI over octoii-runtime (read-only concurrent with running daemon!)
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

### 3.2 `RuntimeHandle` (`Clone + Send + Sync`) for Octara `0.0.2` (macOS & iOS) & CLI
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
- **Octara `0.0.2` Integration Invariant**:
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

## 6. Runtime Boundaries (Preserved)

- Siphon's 64 KiB Prolly-node boundary bounds durable control records: tool results above 16 KiB spill cleanly to complete FastCDC artifact resources; control payloads stay below 48 KiB; large `execute` sources/catalogs use FastCDC `BlobCap` references; at most 32 concurrent calls per script batch; QuickJS itself retains its separate 64 MiB / 1,000,000-step default limits.
- Cross-Thread relay envelopes travel through the ordinary non-fenced inbox and retain the original Siphon `SignalId`; lease holders call Siphon `enqueue_signal` before deleting the envelope so native receipts handle crash retries.
- Permission classification is lexical (`octoii-shell` + `permissions.rs`); the executor's FD-bound `PathPolicy` enforces actual filesystem access.
- Model image derivatives honor `octoii-ai` catalogue `InputLimits` without modifying frozen source blobs; attachments and artifacts share the lazy `BlobCap` reader.

---

## 7. Verification Checklist (Before Local Completion)

1. `cargo test --workspace` — 100% green, covering all v2.0 scenarios PLUS explicit new regression tests for all 5 v2.1 pillars:
   - **Pillar 1**: Self-contained extensions — `execute` calls a host-registered extension (`browser` or mock host tool) via `Registrar` with zero hardcoded tool lists; `Audience::Explorer` rejects mutations uniformly via `Tool::audience()` + `permissions::weigh`.
   - **Pillar 2**:
     - Repeated compaction (2nd compaction does NOT re-feed seq `0..active_window_start` or prior recaps);
     - `Auto` mode `review()` on a compacted thread sends only the active `Window` (not seq `0..`);
     - QuickJS `execute` interleaved `await` (`const p1 = a(); const p2 = b(); await p1; await c(); await p2;`) replays cleanly with zero dropped calls and zero infinite loops;
     - Two concurrent `execute` calls in the same `AssistantTurn` both suspend, resume, and complete cleanly without clobbering each other's checkpoints;
     - Queued concurrent approvals receive distinct monotonic `ApprovalRequest.id` values.
   - **Pillar 3**: `RuntimeHandle` (`Clone + Send + Sync`) driven from a separate OS / multi-threaded Tokio task submits turns, resolves approvals, streams live updates via `ReactiveStore`, and shuts down cleanly.
   - **Pillar 4**: `ReactiveStore` projects `meta`, `phase`, `pending_approval`, `active_watches`, `events`, `views`, and `live`, AND preserves pointer identity (`Arc::ptr_eq`) for untouched threads & `CatalogProjection` across `TokenDelta` / `TerminalChunk` updates (proving O(1) structural sharing!).
   - **Pillar 5**:
     - `octoii-daemon` scheduler does NOT acquire leases or activate sessions for idle historical threads, activates on-demand when an `inbox/` item or due `Alarm` arrives, and releases resources upon returning to `Idle`/`Dormant`;
     - Exited background `shell` handles are reclaimed on `Status` (more than 64 sequential timed-out shells succeed), and dropping `Processes` reaps live terminals/pumps cleanly.
   - All existing Siphon `v0.0.3` tests: concurrent `TokioPackReader` + live daemon writer, foreign-leased offline `commit_non_fenced` `inbox/` + 3-device convergence, hub detached proposal & lazy `BlobCap`, split PTY high-output streaming, `octoii-ai 0.0.2` multimodal/streaming, mTLS `RemoteExec`, signed `DeviceRoster` revocation.
2. `cargo clippy --workspace --all-targets -- -D warnings` — zero warnings.
3. `cargo check -p octoii-edge --target wasm32-unknown-unknown` — passes cleanly.
4. `cargo check -p octoii-runtime --target aarch64-apple-ios --lib` — passes cleanly.
5. `cargo fmt --all -- --check` & `git diff --check` — passes cleanly.
6. Clean local milestone commits prepared on `main` (do NOT push; report back to controller for review before pushing).
