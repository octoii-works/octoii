# Tools and execution

[RFC-0001](rfcs/0001-agent-os-proc-kernel.md) defines Proc authority, structured drivers, leases and cross-host execution. [RFC-0004](rfcs/0004-octara-display-server.md) defines the display protocol and host-owned interactions.

## Proc tool gateway

Agents invoke bounded CodeMode through the daemon’s authenticated `octoii/v1` transport. ACP and Direct map the Proc-scoped tool entry points onto their local MCP endpoints. The daemon rechecks the Proc instance and its current permissions before every host call. The QuickJS environment binds only the functions registered by the gateway.

| Method | Purpose |
| --- | --- |
| `tools.proc.get`, `tools.proc.ls` | Read an authorized Proc or list visible Procs. |
| `tools.proc.entries` | Page a Proc’s committed `ProcEntry` records. |
| `tools.session.list`, `tools.session.read` | Read authorized Session metadata. |
| `tools.view.open` | Publish a bounded `octara.scene/1` packet to the caller’s signed Session volume, with explicit view and artifact write permission. |

Scene publication takes `{ title, content: { kind: "scene", packet } }`. The returned view ID opens a Scene Block with `octoii ui open scene`. The packet carries no host command bindings or automation IDs.

## Authority and receipts

A Proc token binds one instance and Session with finite lifetime and scoped capabilities. The Gate revalidates caller and target authority. Durable dispatches reserve an identity before execution and preserve an **Unknown** outcome when an effect cannot be verified after recovery.

A host collects protected input outside CodeMode. `octoii proc request-approval` issues an `ApprovalTicket` for the exact input. The approving device signs the intent and appends it to the Session Inbox. An intent remains pending until the daemon validates the current lease, exact action and checkout before acknowledging or executing it. The resulting `ApprovalReceipt` carries the authoritative `ApprovalStatus`.
