# Octoii v4 architecture

Octoii is a local-first, end-to-end encrypted personal AI OS and progressive multi-Harness workbench. An unbound thread opens as a conversation. A Workspace or Harness binding reveals the relevant account, model, branch, worktree and resizable workspace views. Devices share durable conversation state and resume work under a verified lease.

This document specifies the **v4 target**. M1/M2 ended at `1f2bbbe` with Siphon `v0.0.1` at `c46bd85` and Octara `0.0.12`. The manifests and lockfile describe the current build. [Harness architecture](HARNESS.md) owns adapters, accounts and delivery. [Tools and extensions](TOOLS.md) owns the registry, execution surfaces and extensions.

Cut over with fresh profiles and one contract per schema, storage format and wire lane. Each milestone removes the paths it replaces.

Before cutting over the settlement protocol, drain outstanding peer dispatches and settlement deliveries on the previous version. Resolve pending watches without a target turn cursor there as well. Move all executors sharing a profile to the new protocol together. A peer-only dispatch or reply lacks the request identity required by the new protocol. The runtime reports these records and preserves the affected scopes for recovery on the previous version. Keep any unresolved scopes in the previous profile when opening the new one. When an existing scope has an armed watch on another thread with a saved turn cursor, the lease claim subscribes it once using that cursor. A same-version restart resumes the durable inbox and outbox with their existing identities.

## 1. Dependency coordinates

| Layer | v4 coordinate | Ownership |
| --- | --- | --- |
| Storage and execution | `siphon v0.0.1` at `13c09cea87d3ec9a5b20ab1e8be12b1b264a8091` from `ssh://git@github.com/devxiyang/siphon.git` | PackStore, canonical watermarks, `TargetProfile` cost models, durable turns, leases, E2EE coordination, scheduler, SY v2 sync, Hub and RE v3 managed sandbox |
| UI and platform | `octara* 0.3.0` from `crates.io` | Reactive UI, layout, text, GPU-driven `GpuScene`, native drawing, Inspect and platform modules |
| Cryptographic contracts | `octoii-e2ee 0.0.1` on crates.io | Device identity, rosters, signed requests and approval envelopes |
| External capability surfaces | `octoii-durable 0.0.1` on crates.io | Contract, object and server components for authorized HTTP, SSE and MCP projection |
| Peer transport | `octoii-tunnel 0.0.2` on crates.io | Key-addressed QUIC and direct, ICE and relay paths. Enable `e2ee` where roster admission is needed. |
| Model integration | `octoii-ai 0.0.2` on crates.io | Model catalog, multimodal vocabulary, credentials, usage and provider drivers |
| Deterministic JavaScript | QuickJS-NG `v0.18.0` | JIT-free VM embedded only by `octoii-script` for bounded, replayable execution, including on iOS |

Consume the private engines by Cargo Git tag with exact revisions in `Cargo.lock`. Use `tag = "v0.0.1"` for Siphon and `tag = "0.1.10"` for Octara. Select the Siphon preset per host with `default-features = false`. The Rust baseline is edition 2024 and MSRV 1.100.

## 2. Mechanism and policy

### Durable ReAct microkernel

`AgentMachine` runs the Siphon-backed `Input/Wake → Reason → Act → Observe → Commit e/<seq>` state machine. The stable mechanism owns scope and lease fencing, wake and effect identities, replay, atomic state and event commits, and projection. The host assembles policy through six orthogonal SPI. Replacing a policy or driver preserves the durable loop and its safety invariants.

- **Transient Live Bus.** UDS and authorized remote stream frames use `(run_id, item_id, delta_seq)` for identity and order. Coalesce in a 30–60 ms window. Use a bounded queue that drops old pending frames under backpressure and retains the newest accumulated per-item state. Streaming never blocks P0 control or lease traffic.
- **Durable takeover.** A committed `e/<seq>` item atomically replaces its transient projection by `item_id` within the run, in the same render slot. Clients discard late live frames for committed items. **Unsettled-Turn Hold** keeps provisional items in place across disconnect and reconnect while the verified cursor catches up. Matching commits or an authoritative terminal outcome resolve the hold in the same render update, avoiding flicker and duplicate bubbles.
- **Non-bypassable safety.** `ToolAccess` only narrows effective authority. Keep credentials behind `Redacted<T>` and `SensitiveCx::with`, trusted prompts in host-owned `SecuritySurface`, and exact-action `SignedApproval` verification at the effect host. Drivers, interceptors, observers and extensions inherit these limits.

### Six policy SPI

