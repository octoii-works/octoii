# Tools and execution

[RFC-0001](rfcs/0001-agent-os-proc-kernel.md) defines Proc authority, structured drivers, leases and cross-host execution. [RFC-0004](rfcs/0004-octara-display-server.md) defines the display protocol and host-owned interactions.

## Proc tool gateway

Agents invoke bounded CodeMode through the daemon’s authenticated `octoii/v1` transport. ACP and Direct map the Proc-scoped tool entry points onto their local MCP endpoints. ToolGateway sends typed calls through ExecRouter to the same resident operations used by authenticated clients. The daemon rechecks the Proc instance and its current permissions before every host call. The QuickJS environment binds only the functions registered by the gateway.

| Method | Purpose |
| --- | --- |
| `tools.proc.spawn` | Start a child within the caller's Session and remaining budget. |
| `tools.proc.send` | Deliver text, optionally resetting an idle child or waiting for that turn. |
| `tools.proc.wait` | Await any or all authorized targets, with an optional deadline. |
| `tools.proc.read` | Page a Proc's committed entries or read a terminal snapshot. |
| `tools.proc.stop` | Stop an owned descendant and optionally its subtree. |
| `tools.session.list`, `tools.session.read` | Read authorized Session metadata. |
| `tools.peer.list`, `tools.peer.status` | Read authorized Host profiles and authenticated connectivity. |
| `tools.peer.request` | Request a typed peer change and return a human approval ticket. |
| `tools.memory.request` | List, search or read scoped notes. Write operations require `WriteMemory`. |
| `tools.schedule.request` | Inspect or manage authorized Session schedules. |
| `tools.view.open` | Publish a bounded `octara.scene/1` packet to the caller’s signed Session volume, with explicit view and artifact write permission. |

Scene publication takes `{ title, content: { kind: "scene", packet } }`. With an attached display, the returned view ID opens a Scene Block with `octoii ui open scene`. The packet carries no host command bindings or automation IDs.

## Browser automation

Browser automation is supplied by the separate `octoii-browser` MCP server. RFC-0012 defines how external MCP tools enter the Octoii tool registry. [octoii-browser](https://github.com/octoii-works/octoii-browser) · [RFC-0012](rfcs/0012-three-layer-extensibility-and-plugins.md)

## Authority and receipts

A Proc token binds one instance and Session with finite lifetime and scoped capabilities. The Gate revalidates caller and target authority. Durable dispatches reserve an identity before execution and preserve an **Unknown** outcome when an effect cannot be verified after recovery.

A host collects protected input outside CodeMode. `octoii proc send <proc> --approval-for <device> <text>` issues an `ApprovalTicket` for the exact input. The paired device reviews and signs the exact intent with `octoii proc approve <session>/<ticket>` or `octoii proc deny <session>/<ticket>`. Both decisions are appended to the Session Inbox. An intent remains pending until the daemon validates the current lease, exact action and checkout before acknowledging or executing it. The resulting `ApprovalReceipt` carries the authoritative `ApprovalStatus`.

Peer discovery is read-only for authorized Procs. A peer mutation submitted by an eligible Proc creates a blocked approval ticket. The approval digest binds the verb, target, requested ceiling and endpoint policy. A separate human principal must approve that exact digest before the daemon executes the mutation.

## Memory, roles, and extensions

Use `octoii memory list`, `search`, and `get` to find durable knowledge available to the current workspace. `octoii memory scopes` shows the exact scope selectors. To share a note, use `octoii memory set <id> --scope <scope> --title <title> --stdin`. Scopes are `global`, `repo:<fingerprint>`, and `workspace:<id>`. The Gate checks write access and the daemon scans proposed content for likely credentials before storing it. Put secrets in `Volume::Secrets` and temporary drafts in Session storage.

Use `octoii proc spawn --profile <name>` to load a role from the profile’s `agents/` or the registered repository’s `.octoii/agents/`. Repository roles can reduce the granted access and delegation budget. The profile’s default model, Proc budget, and biometric preference live in the encrypted Catalog. `octoii preferences get` shows the current values and a human can set them with `octoii preferences set --stdin`.

CodeMode evaluates one script per invocation. A script can await authorized tool calls in that invocation, and the VM releases its state when the invocation ends.
