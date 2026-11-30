# Tools and extensions

This document fixes the v4 tool contract from registration to execution. [Architecture](ARCHITECTURE.md) owns platform and scope boundaries. [Harness architecture](HARNESS.md) owns external process identity, account isolation and delivery.

## One registry, typed authority

`Registrar` is the single source of tool names, input and output schemas, declared `Effect` and access. `ToolExposure::Platform` makes shared capabilities eligible for native and external agents. `ToolExposure::NativeDefault` reserves Octoii's native `read`, `write`, `edit`, `glob`, `grep`, `shell`, `terminal` and `web_*` set for its own agent. Exposure controls discovery.

The Rust `ToolAccess` algebra intersects the registered requirement with the caller, thread and workspace authority, `RuntimeMode`, host capabilities and active grants. `Explorer` is read-only in every mode. Remote forwarding adds an authorization requirement for the destination and the exact operation. Revalidate at the effect host. An extension descriptor can narrow its own authority, and enabling an integration cannot widen a caller's privileges.

Thread-targeted mutations enforce `target.mode <= caller.mode` in the policy's authority order. Recheck the ceiling against authoritative modes under the write lock before committing the mutation or dispatch intent. A request that exceeds it is denied. Every cross-host operation forwarded over `octoii/exec/v1` with an originating mode other than `FullAccess` carries an immutable `origin_fence` authenticated with the request. It binds the original caller thread, scope, authority ceiling and authorized operation. The destination verifies the fence, preserves it on further forwarding and applies its own stricter limits. Missing, stale or mismatched required fences fail closed.

## CodeMode surfaces

