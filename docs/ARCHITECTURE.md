# Octoii Agent-OS architecture

Octoii runs agents and commands as Procs in Sessions attached to registered Workspaces. A Session owns its canonical records and detached Inbox. The Proc kernel authorizes execution and tracks exact Proc instances. Clients consume authenticated entries, terminal streams, and Artifacts.

The Proc, volume, and terminal contracts build on [RFC-0001](rfcs/0001-agent-os-proc-kernel.md), [RFC-0002](rfcs/0002-siphon-slimming-and-state-store.md), and [RFC-0003](rfcs/0003-octoii-term-spec.md). The current headless service boundaries are defined in [RFC-0011](rfcs/0011-non-ui-architecture-overhaul.md) and [RFC-0011.1](rfcs/0011.1-kernel-slimming-and-dewindowing.md).

The Rust workspace uses edition 2024 and requires Rust 1.100. Its native presentation layer uses Octara 0.8.0. The daemon loads the frozen Siphon C ABI through a SHA-256-pinned SDK artifact.

Volume enrollment uses the v2 / suite 1 X-Wing roster and envelope format from `octoii-e2ee 0.0.2`. Native Exec peers use `octoii-tunnel 0.0.3` and require TLS 1.3 `X25519MLKEM768` before the Exec challenge. Ed25519 remains the peer and signing identity. Siphon still reports C ABI major 1 and takes a 32-byte X-Wing `recipient_seed`.

Octoii's initial RPC, Exec, identity, and record formats use version 1. The `octoii/rpc/v1` protocol identifier and the current frame and record signatures distinguish the baseline from development artifacts. Initialize a fresh profile for this baseline.

| Layer | Component | Responsibility |
| --- | --- | --- |
| 0 | `octoii-core` | Proc kernel, Gate, domain contracts, typed entries, and Artifact identity. |
| 0 | `octoii-protocol` | Portable RPC framing, process and terminal operations, and signed approval contracts. |
| 0 | `siphon-sdk` | Portable volume contracts and an optional adapter for the pinned native Siphon ABI. |
| 0 | `octoii-sandbox`, `octoii-script` | Local process isolation and descriptor-confined filesystem access, plus the bounded QuickJS VM as a separate leaf. |
| 0 | `octoii-term` (external) | Terminal emulation and PTY transport with an independently running holder. |
| 1 | `octoii-storage` | Scoped volume access, record-family versions, canonical store keys, and the shared record codec. |
| 1 | `octoii-exec-proto` | Peer execution frames, authenticated managed execution, and the dispatch journal interface. |
| 1 | `octoii-runtime` | Profile identity, injected credential stores, model connections, and authenticated Hub transport. |
| 1 | `octoii-client` | Authenticated UDS RPC, daemon discovery and launch, and scoped read-only volumes. |
| 2 | `octoii-daemon` | Independent resident with kernel authorization, execution, worktree, peer mesh, and automation services. |
| 2 | `octoii-host` | UI-independent session, terminal, Settings, and event controllers on one shared Tokio runtime. |
| 3 | `octoii-cli` | Operator commands and terminal transcript presentation through the client. |
| 3 | `octoii-ui` | Portable Octara surfaces over `octoii-host::app`. |
| 4 | `octoii-desktop`, `octoii-ios` | Native launchers that supply an application backend and start Octara's platform host. |

The daemon owns canonical Session writes. Its kernel applies validated deltas after durable acknowledgment. Siphon handles stay on the Store owner thread. Separate owners coordinate execution handles and peer grants. The daemon implements the dispatch journal with the storage record codec. The CLI and the headless host make direct authenticated requests. A host that directly opens a granted volume explicitly enables the native reader. iOS uses linked Siphon symbols from the pinned static archive. Secrets stay outside scoped reads and Blind Hub content reads.

