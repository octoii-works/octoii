# Tools and execution

Proc authority, structured drivers, leases and cross-host execution use the authenticated resident control plane. [RFC-0001](rfcs/0001-agent-os-proc-kernel.md) · [RFC-0011.1](rfcs/0011.1-kernel-slimming-and-dewindowing.md)

## Proc tool gateway

Agents invoke bounded CodeMode through the daemon’s authenticated `octoii/rpc/v1` transport. ACP and Direct map the Proc-scoped tool entry points onto their local MCP endpoints. ToolGateway sends typed calls through ExecRouter to the same resident operations used by authenticated clients. The daemon rechecks the Proc instance and its current permissions before every host call. The QuickJS environment binds only the functions registered by the gateway.

| Method | Purpose |
| --- | --- |
| `tools.proc.spawn` | Start a structured Agent in the selected Session with `{brief, profile?, model?, driver?, isolation?, context?, budget?, access_mode?, name?}`. Returns the exact instance and display reference once the start and the initial Mailbox brief are durable. A Worktree start also returns its planned branch name. |
| `tools.proc.send` | Commit an attributed Mailbox message with `{target, body, artifacts?, steer?}`. Authorized Procs can message local structured targets across Sessions. |
| `tools.proc.read` | Read state, summary, tail, artifacts, and optional Mailbox with `{target, include_mailbox?, tail_lines?}`. Reading a terminal child result consumes its matching exit notice. |
| `tools.proc.stop` | Stop an authorized Proc with `{target, cascade?, reason?}`. Returns an exact total and a bounded sample of stopped instances. |
| `tools.session.list`, `tools.session.read` | Read authorized Session metadata. |
| `tools.session.search` | Search committed transcript text with `{query, session_id?, workspace_id?, limit?}`. Returns `{matches: [{session_id, proc_id, seq, role, timestamp_ms, snippet}]}` for entries the caller can read. The default limit is 10 and the maximum is 30. |
| `tools.peer.list`, `tools.peer.status` | Read authorized Host profiles and authenticated connectivity. |
| `tools.peer.request` | Request a typed peer change and return a human approval ticket. |
| `tools.schedule.request` | Inspect or manage authorized Session schedules. |

Pass the exact `instance` from a spawn receipt to address the same Proc generation. A reference such as `{"Ref":{"handle":"reviewer"}}` resolves once at admission. `brief` contains `text` and optional Session-qualified `artifacts`. Fresh context is the default. An explicit model for the Builtin driver stays within the configured provider and any model fixed by the selected role.

```js
const child = await tools.proc.spawn({
  brief: { text: "Review the error handling and report findings." },
  name: "reviewer"
});
return await tools.proc.read({ target: { Exact: child.instance }, tail_lines: 12 });
```

The send receipt reports the committed sequence and whether the driver accepted a steer. A driver without in-flight steering receives the message on its next eligible turn. Attachments must be readable in the destination Session. The resident stores an oversized body as a Session Artifact and keeps a bounded preview in the envelope. The authenticated operator CLI retains native terminal control through `octoii proc send` and `octoii proc attach`. Operators can wait with `octoii proc wait`.

## Authority and receipts

A Proc token binds one instance and Session with finite lifetime and scoped capabilities. The Gate revalidates caller and target authority. Durable dispatches reserve an identity before execution and preserve an **Unknown** outcome when an effect cannot be verified after recovery.

A host collects protected input outside CodeMode. `octoii proc send <proc> --approval-for <device> <text>` issues an `ApprovalTicket` for the exact input. The paired device reviews and signs the exact intent with `octoii proc approve <session>/<ticket>` or `octoii proc deny <session>/<ticket>`. Both decisions are appended to the Session Inbox. An intent remains pending until the daemon validates the current lease, exact action and checkout before acknowledging or executing it. The resulting `ApprovalReceipt` carries the authoritative `ApprovalStatus`.

Peer discovery is read-only for authorized Procs. A peer mutation submitted by an eligible Proc creates a blocked approval ticket. The approval digest binds the verb, target, requested ceiling and endpoint policy. A separate human principal must approve that exact digest before the daemon executes the mutation.

## Roles and extensions

Use `octoii proc spawn --profile <name>` to load a role from the profile’s `agents/` or the registered repository’s `.octoii/agents/`. Repository roles can reduce the granted access and delegation budget. The profile’s default model, Proc budget, and biometric preference live in the encrypted Catalog. `octoii preferences get` shows the current values and a human can set them with `octoii preferences set --stdin`.

Use `search_tools` to discover authorized tools with their input schema. Run a single CodeMode script with `octoii exec` as a managed Proc, or call one tool with `octoii do <tool> [json]`. A human can pass `--session <id>` to select the Session. A managed Proc is bound to its authenticated Session.

`session.search` matches text case-insensitively in committed User and Assistant messages projected by the current host. A match has `timestamp_ms: null` when its commit time is unavailable. Use `proc.read` to inspect the surrounding transcript.

When a managed invocation needs approval, it returns its exact ticket. Review and decide the ticket with `octoii proc approve` or `octoii proc deny`. The resident replays previously settled calls from the journal and appends the terminal result to the Proc's entries. A call whose effects cannot be proved after a restart returns a `ToolError` with `status: "unknown"` and its `effect_id`.

