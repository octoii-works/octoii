# Octoii Agent-OS architecture

Octoii runs agents and commands as Procs in Sessions attached to registered Workspaces. A Session owns its canonical records and detached Inbox. The Proc kernel authorizes execution and tracks exact Proc instances. The UI composes Blocks independently of the executing Proc.

The current contracts are defined in [Proc kernel RFC](rfcs/0001-agent-os-proc-kernel.md), [state store RFC](rfcs/0002-siphon-slimming-and-state-store.md), [terminal RFC](rfcs/0003-octoii-term-spec.md), and [display RFC](rfcs/0004-octara-display-server.md).

The Rust workspace uses edition 2024 and MSRV 1.100. The UI and native host use `octara* 0.7.0` from `crates.io`. The daemon loads the frozen Siphon C ABI through a SHA-256-pinned SDK artifact.

Volume enrollment uses the v2 / suite 1 X-Wing roster and envelope format from `octoii-e2ee 0.0.2`. Native Exec peers use `octoii-tunnel 0.0.3` and require TLS 1.3 `X25519MLKEM768` before the Exec challenge. Ed25519 remains the peer and signing identity. Siphon still reports C ABI major 1 and takes a 32-byte X-Wing `recipient_seed`.

| Component | Responsibility |
| --- | --- |
| `octoii-core` | Kernel, Gate, Syscall, driver contracts, typed Proc entries and Block identity. |
| `octoii-daemon` | Resident `manager`, `state`, `hub` and `rpc` for driver lifetimes, fenced storage, subscriptions and authenticated local control. |
| `octoii-storage` and `siphon-sdk` | Typed volume operations and `StoreKey` backed by the pinned Siphon C ABI. |
| `octoii-runtime` | Embedded runtime and sole owner of profile credentials, model connections and synchronization. |
| `octoii-client` | `OctoiiClient` for the `octoii/v1` socket and `ScopedReader` for read-only volume projections. |
| `octoii-ui` | Shared native window, Session navigation, and Block surfaces. |
| `octoii-desktop` | Native window, Metal export, terminal rendering and trusted UI. |
| `octoii-term` | PTY and terminal engine with an independently resident holder. |
| `octoii-sandbox` | Local isolation and managed execution contracts. |
| `octoii-script` | Budgeted QuickJS execution. |

The daemon owns writes to canonical Session state. The desktop connects to the daemon for authorized control and uses reader envelopes for direct reads. Secrets are isolated from desktop grants and Blind Hub content reads. Committed Proc entries and authority receipts provide durable history. Terminal output and provisional entry deltas use their own live paths.

Local and remote execution authority is checked at dispatch. Remote execution additionally needs an authenticated peer route, a host grant and a signed origin fence bound to the receiver and current Session lease. The cross-host recovery and workspace migration gates are specified in [RFC-0001](rfcs/0001-agent-os-proc-kernel.md).

See [Native window](UI_DESIGN.md), [tools](TOOLS.md) and [provider adapters](HARNESS.md) for the product surfaces. `tools/check_layers.py --slice3-exit` checks the layer boundary and the absence of private Siphon Git dependencies.