The daemon groups authorization, Settings, and the Host catalog under `kernel_auth`. `exec` owns Proc execution and terminal bindings, `peer_mesh` owns peer transport and grants, `automation` owns schedules, and `store` owns encrypted persistence. `hub` distributes owned event snapshots, `worktree` manages isolated checkouts, and `rpc` exposes the authenticated socket. Large native fixtures live in the daemon's test-only support module. Workspace knowledge belongs in user-managed files.

The configuration loader reads `octoii.jsonc`, validates the three backend keys `mcp`, `triggers`, and `policy`, and publishes a snapshot through the authenticated control plane. Workspace policy can only narrow access and budgets. Approved workspace declarations bind to the reviewed content and workspace generation. [RFC-0012](rfcs/0012-three-layer-extensibility-and-plugins.md)

The resident tool registry serves CodeMode, authenticated clients, and the CLI. The four orchestration tools use the canonical Proc and Mailbox operations through strict typed requests. A spawn receipt identifies the durable starting generation while the resident owns driver admission and checkout setup. MCP connections bind to the caller and the current checked configuration, and transport credentials stay in local custody. The schedule targets are Notify, Wake, and Spawn. Declared triggers reuse that durable scheduler and the existing Proc launch path.

Durable CodeMode is the production QuickJS entry point. CodeMode journals a run in its Session before evaluating, records call intent before effects, and stages each settlement batch before resuming QuickJS. The terminal entry and journal deletion commit together. Restart recovery resumes verified effects under the original Proc's authority. If the owner is unavailable, a builtin-only run can still replay its recorded settlements and report unknown in-flight effects. New effects require a currently authorized Proc. Tool approvals bind the exact call and Proc generation, plus the current policy on each affected Workspace.

The kernel represents a parked Agent as `Waiting` and retains its verified driver admission. It validates direct-child wait sets, checks a full cascade against each target's current authority before staging any stops, and charges turn and cost usage to the Proc and its ancestors in one transaction. An authenticated Proc with send authority may address another Proc across Sessions through a structured Mailbox envelope. The envelope identifies its sender and binds any artifacts to the destination Session. Raw input keeps its Session and access checks. [RFC-0013](rfcs/0013-multi-agent-orchestration-and-mailbox.md)

The orchestration protocol defines the inputs and read-only projections for the four Proc tools. The Session Mailbox carries queued messages, scheduled wakes, approved inputs, and lifecycle notices. Its big-endian sequence and high-water mark advance in the same leased head commit as the envelope. Turn admission consumes an exact batch alongside its durable dispatch reservation. A reopened Builtin Proc can reattach its verified driver for pending mail. A child Agent that completes a turn remains reusable, and its parent receives a typed completion notice when it has not already heard from the child. [RFC-0013](rfcs/0013-multi-agent-orchestration-and-mailbox.md)

Worktree leases bind the exact Proc generation, host, Workspace registration, and owned checkout inode. Git prepares the reserved branch outside the execution guard. Productive child checkouts can be retained with a patch for the parent's Session. Explicit Stop and lease expiry reclaim verified checkouts. [RFC-0013](rfcs/0013-multi-agent-orchestration-and-mailbox.md)