## Declarative configuration

Use `octoii config schema` for the JSON schema and `octoii config check` to validate the files without publishing them. `octoii config reload` publishes the checked configuration, and `octoii config show` reads the active snapshot. These commands accept `--workspace <id>` for a registered workspace. Configuration files are edited as text.

The profile document is `octoii.jsonc` and declares `"version": 1`. Its configuration keys are `mcp`, `triggers`, and `policy`. A registered workspace can add `.octoii/octoii.jsonc` with tighter policy rules. Repository MCP and trigger declarations appear as a pending review. Use `octoii config approve --workspace <id> --digest <digest>` after reviewing the exact candidate. Changes to the reviewed content, profile baseline, or workspace identity require a new approval. Credentials are referenced with `secret-ref:<key>`.

Authenticated hosts receive the current snapshot and subsequent updates through `ObserveConfigEvents`. When validation fails, the active snapshot stays available and the stream carries a diagnostic. [RFC-0012](rfcs/0012-three-layer-extensibility-and-plugins.md)

## External MCP

`octoii mcp list --workspace <id>` shows the active server declarations and any pending review digest. Inspect the candidate with `octoii config check`, then use `octoii mcp approve --workspace <id> --digest <digest>`. A profile can grant `invoke_mcp` to a Proc, or the operator can pass `octoii proc spawn --grant-mcp`. Stdio uses the native sandbox. Workspace and network access are disabled by default.

Configure credential fields as `secret-ref:<name>`. Store a credential using `octoii mcp set-secret <server> secret-ref:<name>` with the value on standard input. Add `--workspace <id>` for a repository declaration. The credential is stored locally for the exact server declaration and injected at its transport.

### Managed browser sidecar

Install the standalone `octoii-browser` v0.0.4 binary alongside `octoii-daemon` on macOS or Linux. Set `OCTOII_BROWSER_BIN` to an absolute executable path in the daemon environment to override discovery. A missing sidecar leaves the default declaration absent. Install Chrome Headless Shell for the managed Host runtime. The daemon resolves `OCTOII_BROWSER_CHROME_BIN`, the `current` file under `OCTOII_BROWSER_DIR` or the default managed installation, then known system paths. MCP startup uses local executables and files. [octoii-browser v0.0.4](https://github.com/octoii-works/octoii-browser/releases/tag/v0.0.4)

`octoii mcp list` shows the default `browser` declaration with origin `Managed`. An agent with `invoke_mcp` can use `search_tools` to find `mcp.browser.browser.open` and related tools. `PolicyRules` govern calls as with other MCP servers. Any explicit profile declaration or approved workspace declaration for `mcp.browser` takes precedence. To turn off the default in your profile, use a disabled stdio declaration.

```jsonc
{
  "version": 1,
  "mcp": {
    "browser": {
      "transport": "stdio",
      "command": "octoii-browser",
      "enabled": false
    }
  }
}
```

Each managed connection uses a private temporary directory for the browser profile, downloads, file-only screenshots and idempotency receipts. Screenshots and downloads are available for the lifetime of that connection. MCP replies are capped at 128 KiB. The default Host sidecar retains the upstream empty origin allowlist. Configure an explicit MCP endpoint with its own origin policy when navigation is required.

Authenticated local operator clients can use `OctoiiClient::sidecar_control` for form inspection, secret fill, screencast, audit subscription and external passkey registration or assertion. The daemon sends these requests over a private inherited connection. Each seat supports one active screencast. The client stores, lists and deletes external passkeys. It receives the private key on registration and supplies the credential on assertion through a redacted, zeroizing payload. The agent tool catalog exposes the ordinary MCP endpoint.

Linux managed launch requires Landlock ABI 6 or later for TCP bind and signal scoping. Managed DNS uses TCP. On macOS, Chrome Headless Shell 158 passed the strict Seatbelt end-to-end probe. The consumer Google Chrome 158 app still aborts when its LaunchServices lookup is denied. Explicit MCP declarations use the ordinary sandbox and transport behavior.

Declared triggers launch standard Procs through the durable Session scheduler. Specify a `session` or exact target if more than one Session is eligible. Repository triggers must be approved for the current workspace and configuration. An occurrence that was already admitted keeps its durable identity and cannot launch another Proc after a retry.

## Synced Home and personal notes

Use `~/.octoii/home/memory/MEMORY.md` for a short index into the Markdown files under `memory/topics/` and `memory/daily/`. The first 150 lines and up to 8 KiB are frozen into each new Agent's starting context. An Agent can read current notes through its authorized file tools. Synced Home initializes `skills/memory.md` and preserves user edits and deletions.

To enable Auto-Dream, copy the trigger from `~/.octoii/home/templates/auto-dream.jsonc` into your active `octoii.jsonc` and select the maintenance Session. The template uses a daily schedule at 03:00 UTC and the `auto-dream` Agent profile. Provide file tools scoped to the notes you want the Agent to maintain. Edit or remove the trigger to change or disable it. [RFC-0014](rfcs/0014-synced-home-and-userland-memory.md)