| SPI | Responsibility |
| --- | --- |
| `ContextContributor` | Evolves `Teller`. Before `Reason`, gather context in priority and budget order from `AGENTS.md`, project rules, Memory recall, `SKILL.md` and authorized `Handoff` anchors. Default to dynamic session injection and leave local `~/.claude` and `~/.gemini` directories untouched. Export requires explicit opt-in. Pair with compaction to preserve active input and tool-call/result groups. |
| `TurnInterceptor` | Run the configured chain at `BeforeIngress`, `BeforeStep`, `BeforeAct`, `AfterAct` and `OnSettle`. Outcomes are `Allow`, `Ask(SecuritySurface)`, `Pause(Advisory)` and `Deny`. The runtime applies them under the same authority constraints. Post-effect decisions govern subsequent work. |
| `StepDriver` | Supply reason/act steps through `OctoiiNative`, external adapters behind `harnesses`, or future agent models. `octoii-ai` supplies the typed inputs, capability and usage vocabulary. See [Harness drivers](HARNESS.md#repository-and-drivers). |
| `Extension` | Register `thread`, `memory`, `view`, `artifact`, `schedule`, `secret` and `workspace` syscalls and optional tools through `Registrar`. `octoii-script` v2 backs CodeMode, workflows and L0 QuickJS extensions. Compose private `octoii-ext-host` features, open `octoii-extensions` packages and L1 MCP integrations under the same [tool contract](TOOLS.md). |
| `RuntimeObserver` | Consume read-only events without blocking execution. Send metrics or durable advisory intents through bounded sinks. `QuotaLedger` passively reads adapter stream events, response headers and rate-limit errors, including `reset_at`. It feeds `thread.profiles()` and emits `RateLimitRecovered` on observed recovery. Keep active OAuth quota polling out of this path to avoid self-inflicted `429` responses. Other observers derive migration and idle-worktree advisories and emit `MetricsSink` counters and cost telemetry. |
| `ExecutionHost` / `ProcessSupervisor` | Select workspace, Git, PTY and subprocess placement and lifetime. The local default, `GracefulDrain`, announces upgrades, stops admission of new work and drains accepted work. Siphon reconciles ambiguous crash outcomes through durable `Unknown` receipts. Compose `octoii/exec/v1` peers, Remote-SSH or optional standalone `octoii-pty`. Containers and cloud sandboxes can implement the same boundary. |

The host selects interceptors by configuration.

- **Permissions.** `Default` applies standard grants, `Auto` sends proposed automatic approvals through a second review, `FullAccess` acts within verified host authority, and `Explorer` stays read-only. Every mode remains subject to the kernel's safety checks.
- **BudgetInterceptor.** Enforce `max_turns`, `max_tokens_or_cost`, `max_wall_time` and `max_delegation_depth` across restarts. Reaching a limit persists `BudgetLimitReached`, pauses further work and raises `Needs You` for an explicit decision.
- **OfflineInboxInterceptor.** Bind offline approvals to `(request_id, epoch, action_digest)`. Mark expired or stale approvals `Expired` on revalidation. If the verified remote `head_cursor` has advanced beyond a queued message's `base_cursor`, persist an `Advisory` and hold delivery for the user to confirm or edit. Recheck the decision against the current head before dispatch.

### Zones and state verification

| Boundary | Rule |
| --- | --- |
| **Zone A · `-O0` correctness kernel** | `octoii-core` and the minimal `octoii-runtime` skeleton own Durable ReAct, safety invariants and canonical IR (`TurnIntent`, `CanonicalTurnEvent`, `ActionIR`, `ViewIR`). This platform- and vendor-neutral reference path remains correct with caches, prefetch, extensions and optimization passes disabled. |
| **Zone B · Pluggable policy and passes** | Place the six SPI and optimization passes here, including compaction, hot VM stepping, incremental snapshots, cold archival, `#[ui]` and `CompiledStyle`, pre-mounting and stream coalescing. Each pass is independently switchable and removable. Require a `-O0` versus `+Pass` equivalence oracle for every critical optimization. |
| **Zone C · Platform and protocol lowering** | Confine OS quirks and external CLI differences to `apps/octoii-desktop`, mobile hosts, `octoii-ext-host` and the open-source `octoii-harness` adapters. Dependencies point inward toward Zone A. |
| **`StateVerifier` · Debug tests and `SimCluster` DST** | Run the pure verifier at state transitions and pass boundaries. Assert that `ProviderHandleChain` is monotonic, `ToolAccess` enforces `target.mode <= caller.mode`, serialized output excludes `Redacted<T>` sentinel plaintext, and `Window` compaction preserves the initial input and every `ToolCall`–`ToolResult` pairing. |

### Native topology

- `octoii-core` owns product schemas and the state machine. `octoii-shell` owns shell AST analysis. `octoii-runtime` assembles the SPI on its `?Send` local executor and calls Siphon directly through the shared `execute_op` dispatcher.
- `octoii-daemon` owns the desktop writer, UDS, peer endpoints, workspace and PTY services, and webhooks. Work continues when the UI closes. Opt-in HTTP/SSE/MCP projections may use `siphon-octoii-bridge` against the same authenticated scopes and cursors.
- `octoii-client` owns `RuntimeHandle`, `RuntimeOp`, `RuntimeReply`, `RuntimeEvent`, local transport and direct `TokioPackReader` projections. Mobile embeds the same runtime contract.

The shared UI has a four-crate DAG. Arrows point to a dependency.

```text
octoii-ui ──────────► octoii-ui-core ──► octoii-client / octoii-core
    ├─► octoii-ui-views    ─────┘
    └─► octoii-ui-settings ────┘
```

The four UI packages separate composition, workspace views, settings and shared UI state. AppKit, UIKit and OS modules stay at host entry points.

The daemon's optional `harnesses` feature consumes the five open-source `octoii-harness-*` crates at `0.0.2` from crates.io. ACP executables and plugins use only [stable ACP v1](https://github.com/agentclientprotocol/agent-client-protocol/) over stdio. Desktop and development hosts opt in. iOS, `preset-cloud-node` and `preset-edge-hub` default off and omit the adapter and subprocess code. `DriverKind`, `DriverBinding` and `HarnessInstanceDescriptor` remain pure data in `octoii-core`. Authorized iOS and keyed cloud clients can inspect, approve and request remote execution from a feature-enabled host over `octoii/exec/v1`. Blind Hubs retain ciphertext-only authority. See [Harness architecture](HARNESS.md).

## 3. Scopes, durable work and checkpoints

| Scope or namespace | Contents and authority |
| --- | --- |
| `Catalog` | Thread summaries, registered workspaces, paired devices, provider and MCP settings, preferences, project grants and non-sensitive descriptors of `HarnessInstance` accounts. Contains references to credentials. |
| `Secrets` | Separate personal scope for `secret/<key_id>` records. Use Siphon `FramingProfile::HighSensitivity` with compression disabled and Padmé padding. Catalog can retain compression independently. |
| `Thread` | `ThreadMeta`, fenced `state`, native `e/<seq>` stream, durable views and artifact manifests, indexes, scratch memory, and per-script checkpoints. `ThreadMeta` records the selected `DriverBinding`. The thread owns its monotonic `ProviderHandleChain`, lease and roster context. |
| `Memory` | User memory and reusable skills under their own scope policies, with local indexes for search. |

M2.5 fixes `ThreadMeta`, `Catalog` and `Registrar` together. Sync `HarnessInstance` descriptors and keep private profiles on their host. Cross-thread dispatch and `CreateWithHandoff` share the [handoff contract](HARNESS.md#handoff), with Markdown `narrative`, optional cursors, zero-copy references and `output_schema`.

As `DurableHandler`, `AgentMachine` stages rows and directives in `TurnCx` and gets each one-based sequence from `emit`. Siphon commits state, events and derived work under the current lease. `ReadScopeCx` reads verified views without a writer lock.

Use the narrowest Siphon trait at each call site. `DurableReader` reads verified state, `RetainedScopeReader` opens retained roots, `DetachedScope` handles detached operations and `ArchivableScope` fences archival. Keep concrete `Scope<C, R, A, K, W>` at backend construction and adapters that require it.

A device with a foreign lease's verified head can post a detached signal. The lease holder drains and acknowledges it by idempotent identity. Renew expired authority and reconcile interrupted effects before retry.

Each turn pins its starting checkpoint. `CheckpointRetention::keep_latest` uses canonical commit epoch and sequence. Rewind restores content and context in a forward fenced commit with an audit event. It preserves history, current configuration, grants, alarms and pending inputs, and rejects conflicting active work. GC retains pinned roots and their blob capabilities.

### Workspace identity and migration

Threads, Grants, project memory and Artifacts refer to the project only by its opaque `workspace_id`. `Catalog/w/<workspace_id>` owns `host_bindings: Map<DeviceId, HostCheckout>`. Each `HostCheckout` records `root_path`, optional `git_common_id` and `state`. Resolve absolute paths on the owning host at execution time. A path in a binding is location data and conveys no authority.

`workspace.relocate` validates checkout identity and atomically changes the binding for the current device after any requested local file move completes, or stages a Git checkout on an authorized `target_host` using a `git bundle` and optional uncommitted diff patch. Transfer Git state only. The target verifies and stages the checkout before a fenced Catalog commit adds its `HostCheckout`. Source and target can coexist under the same ID. Historical Threads, Grants, memory and Artifact associations retain that ID throughout.

`OctoiiNative` resolves the updated binding transparently. An affected external `DriverBinding` enters `NeedsHandoff { reason: WorkspaceRelocated }` because the provider indexes its session by `cwd`. The host fences dispatch against a stale checkout. The next send follows `CreateWithHandoff`; the old `~/.claude` and `~/.codex` session directories stay intact. See [Workspace lifecycle](TOOLS.md#workspace-lifecycle) and [Harness migration](HARNESS.md#in-place-migration).

### Thread continuity

Moving the same task to a worktree, workspace, host or profile keeps its original `Thread` Scope and event cursor. `thread.rebind` commits the new binding and an audit event, advancing `ProviderHandleChain` in place when the execution binding changes. A native host move uses a Siphon lease handoff. An external host or profile move starts the verified continuation on the destination and retains the predecessor handle for lineage. Rebinding to another workspace recomputes project authority from the destination Workspace's `Grants`.

Use `thread.spawn({ kind: "fork" })` for parallel exploration and `thread.send({ include_output_from })` to bring its result into the original Thread. These operations preserve branch lineage and independent event histories. [Thread migration tools](TOOLS.md#thread-migration) defines the operation boundaries and dirty checkout choices.

### Canonical thread contracts and read-side separation

Keep Zone A Siphon scopes minimal and normalized—store only irreducible canonical facts, route ephemeral progress over the Transient Live Bus, and derive ergonomic UI views in `octoii-client`:

- **Explicit lineage & lightweight `Catalog` summaries:** `ThreadMeta` and `ThreadSummary` carry typed `ThreadLineage::{Root, Subagent { parent, parent_turn, batch_id, role }, Fork { source, source_seq }, GroupMember { group_id, coordinator, role }}` (natively supporting single/parallel Subagents, Peer Forks, and future Swarm/Committee groups) alongside bounded `latest_excerpt` and `context_label` metadata so Sidebar, Command Palette, `PeerThreadCard` and `octoii-thread://` hover peeks resolve in O(1) from `CatalogProjection` without N+1 scope reads.
- **Typed cross-thread exchanges:** Persist full inbound peer messages and their origin in `ThreadEvent::PeerExchange` for both native and external turns. The timeline displays the bounded excerpt and resolves the peer title and status from `CatalogProjection`. Keep live subagent step progress strictly on the Transient Live Bus (`LiveEvent`) to avoid Siphon write amplification.
- **Unified interaction algebra:** `ApprovalKind` models four orthogonal variants—`ToolCalls` (single or batch), `Choice` (structured prompt with optional `options`, `multi_select`, and `allow_custom` unifying `thread.ask`, Harness questions, and dirty-worktree choices), `SecretRequest` (first-class `HighSensitivity` label/purpose/consumer/mode for `Octoii Security` and exact biometric prompts), and `Harness`. `octoii-client` aggregates the focused thread's and its active subagents' pending requests into one reactive `ActionDockQueue` and dispatches resolutions directly to the owning thread scope.
- **Irreducible execution receipts & turn operations:** Persist `model_id`, `duration_ms`, and `thinking_ms` on `LlmResponse`; persist `duration_ms` and bounded `StepFileDiff { path, added, removed, hunks }` (spilling large payloads to `BlobCap`) on `ToolResult`; record `ThreadEvent::ArtifactUpdated` when manifests change; use first-class `MessagePart::Quote`; and expose `ForkThread`, `RetryTurn`, and `rewindable_turns` on `RuntimeOp` / `ThreadProjection`.
- **Pre-release protocol baseline:** Standardize all Octoii-owned internal domain tags and wire identifiers on `octoii/v1/*` (`octoii/exec/v1`, effect/control/webhook derivation domains) before public launch; upstream engine formats (`octara.scene/1`, `siphon/sync/v1`, `siphon/sync-bulk/v1`, `SIPHMNF3`) track their pinned engine crates.

### Durable advisories

Commit `MigratedSourceRetained` with the successful migration in the owning Catalog or Thread Scope. Observer-derived `NeedsHandoff`, `RateLimitRecovered` and `StaleWorktree` use the same durable `Advisory` contract. The runtime persists advisory intents by stable identity. Octara and authorized `workspace.list` and `thread.list` reads project the same records.

Octara projects actionable bars or cards with **View old directory**, **Keep** and **Safe cleanup** for a retained source. Cleanup requires explicit confirmation. The host revalidates checkout identity, dirty changes, unpushed commits and active bindings before deletion, then updates the durable advisory. See [Advisory responses](TOOLS.md#advisory-responses).

### Extension repositories

| Class | Repository and dependency boundary |
| --- | --- |
| A · Native host integrations | Keep native tools and host adapters in private `crates/octoii-ext-host`. Gate them individually with `ext-preview`, `ext-os-desktop`, `ext-os-mobile`, `ext-ssh`, `ext-device` and `harnesses`. Each target selects only the features it supports. Cloud nodes and iOS have no desktop dependencies. `harnesses` attaches the independent driver adapters under the host policy described above. |
| B · Protocol and API integrations | Publish `octoii-works/octoii-extensions` under MIT OR Apache-2.0 and accept community pull requests there. The repository depends on neither Siphon nor Octara. Packages use the public `extension.toml` contract, QuickJS-NG or MCP, opaque `SecretRef` and a closed `capabilities` set. `forge`, `issues` and standard `workflows` live here. |

The portable built-in tools live in `octoii-ext-std`. Verify signed built-in Class B packages with `octara-release` and apply the same locked hashes and [package and capability checks](TOOLS.md#extension-capabilities-and-trust-levels) to hot updates.

## 4. Pack storage, history and sync

### Pack journal and incremental projections

The v4 storage baseline is Siphon's 4 KiB-aligned unified PackStore journal and `SIPHMNF3` manifest, with aligned `NodeCache` reads. Journal rollovers and notification coalescing are normal. Open a fresh development profile for format cutovers. Back up an existing profile before any explicitly authorized reset.

The host selects Siphon's `TargetProfile::{Desktop, Mobile, CloudNode, WasmEdge}` cost model. It supplies `NodeCache`, the TOAST inline limit, `DeltaPolicy::Journal`, `PackStoreConfig`, `TransferWindow` and `SchedulerTimingConfig`. Octoii propagates staging errors before publication. Siphon's `DbLimits::DEFAULT` admits keys up to 8 KiB, values up to 64 MiB and 128 retained roots per scope with names up to 128 bytes. `DurableLimits::DEFAULT` caps turns and inboxes at 16,384 items and 64 MiB each, with at most 64 running effects.

A ref notification wakes the read side. Pass the accepted canonical watermark through Hub and Pack reads. Advance with `ScopeReader::snapshot_advance` when the next head extends the verified base. After a jump or `RefWatchUpdate::Resync`, refresh from the authoritative head and reconcile the DeltaRing projection through its verified reset. Reject rollback and divergent same-position heads.

Siphon's key-only DeltaRing and RadixTree prefix watches select changed keys. The client reads values from the corresponding verified snapshot and publishes structurally shared projections. After lag, rebuild the affected projection with its bounded history window and device-local focus intact. Each window holds its own thread and view selection. Keep a scope warm while any window displays it, while it is running, or while approval is pending. The current idle budgets are ten on desktop and three on iOS.

### Cold events and blob reachability

Thread events retain logical sequence numbers across physical tiers. Over a long-session threshold, use `archive_events` under the active lease to move a bounded cold prefix. Choose the cursor so that the tail and the product's required hot window remain available. Siphon seals the prefix as encrypted `siphon-db::Blob` segments and publishes the segment index and hot-row pruning in one CAS. Retry a stale archive against a fresh snapshot and verified lease.

`read_latest_events` serves the hot tail. `read_events_range` spans hot rows and archived segments when an earlier page is requested. The default transcript projection remains bounded at 48 turns or a span of 256 event positions. Older pages load on approach, and viewport anchors keep their logical event and block identity across archive or journal compaction. Remote blobs and evidence remain capabilities and can be loaded lazily.

Local online GC uses Siphon's pack mark and sweep on a verified ref epoch. Include native hot and cold roots, retained checkpoint and branch roots, application blob capabilities, in-flight transfer pins and any admitted work whose payload has not reached its final product rows. A change to the root view fences a stale sweep.

A blind Hub holds ciphertext and signed metadata. A trusted authorized key holder periodically computes an admin-signed `ReachabilityDigest` with a BinaryFuse filter from a complete graph and the committed view of the canonical and retained detached heads. The Hub validates scope, roster authorization, nonce and exact view before collection. An incomplete graph, stale view or uncertain application reachability defers collection. BinaryFuse false positives retain extra chunks.

The Hub returns `GcPublicationFenced { cutoff_ms }` for an offline proposal at or before the publication fence. Preserve the original proposal while the trusted wall clock is behind the cutoff. Once the cutoff passes, verify the latest canonical head and use Siphon's detached inbox rebase to preserve signal identities and publish a fresh signed proposal.

### Three peer lanes

Advertise three ALPNs on one `octoii-tunnel` endpoint. Admission uses `E2eeAuthorizer` and a verified `DeviceRoster`. A connection identity is authenticated once, and each request still requires scope and operation authorization. Roster revocation invalidates sessions and grants.

| ALPN | Class | Responsibility |
| --- | --- | --- |
| `siphon/sync/v1` | P0 | Siphon control frames, lease and ref coordination, interactive sync and live-signal routing. Keep pending control deliverable under bulk load. |
| `siphon/sync-bulk/v1` | P2 | Siphon bulk graph and snapshot transfer using Credit backpressure. Require explicit peer authorization in both directions for the scope and enforce the receiver's resource limits. |
| `octoii/exec/v1` | Product execution lane | Workspace and split PTY operations, leased managed effects and attach, poll, cancel and reap. Verify a live device lease and exact-operation `SignedApproval` for protected execution, and retain the execution journal across host recovery. |

SY v2 keeps authenticated bidirectional sessions open for incremental scope sync. P0 carries inline deltas and lease or ref coordination. P2 carries credit-bounded graph data. Scope IDs and grants stay in the session protocol so a scope failure can be isolated without losing the peer session.

`siphon-net` provides small-packet FEC for eligible P0 datagrams. Current Octoii P0 uses reliable SY v2 streams. Keep that control and credit-bounded P2 traffic in their respective lanes.

The exec host binds a request to the device-local workspace registration, signed scope and active epoch. The version 4 workspace handshake returns the checkout generation. Managed launch approvals cover this generation and the operation digest. Relocation fences the previous connection and retains the original binding on its execution receipts. A synced path advertisement has no local execution authority. RE v3 signs the pipeline or PTY mode and initial size with its `ManagedLaunch`. Bounded stdout and stderr rings support offset-based reads and credit-bounded subscriptions. The per-thread live reconnect preview keeps the 16 most recently updated PTY tails, up to 256 KiB each. Each chunk carries its absolute offset so an evicted tail can resume on the next output. Managed effect identity and the execution journal support attachment and reconciliation. Visible execution results are written back to the originating thread's `e/` stream under its valid lease.

M2.5 deletes `octoii/hub/v1` and the old workspace RPC from the M2 baseline. These three ALPNs are the complete v4 peer surface. The optional signed loopback read-only HTTP/1.1 control plane remains a separate application service. HTTP/3 remains contingent on an upstream server API and its own acceptance.

### SSH access

**Remote-SSH** complements `octoii-tunnel` for company development machines, GPU hosts, ephemeral VMs and targets reached through a bastion. Use the local OpenSSH client with `~/.ssh/config`, `ProxyJump`, host-key verification, and `ssh-agent` or hardware-backed keys. Over SSH stdio or Unix socket forwarding, automatically attach to an existing user-owned `octoii-daemon` or bootstrap a single-binary daemon in the remote user's directory. The host requires an existing SSH route and user-level access. Octoii opens no additional inbound ports and needs no root access or preinstalled daemon.

The SSH tunnel carries the same authorized workspace operations and `octoii/exec/v1` request contract. It adds no peer ALPN or separate workspace RPC. Keep Octoii's device, scope, lease and operation checks after SSH authentication. Remote-SSH exposes Workspace, Worktree, Diff and PTY normally. External Harness execution is available when the remote daemon is built with `harnesses`.

**Agentless SSH** serves registered operations hosts, including bastions where a daemon binary cannot be uploaded. This path runs explicitly authorized `ssh.*` operations through a feature-gated host tool. It does not install a remote daemon or confer Octoii workspace privileges. See [Agentless SSH tools](TOOLS.md#agentless-ssh-tools) for operations, credentials and approval policy.

## 5. Native scheduling and telemetry

Siphon's NodeHost and NodeScheduler store lease and wake coordinates in compact metadata and live engines in a sparse side table. A verified notification warms the scope. Runnable work with authority activates it. Quiescence releases idle resources and retains the next authoritative wake. The process supervisor owns drain and shutdown.

Use three BEAM-style MLFQ classes. P0 serves interaction, leases and control. P1 serves effect progress and due alarms. P2 serves background sync, archive and GC. Bound dispatch work and apply slack only to eligible background timers. Use authoritative times for leases and required deadlines.

Observers use a no-op `MetricsSink` by default. Enabled sinks record scope transitions, queue progress, credit, backpressure, archive and GC outcomes. Exclude credentials, signed material, tool payloads and decrypted text.

## 6. Native presentation and design system

Mount one transcript viewport per window. Render block-keyed Markdown with Octara virtual lists, `DocumentCache` and `ExtentCache`. Preserve scroll and selection through stable row and block identity. Drafts and carets stay UI-local. Follow-ups stay in the durable inbox.

Octara `0.1.10` renders through a single `FrameScene` to Metal. Use `octara-markdown::MarkdownComposer` with replaceable block slots for the workbench editor. Pair `octara-kernel` Myers/Bitap for in-view search with authorized Trigram/GCS predicate pushdown in `siphon-db` for persisted corpus search.

Prefer `octara::declarative::ScenePacket` (`octara.scene/1`) for Agent and L0/L1 extension views. The host lowers `view.open` (`kind: "scene"`) to the native presentation path designed for 120 Hz. Use `octara-modules` (`webview`) for real browsing, `preview` and heavy JavaScript charts. See [scene view contracts](TOOLS.md#declarative-scene-views).

Desktop and mobile derive attention from progress and durable decisions. **Running** covers active or unsettled work. **Needs You** takes precedence for blocking approvals, credentials, questions and pauses requiring a user decision through `SecuritySurface`. **Settled** means the turn and its tracked follow-ups have settled.

- **L0 typed styles**. Delete `tw!()` and redundant wrappers in `octoii-ui-core/src/design/`. Prefer short typed `Styled` methods and static `CompiledStyle` references for reusable styles. On the 64-bit target a static reference occupies eight bytes. Layout, visual and text styles use their independent `LayoutStyleId`, `VisualStyleId` and `TextStyleId` pools.
- **Themes**. Start with Octara's System, Light, and Dark appearance, native font preferences, and independently resolved reduced motion. Use `Radius::Concentric` for nested chrome. The [Rex interface design](UI_DESIGN.md) owns the visual and interaction contracts.
- **Materials**. Use one opaque native `Background` canvas for the workbench. Hairlines separate its regions. Resolve transient Kit overlays to matte elevated colors. Code and change highlights use local semantic contrast.
- **L1–L3 components**. Mark static skeletons with `#[ui]` and structure fixed children as tuples where helpful. Use Octara's eligible static subtree promotion. Compose Fluent `octara-kit` builders with `Styled` and `IntoView` for navigation, data views, settings, command palette and overlays. Use `Sortable<K>`, `Swipeable` and `Resizable` for the matching interactions and retain keyboard and accessibility semantics. Keep product-specific components, such as thread rows and the approval dock, in Octoii.
- **Borrowed SPI**. Adapt immutable revisioned source chunks to `ExternalTextSource` for long diff, file preview and terminal content. Supply the application-owned row and column index through `ExternalExtentSource` where applicable. Provide stable UTF-8 boundaries and monotone finite offsets for a frame. Read visible ranges without cloning a second full document or extent index.
- **`SecuritySurface`**. The host owns and composes approval cards, credential entry and trust indicators in an exclusive presentation layer. Content, theme patches and extensions cannot restyle, replace or draw over it. The host supplies accessibility and authentication. Ordinary chrome follows the active native appearance.

## 7. Privacy and platform modules

Three boundaries protect credentials and high-risk operations.

1. **Durable vault.** The isolated Secrets scope encrypts API keys and OAuth credentials under its own authority and `HighSensitivity` framing. Resolve values by capability in the runtime. Catalog, ordinary projections, logs and external endpoints expose references and non-secret metadata.
2. **Device custody and confirmation.** Put the local device master key behind `octara-secure-store` in a supported host and isolate the native OS adapter from shared UI. Use `octara-biometrics` for sensitive reveals and high-risk `SignedApproval` confirmation. When unavailable, surface the capability and apply the host's explicit authenticated alternative or deny the operation. A presence check authorizes a local operation. The downstream executor still verifies the signed scope, command, epoch and signer.
3. **UI disclosure.** Keep API keys, OAuth tokens and vault values in `Redacted<T>` across UI state and module boundaries. Unwrap only inside `SensitiveCx::with` for a named operation and reviewed destination. Ordinary formatting and serialization redact the wrapper. Never copy an exposed raw value into semantic labels, Inspect, `.octara-repro`, screenshots, logs or telemetry. Scope the sensitive editor and reveal surface, and test artifact exports with sentinel credentials.

Desktop host integration uses `octara-notifications` for permission, presentation and trusted action deep links and deletes `apps/octoii-desktop/src/macos/notifications.rs`. `octara-desktop-shell` supplies `UpsertTray`, `RegisterGlobalHotkey` and opt-in `SetLaunchAtLogin`. `octara-network` supplies reachability hints for offline UI and reconnect scheduling. Treat connectivity as advisory. The device roster, lease and signed request contracts remain authoritative.

Set native entry points, module settings, privacy usage descriptions and resource declarations in `octara.toml`. Delete the hand-written `.app` assembly scripts and build with `octara bundle`. Register platform backends only in the matching host. Use module mocks in deterministic UI tests. Make `octara-devtools` debug-only and check release builds for its absence. Record at least one redacted `.octara-repro` fixture and verify bit-identical headless replay.

Select the Login Keychain explicitly for the ad-hoc macOS bundle. The resident binary keeps the authority signing key and Siphon `MasterRootKey` there, with a reference in the profile. Desktop readers use signed per-scope envelopes addressed to the separate device identity and never load the authority root. A missing or denied root fails closed. Bundle Octoii's own `[[bin]]` or `shell_hook` so the packaged host drives window-state writes, draft caret restoration and reply-selection synchronization. Verify real `SecureSet` and `SecureGet` plus packaged relaunch in an isolated profile.

Use `octara-release` for desktop updates. Verify Ed25519-signed releases and monotonic sequence numbers, acquire a launch lease for the candidate and call `Session::confirm` after its first presented frame. An unconfirmed launch rolls back to the last confirmed release.

## 8. Deployment matrix

| Form | Runtime and storage | UI and transport |
| --- | --- | --- |
| Desktop macOS | Resident daemon with `siphon/preset-desktop`. Desktop and CLI read the local pack and use a Unix socket for commands. | AppKit and Metal, optional native desktop modules. Closing UI leaves leases and background work with the daemon. |
| Mobile iOS | Embedded runtime with `siphon/preset-mobile`, bounded projections and lazy attachments. Workspaces can execute on authorized peers. | UIKit and Metal, `octara/preset-mobile` in the host graph, mobile navigation and secure modules. |
| Headless CLI and native host | CLI uses the resident writer for mutations. Automation and tool hosting stay with the daemon or an explicitly embedded runtime. | Direct local pack reads and typed IPC. The optional external capability service is separate. |
| Linux or cloud node | `siphon/preset-cloud-node` with explicit tenant, storage and execution authority. | Headless peer, workspace and sandbox host. Desktop UI is an independent client. |
| Remote-SSH host | User-owned daemon bootstrapped or attached over an existing OpenSSH route. Enable `harnesses` on the remote build when needed. | The same workspace and exec contract over SSH stdio or Unix socket forwarding. |
| Agentless SSH target | Existing SSH service on an explicitly registered host. The originating tool host owns authorization and the durable record. | Optional `ssh.*` operations over OpenSSH. No remote Octoii install is required. |
| Blind relay or edge Hub | Native Hub uses `TargetProfile::CloudNode`. Siphon's Wasm relay uses `preset-edge-hub` and `TargetProfile::WasmEdge` with isolated ciphertext storage. Admin-signed reachability and verified refs govern maintenance. | Opaque transport and Hub operations only. No device master key or workspace execution authority. |
| Web/MCP consumers | Authorized capability projection of the same scope and cursor model. Treat remote implementation as separately gated. | Web may use an appropriate Octara host preset. MCP and SSE use the optional daemon capability surface. |
| Deterministic simulation | `siphon/preset-dst`, mock providers, virtual time, explicit faults and replay. | Headless Octara fixtures and typed test modules verify projection and interaction. |

Apple deployment baselines are macOS 15.4 and iOS 18.4. Apple UI targets use the direct Metal graph with no `wgpu`, `naga` or `winit` by default. Check this against the actual target dependency graph. The iOS library gate does not certify a shipped mobile app.

## 9. Delivery and verification

| Milestone | Scope and commit gate |
| --- | --- |
| M1 complete at `0ee03c8` | Durable turns, typed signed approvals, native inbox read, independent Secrets scope, fenced checkpoint restore and retirement of `octoii-edge`. |
| M2 complete at `1f2bbbe` | Native lifecycle and expiry scheduling, client DeltaRing projection, online local GC and opt-in signed HTTP/1.1, SSE and MCP reads. |
| M2.5 complete at `a4e20f94` | Aligned Siphon Phase C (M7 and M8) at `96d4a65`. Added the aligned pack format, `snapshot_advance`, cold archive, blind Hub GC, three peer lanes, orthogonal traits, MLFQ, `MetricsSink` and the v4 thread, catalog and registry schemas. |
| M3 and Siphon M9 complete at `506d2c6` | Octara `0.1.4 @ ad21f03f` UI and package work, resident approval presence verification, Journal admission, RE v3 and SY v2 on Siphon `aac9a4e`. |
| M3.5 complete at `c54d69f` | Align Siphon M10 and Octara `0.1.7`. Gate on `python3 tools/check_layers.py`, workspace tests with and without the control plane, exact replay, both strict Clippy configurations, fmt and diff, six-library iOS checks, real Keychain reads and writes, ARM64 bundle smoke and matched Apple M4 frame telemetry. |
| M4A complete at `79f9b0ec` | Opt into external adapters with `harnesses`. Deliver isolated accounts, local `Handoff`, `octoii-script` v2, CodeMode-over-MCP, `octoii exec` and the core syscall surface. Verify feature-off isolation, delivery recovery and equivalent authorization across entry points. |
| M4A.5 complete at `d48a2ca` | Pin Harness `0.0.2` with stable ACP v1, verify isolated AGY negotiation and publish the [UI design](UI_DESIGN.md). |
| M4B complete at `c09580f` | Simplify the workbench and shared UI around Octara `0.1.13` (GPU-driven `GpuScene`, direct Metal without `octara-gpu`/`wgpu`/`naga`/`swash`/`zeno`, flat-matte/Glass shell, canonical stream, action dock, borrowed diff/file/terminal sources, native split panes, fast-fling placeholder, bounded `DocumentCache` LRU, and 44-verb kernel syscalls) and verify [workbench acceptance](#m4b-workbench-acceptance), six-library iOS builds, Keychain round-trip, ARM64 `.app`/`.dmg` bundle smoke, and 100 / 500 / 1000-message Apple Silicon Release `FrameTelemetry` (`max_render_passes = 1`, `max_draw_batches = 2`, O(1) CPU `project` p95 `0.9–1.7 ms`, CPU `paint` p50 `0.06 ms`, smooth-scroll GPU p50/p95 `3.14/6.59 ms`, fast inertial fling GPU p50/p95 `3.09/6.31 ms` — 120 Hz compute budget). |
| M5 planned | Deliver host feature gates, the [companion extension repository](#extension-repositories), signed built-in packages, hot updates, durable script workflows, community extension loading, asynchronous hidden Git ref checkpoints, three-priority Git limits and standalone `octoii-pty` with native Program Status Protocol parsing. Add remote Harness launch over `octoii/exec/v1`, Workspace and Thread migration with durable advisories, Remote-SSH bootstrap and attach, and separately gated agentless `ssh.*` tools. Verify least privilege, target dependencies, replay, interrupted migration recovery, dirty-worktree decisions, guarded cleanup and both SSH paths through a `ProxyJump` fixture. |

M2.5 tests cover pack recovery and rollover, coalesced ref notifications, cold/hot cursor continuity, stale GC refusal, peer admission and credit under bulk load, and leased tool recovery. The UI gate exercises light and dark modes, font and accessibility preferences, UI and host module mocks, release dependency exclusion, and fixture replay.

Compare M3.5 Apple M4 Release `FrameTelemetry` to `4dd23be` and M3 `0.1.4`. Match the Retina 2560 × 1600 drawable, display and input rates, visibility and fixture. Report sample counts, whole-frame GPU p95, scroll presentation gaps, cold sidebar and right panel open/close p95, positive presentation timestamps during 121 software resize updates and ARM64 binary size. Record OS live resize separately when measured.

In M5, standalone `octoii-pty` parses the [Program Status Protocol (OSC 7501)](https://www.superlogical.com/rex/docs/build/program-status). Map wire `working` to Running, `blocked` to Needs You, and `idle`, `done` (finished) and `error` (failed) to Settled with distinct outcomes. Honor `clear` by removing the record. Treat reports as process status, without granting approval or changing durable execution authority.

### M4B workbench acceptance

Follow the [UI design](UI_DESIGN.md) for workbench layout, attention and interaction semantics.

1. **Static hot-path views.** Lift sidebar rows, bubbles, workbench toolbars, diff rows, approval cards and badges into `#[ui]` `.rodata` templates and attach static styles through the 8-byte `&'static CompiledStyle` pointer on ARM64. In the matched native Release fixture, target p95 dispatch-to-presentation below **20 ms** for right-panel opening and closing and below **25 ms** for a cold thread switch.
2. **Borrowed views and native split panes.** Use `ExternalTextSource` and `ExternalExtentSource` for diff, terminal and file previews. Use `octara-headless::Resizable` and `split_pane` for pane layout and delete manual splitter and slice-copy paths.
3. **Shared design and theme.** Remove redundant wrappers from `octoii-ui-core/src/design/` and reduce `theme.rs` to `ThemePack` and `ThemeTokenOverlay`. Complete the use of `Radius::Concentric` for nested surfaces and `HapticToken` for tactile feedback.
4. **Fast-scroll occupancy.** Use stable block-height indexes and Octara P1/P2 pre-mount priorities. Compare placeholder and empty-slot observations on the matched fast-scroll workload and verify a material reduction.
5. **Desktop shell and workbench.** Deliver the progressive workbench and three attention states with a smaller UI and desktop shell. Use the packaged `ShellHook` and align persistence around `App::export_persisted` and `RestartState`.