Browser automation lives in the independent `octoii-browser` MCP server. On macOS and Linux, the daemon discovers the v0.0.4 sibling at startup and projects it into the active MCP declarations when the effective configuration leaves `mcp.browser` undeclared. The resident tool registry uses its existing Gate and policy checks. Each managed seat confines the Host backend to an outer sandbox with a `0700` scratch directory, a loopback proxy and read and execute access to the selected browser runtime. Chrome Headless Shell fits the managed policy on both platforms. [octoii-browser](https://github.com/octoii-works/octoii-browser)

The daemon binds a managed connection to its caller, configuration, and Session owner. Cascade stop sends `close_session_tabs` to the connections of the authorized stopped Proc instances. Session cleanup, configuration invalidation, and daemon shutdown retire connections and reap their child processes. Each managed sidecar inherits one endpoint of a daemon-created Unix socketpair. The daemon correlates replies by request ID and routes audit and screencast events through bounded queues. Human-authenticated RPC alone carries external passkey material, with zeroizing request, reply and frame buffers.

On Linux, Landlock scopes signals to the managed sandbox and limits TCP binds to ephemeral ports. Managed seccomp permits anonymous socketpairs and TCP while blocking pathname Unix sockets and chmod. The browser can enumerate procfs directories and read specific system font and PCI metadata. On macOS, Seatbelt confines any Google Chrome singleton socket to Chrome's exact system-temp prefix and scopes Chrome's Mach registration. The managed profiles leave workspace, home directory and Keychain access unavailable.

Synced Home projects bounded UTF-8 files between `~/.octoii/home/` and the encrypted Catalog namespace `files/v1/`. Each host tracks its last synchronized revision locally. Concurrent edits produce a conflict file, and deletions leave a tombstone. Shared Skills, Agent profiles, and configuration load before local overrides. Workspaces can supply Markdown overrides and tighten policy. Workspace MCP and trigger declarations require approval.

`session.search` queries the resident's disposable index of committed User and Assistant transcript messages. The Gate checks Session and Proc read authority before a result can include a snippet. Synced Home seeds a Markdown memory Skill and an Auto-Dream trigger template. New Agents freeze the first 150 lines and up to 8 KiB of `memory/MEMORY.md` after their static instructions, tool definitions, Skills, and role. Recovery loads the original Proc snapshot. The regular trigger scheduler runs Auto-Dream when the operator adds the template to active configuration. [RFC-0014](rfcs/0014-synced-home-and-userland-memory.md)

The host renders terminal output through a portable VT parser. Control requests bind the exact Proc, Session, attachment generation, and owner epoch for an authenticated terminal feed. The daemon owns PTY processes and native holders. Layout and rendering belong to client applications.

The shared UI mounts an `AppShell` with an injected `AppHost`. Octara owns the scope tasks that wait for Tokio watch updates. Closing a surface retires its subscriptions and releases its Session and Proc handles.

Run `cargo run -p octoii-desktop --locked -- --fixture` for the deterministic fixture. The desktop launcher uses the provisioned operator bearer for local mode and connects to the running resident. Select the profile with `--data-dir PATH` or `OCTOII_HOME`. The default profile directory is `~/.octoii`. macOS may ask for access to the operator Keychain item on the first desktop launch.

The iOS crate exports a fixture-backed `startup` entry for the Octara 0.8.0 bundler and accepts an injected `AppHost` through `definition`. Run `octara run ios -p octoii-ios --simulator` with the 0.8.0 CLI to launch the fixture on a configured simulator. [RFC-0017](rfcs/0017-headless-ui-host-model-and-protocol-deltas.md)

The installed binaries are sibling `octoii` and `octoii-daemon`. The resident provides `serve` and the independently running terminal holder. On macOS, the CLI owns its bearer and the resident owns the Host secrets. A one-time provisioning pipe gives the resident enough information to persist a verifier. Linux uses the injected service credential store.

The supported Linux baseline is **6.12 LTS or newer**, including 7.0+. Older kernels retain limited support based on their available isolation facilities. Whole-group restart recovery requires verified pidfd group signaling, which is available from 6.9. On older kernels the operation returns `Unsupported`. Live children and authenticated terminal holders can still clean up their owned groups.

Local and remote execution authority is checked at dispatch. Remote execution additionally needs an authenticated peer route, a host grant and a signed origin fence bound to the receiver and current Session lease. The cross-host recovery and workspace migration gates are specified in [RFC-0001](rfcs/0001-agent-os-proc-kernel.md).

See [tools](TOOLS.md) and [provider adapters](HARNESS.md) for authenticated operations. [UI design](UI_DESIGN.md) describes the native presentation direction. `tools/check_layers.py --slice3-exit` checks dependency direction, portable targets, clock and record codecs, module conventions, and source size. It also rejects the retired browser, window, and dedicated memory subsystems.
