# Tools and extensions

This document fixes the v4 tool contract from registration to execution. [Architecture](ARCHITECTURE.md) owns platform and scope boundaries. [Harness architecture](HARNESS.md) owns external process identity, account isolation and delivery.

## One registry, typed authority

`Registrar` is the single source of tool names, input and output schemas, declared `Effect` and access. `ToolExposure::Platform` makes shared capabilities eligible for native and external agents. `ToolExposure::NativeDefault` reserves Octoii's native `read`, `write`, `edit`, `glob`, `grep`, `shell`, `terminal` and `web_*` set for its own agent. Exposure controls discovery.

The Rust `ToolAccess` algebra intersects the registered requirement with the caller, thread and workspace authority, `RuntimeMode`, host capabilities and active grants. `Explorer` is read-only in every mode. Remote forwarding adds an authorization requirement for the destination and the exact operation. Revalidate at the effect host. An extension descriptor can narrow its own authority, and enabling an integration cannot widen a caller's privileges.

## CodeMode surfaces

| Caller | Surface |
| --- | --- |
| Octoii Native | In-process QuickJS-NG `execute` exposes authorized `Platform` and `NativeDefault` tools through `search()` and `tools.*`. Trusted host interactions such as secret entry use the direct intent. |
| External Harness with MCP | The daemon injects exactly two tools on a controlled local MCP endpoint. `octoii_execute(code)` runs the same CodeMode engine with the `Platform` exposure. `octoii_request_secret(...)` invokes trusted host entry directly and stays outside JavaScript. |
| PTY agent without MCP | `octoii exec <js>` invokes CodeMode over local UDS with a signed token bound to one conversation thread, the launching instance and caller, and a finite lifetime. Persist an idempotent receipt by invocation identity. Route uncertain outcomes through the delivery rules in [Harness architecture](HARNESS.md#delivery-approvals-and-lifecycle). |

`search()` looks up filtered descriptors inside a bounded CodeMode invocation. `Promise.all` permits batching in one turn. Each tool call still passes its own effect checks and runtime limits, and outputs stay bounded. Model prompts carry the short entry-point schema. Delete `tool_search`, `deferred-proxy` and the duplicative per-tool CLI commands. The separate opt-in read-only [daemon control plane](../README.md#optional-daemon-control-plane) serves its own authenticated readers.

## Secret references

`secret.list_refs` returns opaque IDs and labels only. An agent passes `secret:<id>` to a declared credential input. The daemon validates purpose, thread, instance, host destination and expiry, then injects the credential at the approved sink inside `SensitiveCx::with`. The value stays out of QuickJS, model context, logs, Inspect and repro artifacts.

`octoii_request_secret` opens a host-owned `SecuritySurface` prompt. The result carries only a one-time scoped `SecretRef` or an authorized local file reference when the named consumer requires a file. The daemon creates the file with `0600` in a private directory, grants access to the approved local consumer and removes it when its grant ends. The agent receives the capability or reference. Pass-through plaintext and generic credential export are forbidden.

## Platform inventory

P0 is the M4 platform baseline. M5 adds P1 integrations and P2 composition. A tool is discoverable only when its host implements the capability and the caller may use it.

| Domain | P0 platform | P1/P2 additions |
| --- | --- | --- |
| Memory and knowledge | `memory.*`, transactional `scratchpad.*`, and local `search_all` across threads, memory and artifacts using Trigram/GCS indexes | |
| Agent coordination | `profiles.list`, `delegate.*`, `thread.*`, `handoff`, `fork`, `plan.update`, `submit_output` | P2 `workflow.*` for persisted, bounded QuickJS-NG scripts |
| Engineering and remote operations | `worktree.*`, `checkpoint.*`, `env.*` | P1 `pr.*`, `ci.*`, `issue.*`, `preview.*`, `device.*` and optional `ssh.*`. Preview uses the built-in `octara-webview`, opaque `aria-ref` handles and progressive output capped at 20 KB per response. |
| Views and human input | `view.{open, update, close, render_html}`, `artifact.*`, `question.ask`, direct `request_secret` and `secret.list_refs` | |
| Scheduling and managed MCP | `schedule.*`, `watch.*` with heartbeat and signature-verified, deduplicated webhooks, and `mcp.*` for configuring a user integration once and sharing it through caller-specific policy | |
| Native personal assistant | `usage.status` | P1 `notify.send`, `picker.select`. P2 `share.export`, `clipboard.*`, `capture.screen`, `audio.*`, `location.current`. Octara platform modules use explicit grants for host effects. |

### Agentless SSH tools

The `ssh` Cargo feature on `octoii-ext-host` registers `ssh.{hosts, exec, pty, read, write, port_forward}` as optional `Platform` tools. External agents discover them through `octoii_execute` under the same `ToolAccess` rules as native agents. `ssh.hosts` returns only the registered hosts authorized for the caller. Each operation resolves a registered host ID and checks its permitted commands, paths or forwarding endpoints. Entries in `~/.ssh/config` provide connection settings and do not grant access.

Audit every requested remote command with `octoii-shell` AST analysis and the declared `Effect`. Require `SignedApproval` bound to the exact command or interactive PTY request and registered host. Each file or forwarding operation also carries its own `Effect` and exact scope. A PTY is an explicit interactive grant. AST analysis covers submitted commands and cannot classify text subsequently typed in the remote shell. Record authorized execution and outcomes in the thread's durable `e/` stream.

Use the host's `ssh-agent` or resolve a typed `SecretRef` from `Secrets` at the approved SSH credential sink. Private keys and passphrases stay out of tool results, model context and scripts. This tool surface serves hosts that cannot run a daemon. For managed workspaces and remote Harnesses, see [Remote-SSH](ARCHITECTURE.md#ssh-access).

## Community extension forms

| Form | Package and boundary |
| --- | --- |
| Harness plugin | `~/.octoii/plugins/<id>/harness.toml` launches an ACP stdio endpoint. A community package can describe an existing ACP CLI or a bridge in any language. See [Harness architecture](HARNESS.md#repository-and-drivers). |
| External MCP tool package | `extension.toml` and `SKILL.md` describe an MCP stdio or HTTP endpoint with declared `Effect`, `ToolAccess` and `SecretRef` requirements. The managed host adds approved descriptors to `Registrar`. All eligible agents discover them through CodeMode. |
| Script extension or workflow | `extension.toml`, `.js` and `SKILL.md` package logic such as `/committee`, `/handoff` or `/pr-fix-loop`. Run on macOS, iOS and Linux VPS in the same deterministic, resource-bounded `octoii-script` QuickJS-NG sandbox, with host effects going through authorized tools. Packages supply no native binary. |

Extensions present declarative data through `view.*`, `question.*` and the `ui.render_html` payload handled by `view.render_html`. Apply host content restrictions to HTML and expose only the declared data bindings. Extensions cannot inject code into Octara, load Rust `dylib` UI plugins or draw into, restyle or impersonate `SecuritySurface`.