| Caller | Surface |
| --- | --- |
| Octoii Native | In-process QuickJS-NG `execute` exposes authorized `Platform` and `NativeDefault` tools through `search()` and `tools.*`. Trusted host interactions such as secret entry use the direct intent. |
| External Harness with MCP | The daemon injects exactly two tools on a controlled local MCP endpoint. `octoii_execute(code)` runs the same CodeMode engine with the `Platform` exposure. `octoii_request_secret(...)` invokes trusted host entry directly and stays outside JavaScript. |
| PTY agent without MCP | `octoii exec <js>` invokes CodeMode over local UDS with a signed token bound to one conversation thread, the launching instance and caller, and a finite lifetime. Persist an idempotent receipt by invocation identity. Route uncertain outcomes through the delivery rules in [Harness architecture](HARNESS.md#delivery-approvals-and-lifecycle). |

`search()` looks up filtered descriptors inside a bounded CodeMode invocation. `Promise.all` permits batching in one turn. Model prompts carry the short entry-point schema. Delete `tool_search`, `deferred-proxy` and the duplicative per-tool CLI commands. The separate opt-in read-only [daemon control plane](../README.md#optional-daemon-control-plane) serves its own authenticated readers.

### Per-call approval and progress

Allowing the outer `octoii_execute` call only starts the sandbox. At each QuickJS-NG host-call yield, `octoii-daemon` intercepts each `tools.*` invocation before the effect can run. It evaluates the exact `Effect` and `ToolAccess` and requires a verified `SignedApproval` whenever the effect policy calls for approval. This applies separately to every member of a batch. An approval binds the specific invocation and its authority.

While awaiting approval or a short asynchronous result, send rate-limited MCP `notifications/progress` heartbeats with the active request's `progressToken` and increasing progress values. Stop on completion or cancellation. The token comes from the client. Progress can extend the idle timeout on clients that support it. Enforce an absolute request deadline independently and hand off longer work through durable settlement. [MCP progress](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/progress) · [MCP timeouts](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle#timeouts)

### Result size

Cap every serialized `octoii_execute` MCP response at **24,000 UTF-8 bytes**, including envelope, escaping, metadata and errors. Measure bytes after serialization and keep any text prefix at a valid UTF-8 boundary. When a result exceeds the budget, persist the full authorized result as an artifact backed by a Siphon `BlobCap`. Return an explicit truncation header, a bounded preview and an `artifact_id` or MCP `resource_link` scoped to authorized readers. Encourage scripts to filter and slice results in JavaScript before returning them. Test CJK and escaped payloads against Claude, Codex and AGY to catch client-side truncation or spill to disk.

`preview.snapshot` has its own **20,000 UTF-8 byte** serialized cap. Remove or narrow fields progressively in this order: `actionTimeline` → `network` → `console` → `visibleText` → `accessibilityTree`. Keep stable `aria-ref` values on retained nodes and report omitted fields in the bounded response.

## Mutations and asynchronous settlement

Every effectful `Platform` tool accepts an optional `idempotency_key`. This includes `delegate.start`, `thread.send`, `pr.create`, `issue.create`, `schedule.create` and `ssh.exec`. In Siphon, atomically reserve `(caller_thread_id, tool_name, key)` with the canonical input digest and persist the receipt. For external work, reserve the key with its durable execution intent before dispatch, then record the outcome. After authorization, a retry with identical input returns the stored receipt as-is, including an in-flight or `Unknown` receipt when applicable. Reusing a key with changed input fails. Resolve uncertain effects through reconciliation without automatic re-dispatch.

`turn_done` means the current turn has ended. `settled` means its tracked child dispatches and watches have finished and no associated wake-up remains. `has_pending_wakeup()` reports outstanding completion or alarm work so an idle runtime can resume when that work becomes runnable. A permanent schedule can settle its registration turn and wake a new turn per occurrence.

`delegate.start`, `pr.watch` and `schedule` default to `notify_on_settle: true`. Subscribe to durable completion or timer events and wake the caller once for the relevant settlement. `thread.wait` uses an event subscription and waits at most **45 seconds**. On timeout return `{ "next": "end_turn" }`. Yield the turn and let the durable wake-up resume it. Polling and repeated waits that keep an MCP request open are forbidden.

## Secret references

`secret.list_refs` returns opaque IDs and labels only. An agent passes `secret:<id>` to a declared credential input. The daemon validates purpose, thread, instance, host destination and expiry, then injects the credential at the approved sink inside `SensitiveCx::with`. The value stays out of QuickJS, model context, logs, Inspect and repro artifacts.

`octoii_request_secret` opens a host-owned `SecuritySurface` prompt. The result carries only a one-time scoped `SecretRef` or an authorized local file reference when the named consumer requires a file. The daemon creates the file with `0600` in a private directory, grants access to the approved local consumer and removes it when its grant ends. The agent receives the capability or reference. Pass-through plaintext and generic credential export are forbidden.

## Platform inventory

P0 is the M4 platform baseline. M5 adds P1 integrations and P2 composition. A tool is discoverable only when its host implements the capability and the caller may use it.

| Domain | P0 platform | P1/P2 additions |
| --- | --- | --- |
| Memory and knowledge | `memory.*`, transactional `scratchpad.*`, and local `search_all` across threads, memory and artifacts using Trigram/GCS indexes | |
| Agent coordination | `profiles.list`, `delegate.*`, `thread.*`, `handoff`, `fork`, `plan.update`, `submit_output` | P2 `workflow.*` for persisted, bounded QuickJS-NG scripts |
| Engineering and remote operations | `workspace.{list, read, register}`, `worktree.*`, `checkpoint.*`, `env.*` | P1 `pr.*`, `ci.*`, `issue.*`, `preview.*`, `device.*` and optional `ssh.*`. Preview uses the built-in `octara-webview` and opaque `aria-ref` handles. |
| Views and human input | `view.{open, update, close, render_html}`, `artifact.*`, `ui.send_to_user`, `question.ask`, direct `request_secret` and `secret.list_refs` | |
| Scheduling and managed MCP | `schedule.*`, `watch.*` with heartbeat and signature-verified, deduplicated webhooks, and `mcp.*` for configuring a user integration once and sharing it through caller-specific policy | |
| Native personal assistant | `usage.status` | P1 `notify.send`, `picker.select`. P2 `share.export`, `clipboard.*`, `capture.screen`, `audio.*`, `location.current`. Octara platform modules use explicit grants for host effects. |

- `thread.send` accepts `artifact_ids` as native attachments for images, PDFs and reports. Check source visibility and destination authority, then commit the references with the message so attachments sync across devices and load on demand.
- `ui.send_to_user` presents a draft or preview immediately during the current turn. Associate the presentation with that turn. The final response can refer to the delivered item without repeating it.
- `workspace.list` and `workspace.read` use one registration model for local, Remote-SSH and `octoii-tunnel` paired hosts. `workspace.register` commits a registration on the owning host after authorization and local path validation. A synced descriptor carries discovery metadata and requires a separate grant for execution.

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
