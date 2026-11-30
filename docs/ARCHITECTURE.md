# Octoii v4 architecture

Octoii is a local-first, end-to-end encrypted personal AI OS and progressive multi-Harness workbench. An unbound thread opens as a simple personal conversation. Binding a Workspace or an external coding Harness reveals account and model selection, Worktree and Branch controls, resizable Diff, file tree, terminal and preview panes, and trusted prompts through `SecuritySurface` as supported by the binding. Devices share durable conversation state and can resume work under a verified lease. The native UI reads committed state locally and uses separate command and live-event channels.

This document specifies the **v4 target**. The implementation baseline is `1f2bbbe` after M1 and M2. That baseline uses Siphon `v0.0.1` at `c46bd85` and Octara `0.0.12`. It already has native durable turns, signed approvals, a separate Secrets scope, checkpoint rewind, NodeHost scheduling, incremental projections, and an opt-in read-only control plane. The dependency manifests and lockfile describe the current build. [Harness architecture](HARNESS.md) owns adapter, account and delivery contracts. [Tools and extensions](TOOLS.md) owns the registry, execution surfaces and extension contracts.

Each milestone replaces the schemas, protocols and implementations it supersedes. The v4 cutover uses fresh profiles and a single contract for each storage format and wire lane. Compatibility readers, fallback protocols and dual writes are outside the design.

## 1. Dependency coordinates

| Layer | v4 coordinate | Ownership |
| --- | --- | --- |
| Storage and execution | `siphon v0.0.1` at `96d4a655c98b105c455847258710c194a1ac6f2b` from `ssh://git@github.com/devxiyang/siphon.git` | PackStore, authenticated scope snapshots, durable turns, leases, E2EE coordination, scheduler, sync, Hub and sandbox |
| UI and platform | `octara* 0.1.4` at `ad21f03f07530d44655571422f5ca78924847b1f` from `ssh://git@github.com/devxiyang/octara.git` | Reactive and retained UI, layout, text, native drawing, Inspect and platform modules |
| Cryptographic contracts | `octoii-e2ee 0.0.1` on crates.io | Device identity, rosters, signed requests and approval envelopes |
| External capability surfaces | `octoii-durable 0.0.1` on crates.io | Contract, object and server components for authorized HTTP, SSE and MCP projection |
| Peer transport | `octoii-tunnel 0.0.2` on crates.io | Key-addressed QUIC and direct, ICE and relay paths. Enable `e2ee` where roster admission is needed. |
| Model integration | `octoii-ai 0.0.2` on crates.io | Model catalog, multimodal vocabulary, credentials, usage and provider drivers |
| Deterministic JavaScript | QuickJS-NG `v0.18.0` | JIT-free VM embedded only by `octoii-script` for bounded, replayable execution, including on iOS |

Consume the private engines by Cargo Git tag with exact revisions in `Cargo.lock`. Use `tag = "v0.0.1"` for Siphon and `tag = "0.1.4"` for Octara. Select the Siphon preset per host with `default-features = false`. The Rust baseline is edition 2024 and MSRV 1.100.

## 2. Layer boundaries and native topology

Five orthogonal primitives define the system.

| Primitive | Authority |
| --- | --- |
| Siphon | Durable state, event cursors, leases, synchronization and event-driven wakes. |
| Octara | Native presentation, input, accessibility and platform services. |
| `octoii-script` v2 + `Registrar` | One deterministic execution engine and one typed registry for CodeMode, durable workflows and script extensions. |
| `OctoiiNative` + optional `harnesses` | Native and external agent drivers share the durable thread model. The `harnesses` feature controls which hosts link external adapters. |
| Privacy and trust boundary | Device and scope authority, `SignedApproval`, isolated `Secrets` and host-owned `SecuritySurface`. |

