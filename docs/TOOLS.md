# Tools and execution

Proc authority, structured drivers, leases and cross-host execution use the authenticated resident control plane. [RFC-0001](rfcs/0001-agent-os-proc-kernel.md) · [RFC-0011.1](rfcs/0011.1-kernel-slimming-and-dewindowing.md)

## Proc tool gateway

Agents invoke bounded CodeMode through the daemon’s authenticated `octoii/rpc/v1` transport. ACP and Direct map the Proc-scoped tool entry points onto their local MCP endpoints. ToolGateway sends typed calls through ExecRouter to the same resident operations used by authenticated clients. The daemon rechecks the Proc instance and its current permissions before every host call. The QuickJS environment binds only the functions registered by the gateway.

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
| `tools.schedule.request` | Inspect or manage authorized Session schedules. |

## Browser automation

Browser automation is supplied by the separate `octoii-browser` MCP server. RFC-0012 defines how external MCP tools enter the Octoii tool registry. [octoii-browser](https://github.com/octoii-works/octoii-browser) · [RFC-0012](rfcs/0012-three-layer-extensibility-and-plugins.md)

## Authority and receipts

A Proc token binds one instance and Session with finite lifetime and scoped capabilities. The Gate revalidates caller and target authority. Durable dispatches reserve an identity before execution and preserve an **Unknown** outcome when an effect cannot be verified after recovery.

A host collects protected input outside CodeMode. `octoii proc send <proc> --approval-for <device> <text>` issues an `ApprovalTicket` for the exact input. The paired device reviews and signs the exact intent with `octoii proc approve <session>/<ticket>` or `octoii proc deny <session>/<ticket>`. Both decisions are appended to the Session Inbox. An intent remains pending until the daemon validates the current lease, exact action and checkout before acknowledging or executing it. The resulting `ApprovalReceipt` carries the authoritative `ApprovalStatus`.

Peer discovery is read-only for authorized Procs. A peer mutation submitted by an eligible Proc creates a blocked approval ticket. The approval digest binds the verb, target, requested ceiling and endpoint policy. A separate human principal must approve that exact digest before the daemon executes the mutation.

## Roles and extensions

Use `octoii proc spawn --profile <name>` to load a role from the profile’s `agents/` or the registered repository’s `.octoii/agents/`. Repository roles can reduce the granted access and delegation budget. The profile’s default model, Proc budget, and biometric preference live in the encrypted Catalog. `octoii preferences get` shows the current values and a human can set them with `octoii preferences set --stdin`.

CodeMode evaluates one script per invocation. A script can await authorized tool calls in that invocation, and the VM releases its state when the invocation ends.

## Declarative configuration

Use `octoii config schema` for the JSON schema and `octoii config check` to validate the files without publishing them. `octoii config reload` publishes the checked configuration, and `octoii config show` reads the active snapshot. These commands accept `--workspace <id>` for a registered workspace. Configuration files are edited as text.

The profile document is `octoii.jsonc` and declares `"version": 1`. A registered workspace can add `.octoii/octoii.jsonc` with tighter policy rules. Repository MCP and trigger declarations appear as a pending review. Use `octoii config approve --workspace <id> --digest <digest>` after reviewing the exact candidate. Changes to the reviewed content, profile baseline, or workspace identity require a new approval. Credentials are referenced with `secret-ref:<key>`.

Authenticated hosts receive the current snapshot and subsequent updates through `ObserveConfigEvents`. When validation fails, the active snapshot stays available and the stream carries a diagnostic. [RFC-0012](rfcs/0012-three-layer-extensibility-and-plugins.md)
