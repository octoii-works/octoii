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
| `tools.script.edit` | Submit a confined TypeScript edit for exact human review. |
| `tools.browser.open`, `tools.browser.observe`, `tools.browser.act`, `tools.browser.close`, `tools.browser.list` | Open, inspect, control and release Browser handles within the caller’s grants. |
| `tools.view.open` | Publish a bounded `octara.scene/1` packet to the caller’s signed Session volume, with explicit view and artifact write permission. |

Scene publication takes `{ title, content: { kind: "scene", packet } }`. With an attached display, the returned view ID opens a Scene Block with `octoii ui open scene`. The packet carries no host command bindings or automation IDs.

## Client Browser

`octoii browser open --client <url>` opens a pane on an attached display. Use `browser observe <handle> --json` for the current page and stable element refs. Pass `--after <cursor>` for subsequent diagnostics. Use `browser act <handle> click <ref>` to apply a typed operation. Open, read, and act have separate Proc grants. An Agent’s window opens without taking focus. Taking human control or switching to a named persistent profile blocks Agent mutations immediately. Cookie access and authorization headers stay outside the Browser contract.

`browser act <handle> eval <expression>` is human-only. The first call returns a digest and exits 2. Review the expression, then use `browser approve-eval <handle> <digest>` to authorize that exact expression once. The bounded evaluator sees the sanitized page projection. It has no browser, network, credential, or filesystem APIs. Human uploads are limited to 128 KiB of regular files beneath the Session’s registered workspace.

The native Cite gesture stages element evidence as an immutable Session artifact in the selected Agent’s draft. Sending the draft requires a separate human action. The pinned WebView does not provide a live frame to PaintedCapture, so screenshot requests fail closed. Other independently authorized Block layers remain exportable.

## Headless Host Browser

Use `octoii browser open --host <host> --session <id> --port <port>` for a receiver-approved development service. A local Host Browser can also open an explicit HTTP(S) URL. The Host starts its system Chromium with a fresh temporary profile and sends CDP messages on a private pipe. The same Browser handle supports `observe`, `act`, and `close` without an open desktop.

`browser observe <handle> --screenshot --json` requires `preview:capture` and returns a signed Session Artifact pointer with a handoff target. Retrieve and verify the PNG with `octoii proc read <origin>/artifact:<digest>`. The Browser response carries the reference and dimensions. Chromium authentication stores and request headers stay outside the Browser tool API. Eval uses the same one-use approval and sanitized projection as Client.

Use `octoii browser handoff <block>` with an attached display to open that recorded target in a human-controlled Client pane. The daemon derives the target from signed evidence for the exact Block.

## Authority and receipts

A Proc token binds one instance and Session with finite lifetime and scoped capabilities. The Gate revalidates caller and target authority. Durable dispatches reserve an identity before execution and preserve an **Unknown** outcome when an effect cannot be verified after recovery.

A host collects protected input outside CodeMode. `octoii proc send <proc> --approval-for <device> <text>` issues an `ApprovalTicket` for the exact input. The paired device reviews and signs the exact intent with `octoii proc approve <session>/<ticket>` or `octoii proc deny <session>/<ticket>`. Both decisions are appended to the Session Inbox. An intent remains pending until the daemon validates the current lease, exact action and checkout before acknowledging or executing it. The resulting `ApprovalReceipt` carries the authoritative `ApprovalStatus`.

Peer discovery is read-only for authorized Procs. A peer mutation submitted by an eligible Proc creates a blocked approval ticket. The approval digest binds the verb, target, requested ceiling and endpoint policy. A separate human principal must approve that exact digest before the daemon executes the mutation.

## Memory, roles, and extensions

Use `octoii memory list`, `search`, and `get` to find durable knowledge available to the current workspace. `octoii memory scopes` shows the exact scope selectors. To share a note, use `octoii memory set <id> --scope <scope> --title <title> --stdin`. Scopes are `global`, `repo:<fingerprint>`, and `workspace:<id>`. The Gate checks write access and the daemon scans proposed content for likely credentials before storing it. Put secrets in `Volume::Secrets` and temporary drafts in Session storage.

Use `octoii proc spawn --profile <name>` to load a role from the profile’s `agents/` or the registered repository’s `.octoii/agents/`. Repository roles can reduce the granted access and delegation budget. The profile’s default model, Proc budget, and biometric preference live in the encrypted Catalog. `octoii preferences get` shows the current values and a human can set them with `octoii preferences set --stdin`.

`octoii config check` validates the profile’s `scripts/` graph in the bounded TypeScript VM. `octoii config edit <path> --stdin` and `octoii config remove <path>` submit changes from an eligible Proc for review. The operator reviews the exact diff with `octoii proc approve <session>/<ticket>`. The daemon verifies the signed approval and checks the file and graph again before publishing the reviewed snapshot.

`GetApprovedConfig` reads that snapshot through authenticated UDS. `ObserveConfigEvents` sends an initial snapshot and subsequent successful publications. A failed check leaves the last approved config active and sends a sanitized diagnostic. These calls require a local Host operator or an active Window credential. A Window subscription ends when its display detaches.