- `octoii-core` owns product schemas and agent rules. Shell AST policy lives in `octoii-shell`. The model vocabulary and provider protocols come from `octoii-ai`.
- `octoii-runtime` owns the embeddable `?Send` execution node, scope authority, workspace policies, tool preparation and the shared `execute_op` dispatcher. It runs on the host's local executor. Native execution uses Siphon directly.
- `octoii-daemon` owns long-lived host services, the local UDS listener, the sole desktop PackStore writer, native peer endpoints, workspace and PTY serving, webhooks and optional external capability projections. Closing the desktop window leaves daemon work running.
- `octoii-client` owns `RuntimeHandle`, `RuntimeOp`, `RuntimeReply`, `RuntimeEvent`, direct `TokioPackReader` projection and the local client transport. Desktop and CLI obtain committed state from the pack. IPC carries commands, live events and refresh notifications. Mobile uses the same contract with an embedded backend.
- The native command path stays direct. The optional external HTTP/SSE/MCP boundary attaches to the same authenticated scopes and event cursors. It may use `siphon-octoii-bridge` for external adapter work. It starts only when configured, with separate authorization.

The shared UI has a four-crate DAG. Arrows point to a dependency.

```text
octoii-ui ──────────► octoii-ui-core ──► octoii-client / octoii-core
    ├─► octoii-ui-views    ─────┘
    └─► octoii-ui-settings ────┘
```

`octoii-ui` assembles the conversation, sidebar, composer and window. `octoii-ui-views` owns the workspace panel, durable cards and rendering for each view kind. `octoii-ui-settings` owns preferences, integrations and automations. `octoii-ui-core` owns the state bridge, design semantics and platform interfaces. AppKit, UIKit and OS module registration stay at the host entry point.

The external adapter layer ships in the independent open-source `octoii-works/octoii-harness` repository. The optional `harnesses` Cargo feature is the only integration into Octoii execution hosts. Desktop and development hosts opt in. iOS, `preset-cloud-node` and `preset-edge-hub` default to off, with the adapter dependencies and subprocess code absent from their binaries. `octoii-core` keeps lightweight pure-data contracts such as `DriverKind`, `DriverBinding` and `HarnessInstanceDescriptor` independent of the feature. Authorized iOS and keyed cloud clients can still inspect, approve and request work from a feature-enabled host such as a Mac Studio over `octoii/exec/v1`. A blind edge Hub retains ciphertext-only authority. See [Harness architecture](HARNESS.md).

## 3. Scopes, durable work and checkpoints

| Scope or namespace | Contents and authority |
| --- | --- |
| `Catalog` | Thread summaries, registered workspaces, paired devices, provider and MCP settings, preferences, project grants and non-sensitive descriptors of `HarnessInstance` accounts. Contains references to credentials. |
| `Secrets` | Separate personal scope for `secret/<key_id>` records. Use Siphon `FramingProfile::HighSensitivity` with compression disabled and Padmé padding. Catalog can retain compression independently. |
| `Thread` | `ThreadMeta`, fenced `state`, native `e/<seq>` stream, durable views and artifact manifests, indexes, scratch memory, and per-script checkpoints. `ThreadMeta` records the selected `DriverBinding`. The thread owns its monotonic `ProviderHandleChain`, lease and roster context. |
| `Memory` | User memory and reusable skills under their own scope policies, with local indexes for search. |

M2.5 introduces the final `ThreadMeta`, `Catalog` and `Registrar` schemas together. `Catalog` carries the synced descriptor of each `HarnessInstance`. The owning host keeps the private profile. `Registrar` carries `ToolExposure` and typed `ToolAccess` on every registration. Cross-thread dispatch and `CreateWithHandoff` use one `Handoff` with free Markdown `narrative` and optional source cursors, zero-copy references and `output_schema`. The [handoff contract](HARNESS.md#handoff) defines how recipients resolve anchors on demand. Later milestones activate these capabilities against the same schemas.

`AgentMachine` is the product `DurableHandler`. It uses `TurnCx` for on-demand reads, stages rows and directives, and receives the actual one-based sequence from `emit`. Siphon commits the state transition, event appends and derived work atomically under the current lease. `ReadScopeCx` reads verified views of committed or retained state without acquiring a writer lock.

Use orthogonal capabilities in product interfaces. `DurableReader` reads verified state, `RetainedScopeReader` accesses retained roots, `DetachedScope` handles detached operations and `ArchivableScope` provides the fenced storage operations needed for archival. Select the smallest trait at each call site. The concrete five-parameter `Scope<C, R, A, K, W>` belongs at backend construction or an adapter with a genuine backend need.

A device holding a foreign lease's verified head can post a native detached signal. The lease holder drains it through Siphon using idempotent signal identity and acknowledgement. An expired lease forces renewed authority. Interrupted effects are persisted as interrupted and reconciled with the executor before any retry.

Every turn pins its starting checkpoint. Retention uses `CheckpointRetention::keep_latest` on canonical commit epoch and sequence. Product rewind publishes a forward fenced commit that restores content and model context and appends an audit event. Event history remains immutable. It preserves current configuration, grants, alarms and pending inputs, and rejects conflicting active work. GC keeps retained roots and their application-owned blob capabilities reachable.

### Workspace identity and migration

Threads, Grants, project memory and Artifacts refer to the project only by its opaque `workspace_id`. `Catalog/w/<workspace_id>` owns `host_bindings: Map<DeviceId, HostCheckout>`. Each `HostCheckout` records `root_path`, optional `git_common_id` and `state`. Resolve absolute paths on the owning host at execution time. A path in a binding is location data and conveys no authority.

`workspace.relocate` validates checkout identity and atomically changes the binding for the current device after any requested local file move completes. `workspace.migrate` transfers Git state through a `git bundle` and, when selected, an uncommitted diff patch. Transfer Git state only. The target verifies and stages the checkout before a fenced Catalog commit adds its `HostCheckout`. Source and target can coexist under the same ID. Historical Threads, Grants, memory and Artifact associations retain that ID throughout.

`OctoiiNative` resolves the updated binding transparently. An affected external `DriverBinding` enters `NeedsHandoff { reason: WorkspaceRelocated }` because the provider indexes its session by `cwd`. The host fences dispatch against a stale checkout. The next send follows `CreateWithHandoff`; the old `~/.claude` and `~/.codex` session directories stay intact. See [Workspace lifecycle](TOOLS.md#workspace-lifecycle) and [Harness migration](HARNESS.md#in-place-migration).

### Thread continuity

Moving the same task to a worktree, workspace, host or profile keeps its original `Thread` Scope and event cursor. Commit the new binding and an audit event, advancing `ProviderHandleChain` in place when the execution binding changes. A native host move uses a Siphon lease handoff. An external host or profile move starts the verified continuation on the destination and retains the predecessor handle for lineage. `thread.move` recomputes project authority from the destination Workspace's `Grants`.

Use `thread.fork` for parallel exploration and `thread.merge_back` to bring its result into the original Thread. These operations preserve branch lineage and independent event histories. [Thread migration tools](TOOLS.md#thread-migration) defines the operation boundaries and dirty checkout choices.

### Durable advisories

The Siphon commit that records a successful migration also records a durable `Advisory` in the authoritative Catalog or Thread Scope. `MigratedSourceRetained` records the retained source directory or worktree. `NeedsHandoff`, `RateLimitRecovered` and `StaleWorktree` use the same model for their own state changes. One advisory identity and status feed both the Octara projection and agent tool results. Authorized `workspace.list` and `thread.list` reads return the same records as `advisories`.

Octara presents lightweight actionable bars or cards. A retained-source advisory offers **View old directory**, **Keep** and **Safe cleanup**. Migration leaves the source on disk. Cleanup is a separate, explicitly confirmed host action. The owning host revalidates the recorded checkout, checks for uncommitted changes and unpushed commits, and refuses deletion if those checks fail or another active binding still needs the source. The action updates the durable advisory, so both UI and Agent see the same outcome. [Advisory responses](TOOLS.md#advisory-responses) defines the agent flow.

### Product execution and tool authority

- `octoii-ai` supplies model capabilities, context limits, usage and typed text, file and image inputs. The product chooses when to compact. Model context and reviewer context read the active window. Compaction preserves tool-call/result groups and the initiating input of active work.
- The microkernel owns the `thread`, `memory`, `view`, `artifact`, `schedule`, `secret` and `workspace` syscall families. `NativeDefault` holds the native coding primitives. First-party and community integrations live in user space and share the same `Extension`, `Registrar` and `extension.toml` contract. [Kernel syscalls and extensions](TOOLS.md#kernel-syscalls-and-extensions) defines the family boundaries and discovery rules.
- An approval decision is tied to the exact pending request, signer, scope and active epoch. Remote managed execution additionally verifies an approval for the exact canonical command digest and effect identity at the execution host. Persistent grants can change policy for later actions. They cannot serve as an epoch-bound execution signature.
- `Extension` also supplies context tellers, providers and workspace hooks through narrow host services. `octoii-ext-std` holds the portable built-in tool layer. `octoii-shell` owns shell AST analysis.
- `octoii-script` v2 uses one VM and one checkpoint/replay contract for single-turn CodeMode, multi-day workflows and cross-platform script extensions. It keeps a resident VM on the hot path and restores suspended or transferred work from `ScriptCheckpoint` under the current lease. Siphon schedules durable wakes. [Script execution](TOOLS.md#script-execution) defines memory and step metering, rolling continuation, deterministic imports, progress and cancellation.

### Extension repositories

| Class | Repository and dependency boundary |
| --- | --- |
| A · Native host integrations | Keep native tools and host adapters in private `crates/octoii-ext-host`. Gate them individually with `ext-preview`, `ext-os-desktop`, `ext-os-mobile`, `ext-ssh`, `ext-device` and `harnesses`. Each target selects only the features it supports. Cloud nodes and iOS have no desktop dependencies. `harnesses` attaches the independent driver adapters under the host policy described above. |
| B · Protocol and API integrations | Publish `octoii-works/octoii-extensions` under MIT OR Apache-2.0 and accept community pull requests there. The repository depends on neither Siphon nor Octara. Packages use the public `extension.toml` contract, QuickJS-NG or MCP, opaque `SecretRef` and a closed `capabilities` set. `forge`, `issues` and standard `workflows` live here. |

Bundle high-use Class B packages as signed built-in extensions. Verify the package signature and locked content hash before activation. Hot updates use the same package and capability checks as community installs. All extensions register through the same [tool contract](TOOLS.md#user-space-integrations).

## 4. Pack storage, history and sync

### Pack journal and incremental projections

The v4 storage baseline is Siphon's 4 KiB-aligned unified PackStore journal and `SIPHMNF3` manifest, with aligned `NodeCache` reads. Journal rollovers and notification coalescing are normal. Open a fresh development profile for format cutovers. Back up an existing profile before any explicitly authorized reset.

A ref notification wakes the read side. Refresh the pack and advance from the last verified snapshot to the observed canonical head with `ScopeReader::snapshot_advance`. Siphon loads a journal suffix when the snapshots share the correct base. Rollups, key rotation and other incompatible bases receive a separately verified view. A notification may cover several commits, so apply the available keyed deltas in verified order or rebase to the latest verified snapshot on reset. Compare ref coordinates and reject rollback or divergent same-position heads.

Siphon's key-only DeltaRing and RadixTree prefix watches select changed keys. The client reads values from the corresponding verified snapshot and publishes structurally shared projections. After lag, rebuild the affected projection with its bounded history window and device-local focus intact. Keep the selected, running and approval-pending scopes warm. The current idle budgets are ten on desktop and three on iOS.

### Cold events and blob reachability

Thread events retain logical sequence numbers across physical tiers. Over a long-session threshold, use `archive_events` under the active lease to move a bounded cold prefix. Choose the cursor so that the tail and the product's required hot window remain available. Siphon seals the prefix as encrypted `siphon-db::Blob` segments and publishes the segment index and hot-row pruning in one CAS. Retry a stale archive against a fresh snapshot and verified lease.

`read_latest_events` serves the hot tail. `read_events_range` spans hot rows and archived segments when an earlier page is requested. The default transcript projection remains bounded at 48 turns or a span of 256 event positions. Older pages load on approach, and viewport anchors keep their logical event and block identity across archive or journal compaction. Remote blobs and evidence remain capabilities and can be loaded lazily.

Local online GC uses Siphon's pack mark and sweep on a verified ref epoch. Include native hot and cold roots, retained checkpoint and branch roots, application blob capabilities, in-flight transfer pins and any admitted work whose payload has not reached its final product rows. A change to the root view fences a stale sweep.

A blind Hub holds ciphertext and signed metadata. A trusted authorized key holder periodically computes an admin-signed `ReachabilityDigest` with a BinaryFuse filter from a complete graph and the committed view of the canonical and retained detached heads. The Hub validates scope, roster authorization, nonce and exact view before collection. An incomplete graph, stale view or uncertain application reachability defers collection. BinaryFuse false positives retain extra chunks.

### Three peer lanes

Advertise three ALPNs on one `octoii-tunnel` endpoint. Admission uses `E2eeAuthorizer` and a verified `DeviceRoster`. A connection identity is authenticated once, and each request still requires scope and operation authorization. Roster revocation invalidates sessions and grants.

| ALPN | Class | Responsibility |
| --- | --- | --- |
| `siphon/sync/v1` | P0 | Siphon control frames, lease and ref coordination, interactive sync and live-signal routing. Keep pending control deliverable under bulk load. |
| `siphon/sync-bulk/v1` | P2 | Siphon bulk graph and snapshot transfer using Credit backpressure. Require explicit peer authorization in both directions for the scope and enforce the receiver's resource limits. |
| `octoii/exec/v1` | Product execution lane | Workspace and split PTY operations, leased managed effects and attach, poll, cancel and reap. Verify a live device lease and exact-operation `SignedApproval` for protected execution, and retain the execution journal across host recovery. |

The exec host binds a request to the device-local workspace registration, signed scope and active epoch. A synced path advertisement has no local execution authority. Managed effect identity supports safe attachment to existing work. Its authoritative execution journal enables reconciliation, and visible execution results are written back to the originating thread's `e/` stream under its valid lease.

M2.5 deletes `octoii/hub/v1` and the old workspace RPC from the M2 baseline. These three ALPNs are the complete v4 peer surface. The optional signed loopback read-only HTTP/1.1 control plane remains a separate application service. HTTP/3 remains contingent on an upstream server API and its own acceptance.

### SSH access

**Remote-SSH** complements `octoii-tunnel` for company development machines, GPU hosts, ephemeral VMs and targets reached through a bastion. Use the local OpenSSH client with `~/.ssh/config`, `ProxyJump`, host-key verification, and `ssh-agent` or hardware-backed keys. Over SSH stdio or Unix socket forwarding, automatically attach to an existing user-owned `octoii-daemon` or bootstrap a single-binary daemon in the remote user's directory. The host requires an existing SSH route and user-level access. Octoii opens no additional inbound ports and needs no root access or preinstalled daemon.

The SSH tunnel carries the same authorized workspace operations and `octoii/exec/v1` request contract. It adds no peer ALPN or separate workspace RPC. Keep Octoii's device, scope, lease and operation checks after SSH authentication. Remote-SSH exposes Workspace, Worktree, Diff and PTY normally. External Harness execution is available when the remote daemon is built with `harnesses`.

**Agentless SSH** serves registered operations hosts, including bastions where a daemon binary cannot be uploaded. This path runs explicitly authorized `ssh.*` operations through a feature-gated host tool. It does not install a remote daemon or confer Octoii workspace privileges. See [Agentless SSH tools](TOOLS.md#agentless-ssh-tools) for operations, credentials and approval policy.

## 5. Native scheduling and telemetry

Multiplex local scope work through Siphon's native NodeHost and NodeScheduler. Keep lease and wake coordinates in the compact scope metadata and store live engines in the sparse side table. A committed ref or verified notification makes a cold scope warm. Activate when work is runnable and authority is available. On quiescence, release idle resources, retain the next authoritative wake, and return to cold. Shutdown drains active work and closes transport resources.

Use the three BEAM-style MLFQ service classes. P0 handles interaction, lease and control. P1 handles effect progress and due alarms. P2 handles background sync, cold archive and GC. Bound work per dispatch and use scheduler slack for eligible background timers. Lease fences and required deadlines use their authoritative times. Maintenance uses bounded batches so the host can service interactive work between batches.

Emit typed counters and timing edges through Siphon's `MetricsSink`. Use the no-op sink by default so disabled telemetry needs no event allocation or dispatch. Cover scope transitions, class-specific queue progress, credit and backpressure, archive publication and GC outcomes. Keep credentials, signed material, tool payloads and decrypted text out of metrics.

## 6. Native presentation and design system

The transcript mounts one active viewport per window. Render durable and streaming Markdown as block-keyed rows with Siphon cursors, Octara virtual lists, `DocumentCache` and `ExtentCache`. Scroll and text selection resolve against stable row and block identity. Drafts and editor caret recall are UI-local. Follow-ups remain durable in the inbox. Use the native live lane for transient execution progress and durable events for committed history.

Desktop and mobile share three attention states. **Running** covers active work and unsettled background continuations. **Needs You** takes precedence when a request blocks on an approval, credential or answer. All such decisions resolve through the host-owned `SecuritySurface`. **Settled** means the turn and its tracked follow-up work have settled, with the outcome still available in the thread. The UI derives these states from runtime progress, durable requests and settlement events.

- **L0 typed styles**. Delete `tw!()` and redundant wrappers in `octoii-ui-core/src/design/`. Prefer short typed `Styled` methods and static `CompiledStyle` references for reusable styles. On the 64-bit target a static reference occupies eight bytes. Layout, visual and text styles use their independent `LayoutStyleId`, `VisualStyleId` and `TextStyleId` pools.
- **Themes**. Build ChatGPT Light and Dark defaults through `ThemePack`, scoped `ThemePatch` and `ThemeTokenOverlay`. Keep `codex-theme-v1` import and export at the settings boundary. Resolve colors with `OklchColor` and validate perceptual contrast with APCA. Use `MotionToken` and spring settings for motion, `Radius::Concentric` for nested chrome, and expose `Density::{Compact, Default, Comfortable}` in Appearance.
- **Materials**. Use Liquid Glass `GlassChrome` for persistent chrome such as the sidebar. Use `GlassRegular` for the command palette, popovers and Inspector. Transcript reading areas, code and diff content use an opaque `Surface` or `Solid`. Resolve opaque colors when the host or reduced-transparency setting requires it. Respect reduced motion independently of transparency.
- **L1–L3 components**. Mark static skeletons with `#[ui]` and structure fixed children as tuples where helpful. Use Octara's eligible static subtree promotion. Compose Fluent `octara-kit` builders with `Styled` and `IntoView` for navigation, data views, settings, command palette and overlays. Use `Sortable<K>`, `Swipeable` and `Resizable` for the matching interactions and retain keyboard and accessibility semantics. Keep product-specific components, such as thread rows and the approval dock, in Octoii.
- **Borrowed SPI**. Adapt immutable revisioned source chunks to `ExternalTextSource` for long diff, file preview and terminal content. Supply the application-owned row and column index through `ExternalExtentSource` where applicable. Provide stable UTF-8 boundaries and monotone finite offsets for a frame. Read visible ranges without cloning a second full document or extent index.
- **`SecuritySurface`**. The host owns and composes approval cards, credential entry and trust indicators in an exclusive presentation layer. Content, theme patches and extensions cannot restyle, replace or draw over it. The host supplies accessibility and authentication. Ordinary workbench chrome remains themeable.

## 7. Privacy and platform modules

Three boundaries protect credentials and high-risk operations.

1. **Durable vault.** The isolated Secrets scope encrypts API keys and OAuth credentials under its own authority and `HighSensitivity` framing. Resolve values by capability in the runtime. Catalog, ordinary projections, logs and external endpoints expose references and non-secret metadata.
2. **Device custody and confirmation.** Put the local device master key behind `octara-secure-store` in a supported host and isolate the native OS adapter from shared UI. Use `octara-biometrics` for sensitive reveals and high-risk `SignedApproval` confirmation. When unavailable, surface the capability and apply the host's explicit authenticated alternative or deny the operation. A presence check authorizes a local operation. The downstream executor still verifies the signed scope, command, epoch and signer.
3. **UI disclosure.** Keep API keys, OAuth tokens and vault values in `Redacted<T>` across UI state and module boundaries. Unwrap only inside `SensitiveCx::with` for a named operation and reviewed destination. Ordinary formatting and serialization redact the wrapper. Never copy an exposed raw value into semantic labels, Inspect, `.octara-repro`, screenshots, logs or telemetry. Scope the sensitive editor and reveal surface, and test artifact exports with sentinel credentials.

Desktop host integration uses `octara-notifications` for permission, presentation and trusted action deep links and deletes `apps/octoii-desktop/src/macos/notifications.rs`. `octara-desktop-shell` supplies `UpsertTray`, `RegisterGlobalHotkey` and opt-in `SetLaunchAtLogin`. `octara-network` supplies reachability hints for offline UI and reconnect scheduling. Treat connectivity as advisory. The device roster, lease and signed request contracts remain authoritative.

Set native entry points, module settings, privacy usage descriptions and resource declarations in `octara.toml`. Delete the hand-written `.app` assembly scripts and build with `octara bundle`. Register platform backends only in the matching host. Use module mocks in deterministic UI tests. Make `octara-devtools` debug-only and check release builds for its absence. Record at least one redacted `.octara-repro` fixture and verify bit-identical headless replay.

## 8. Deployment matrix

| Form | Runtime and storage | UI and transport |
| --- | --- | --- |
| Desktop macOS | Resident daemon with `siphon/preset-desktop`. Desktop and CLI read the local pack and use a Unix socket for commands. | AppKit and Metal, optional native desktop modules. Closing UI leaves leases and background work with the daemon. |
| Mobile iOS | Embedded runtime with `siphon/preset-mobile`, bounded projections and lazy attachments. Workspaces can execute on authorized peers. | UIKit and Metal, `octara/preset-mobile` in the host graph, mobile navigation and secure modules. |
| Headless CLI and native host | CLI uses the resident writer for mutations. Automation and tool hosting stay with the daemon or an explicitly embedded runtime. | Direct local pack reads and typed IPC. The optional external capability service is separate. |
| Linux or cloud node | `siphon/preset-cloud-node` with explicit tenant, storage and execution authority. | Headless peer, workspace and sandbox host. Desktop UI is an independent client. |
| Remote-SSH host | User-owned daemon bootstrapped or attached over an existing OpenSSH route. Enable `harnesses` on the remote build when needed. | The same workspace and exec contract over SSH stdio or Unix socket forwarding. |
| Agentless SSH target | Existing SSH service on an explicitly registered host. The originating tool host owns authorization and the durable record. | Optional `ssh.*` operations over OpenSSH. No remote Octoii install is required. |
| Blind relay or edge Hub | `siphon/preset-edge-hub` with an isolated ciphertext backend. Admin-signed reachability and verified refs govern maintenance. | Opaque transport and Hub operations only. No device master key or workspace execution authority. |
| Web/MCP consumers | Authorized capability projection of the same scope and cursor model. Treat remote implementation as separately gated. | Web may use an appropriate Octara host preset. MCP and SSE use the optional daemon capability surface. |
| Deterministic simulation | `siphon/preset-dst`, mock providers, virtual time, explicit faults and replay. | Headless Octara fixtures and typed test modules verify projection and interaction. |

Apple deployment baselines are macOS 15.4 and iOS 18.4. Apple UI targets use the direct Metal graph with no `wgpu`, `naga` or `winit` by default. Check this against the actual target dependency graph. The iOS library gate does not certify a shipped mobile app.

## 9. Delivery and verification

| Milestone | Scope and commit gate |
| --- | --- |
| M1 complete at `0ee03c8` | Durable turns, typed signed approvals, native inbox read, independent Secrets scope, fenced checkpoint restore and retirement of `octoii-edge`. |
| M2 complete at `1f2bbbe` | Native lifecycle and expiry scheduling, client DeltaRing projection, online local GC and opt-in signed HTTP/1.1, SSE and MCP reads. |
| M2.5 planned | Align Siphon Phase C (M7 and M8) at `96d4a65`. Deliver the aligned pack format, `snapshot_advance`, cold archive, blind Hub GC, three peer lanes, orthogonal traits, MLFQ and `MetricsSink`. Cut over directly to the final thread, catalog and registry schemas. Run locked workspace tests including the control plane, strict Clippy, fmt, diff and client/runtime iOS checks. |
| M3 planned | Move to Octara `0.1.4` at `ad21f03f`. Deliver typed styles, Liquid Glass, Fluent controls, progressive workbench chrome, `SecuritySurface`, privacy, native modules, debug replay and `octara bundle`. Run workspace tests, strict Clippy, fmt and diff, iOS checks for all four UI crates plus client and runtime, 11-screen review and Apple M4 `FrameTelemetry` acceptance. |
| M4 planned | Publish `octoii-works/octoii-harness` and integrate it behind `harnesses`. Deliver isolated multi-account instances, `Handoff`, CodeMode-over-MCP, `octoii exec` and the core syscall operations. Verify feature-off dependency exclusion, continuation and delivery recovery, and equivalent tool authorization across entry points. |
| M5 planned | Deliver host feature gates, the [companion extension repository](#extension-repositories), signed built-in packages, hot updates, durable script workflows, community extension loading, asynchronous hidden Git ref checkpoints, three-priority Git limits and standalone `octoii-pty`. Add remote Harness launch over `octoii/exec/v1`, Workspace and Thread migration with durable advisories, Remote-SSH bootstrap and attach, and separately gated agentless `ssh.*` tools. Verify least privilege, target dependencies, replay, interrupted migration recovery, dirty-worktree decisions, guarded cleanup and both SSH paths through a `ProxyJump` fixture. |

M2.5 tests cover pack recovery and rollover, coalesced ref notifications, cold/hot cursor continuity, stale GC refusal, peer admission and credit under bulk load, and leased tool recovery. M3 tests exercise light and dark themes, density and accessibility preferences, UI and host module mocks, release dependency exclusion, and the fixture replay.

M3 also records a native M4 Release `FrameTelemetry` comparison against `4dd23be`. Use the same Retina 2560 × 1600 drawable, display and input rates, visibility and fixture for both builds. The baseline GPU p95 for steady heavy-thread scrolling is **16.90 ms**. Include the full scroll traversal, packet merging, placeholder occupancy, cold and warm thread switching, right panel opening and closing, and the 121-update resize case. Separate software-driven resize from OS live resize. Report sample counts, frame cadence, GPU and presentation stages and ARM64 binary size. Treat performance as an acceptance measurement.
