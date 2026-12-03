# Tools and extensions

This document fixes the v4 tool contract from registration to execution. [Architecture](ARCHITECTURE.md) owns platform and scope boundaries. [Harness architecture](HARNESS.md) owns external process identity, account isolation and delivery.

## One registry, typed authority

Each registered tool declares its execution placement. A workspace-bound tool uses the owning host’s executor. The runtime resolves this declaration when scheduling a call and the registrar checks the resulting selector at dispatch.

`Registrar` is the single source of tool names, input and output schemas, declared `Effect` and access. `ToolExposure::Platform` makes shared syscall operations and eligible extensions discoverable by native and external agents. `ToolExposure::NativeDefault` exposes the `fs`, `shell` and `web` coding primitives by default only to `OctoiiNative`. Exposure controls discovery. Authorization still applies per operation.

The Rust `ToolAccess` algebra intersects the registered requirement with caller, thread and workspace authority, `RuntimeMode`, host capabilities and active grants. `TurnInterceptor` applies mode, budget and offline policy inside that ceiling. Remote forwarding adds authorization for the destination and exact operation. Revalidate at the effect host. See [Six policy SPI](ARCHITECTURE.md#six-policy-spi).

Thread-targeted mutations enforce `target.mode <= caller.mode` in the policy's authority order. Recheck the ceiling against authoritative modes under the write lock before committing the mutation or dispatch intent. A request that exceeds it is denied. Every cross-host operation forwarded over `octoii/exec/v1` with an originating mode other than `FullAccess` carries an immutable `origin_fence` authenticated with the request. It binds the original caller thread, scope, authority ceiling and authorized operation. The destination verifies the fence, preserves it on further forwarding and applies its own stricter limits. Missing, stale or mismatched required fences fail closed.

## CodeMode surfaces

| Caller | Surface |
| --- | --- |
| Octoii Native | In-process QuickJS-NG `execute` exposes authorized `Platform` and `NativeDefault` tools through `search()` and `tools.*`. Trusted host interactions such as secret entry use the direct intent. |
| External Harness with MCP | The daemon injects exactly two tools on a controlled local MCP endpoint. `octoii_execute(code)` runs the same CodeMode engine with the `Platform` exposure. `octoii_request_secret(...)` invokes trusted host entry directly and stays outside JavaScript. |
| PTY agent without MCP | `octoii exec <js>` invokes CodeMode over local UDS with a signed token bound to one conversation thread, the launching instance and caller, and a finite lifetime. Persist an idempotent receipt by invocation identity. Route uncertain outcomes through the delivery rules in [Harness architecture](HARNESS.md#delivery-approvals-and-lifecycle). |

`search()` looks up filtered descriptors inside a bounded CodeMode invocation. `Promise.all` permits batching in one turn. Model prompts carry the short entry-point schema. Delete `tool_search`, `deferred-proxy` and the duplicative per-tool CLI commands. The separate opt-in read-only [daemon control plane](../README.md#optional-daemon-control-plane) serves its own authenticated readers.

### External Harness routing

Prefer the Harness's native tool when the bound adapter can intercept and normalize its interaction. Keep native questions, approvals, step lists and lightweight same-model exploration subagents on the Harness path. Project them automatically into Octara. Questions and approvals that require a user decision resolve through the host-owned `SecuritySurface`. Keep one tool route and one projected interaction for each capability. The [adapter contract](HARNESS.md#native-interaction-projection) defines projection and response ownership.

Guide external agents to `octoii_execute` for Octoii capabilities outside the Harness's native scope. These include dispatch across drivers, accounts or hosts, threads with isolated Git worktrees, shared E2EE `Memory` and scratchpads, durable schedules and webhooks, native views (`view.open` with `scene` / `html` payloads), and centrally managed external MCP tools. Route out-of-band secret requests through the direct `octoii_request_secret` intent. Apply ordinary `ToolAccess` checks to each platform operation.

### Per-call approval and progress

Allowing the outer `octoii_execute` call only starts the sandbox. At each QuickJS-NG host-call yield, run `BeforeAct` policies and validate the exact `Effect` and `ToolAccess` before dispatch. Require a verified `SignedApproval` when the policy requires approval. Each batch member gets the same checks. The signature binds its request, signer, scope, epoch and canonical action digest. A persistent grant governs future policy while each protected dispatch retains its signature check.

When multiple parallel calls in one `SettledBatch` require approval, group the pending requests into one `SecuritySurface` card. Each row shows its own exact action summary and supports approval, denial or a permanent grant where policy permits it. A single **Approve all** action grants one-time approval to the pending items shown on the card. The host verifies a separate `SignedApproval` for each approved call against its exact action and authority before dispatch. A permanent grant affects future policy and leaves the current invocation's signature requirement intact.

While awaiting approval or a short asynchronous result, send rate-limited MCP `notifications/progress` heartbeats with the active request's `progressToken` and increasing progress values. Stop on completion or cancellation. The token comes from the client. Progress can extend the idle timeout on clients that support it. Enforce an absolute request deadline independently and hand off longer work through durable settlement. [MCP progress](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/progress) · [MCP timeouts](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle#timeouts)

### Result size

Cap every serialized `octoii_execute` MCP response at **24,000 UTF-8 bytes**, including envelope, escaping, metadata and errors. Measure bytes after serialization and keep any text prefix at a valid UTF-8 boundary. When a result exceeds the budget, persist the full authorized result as an artifact backed by a Siphon `BlobCap`. Return an explicit truncation header, a bounded preview and an `artifact_id` or MCP `resource_link` scoped to authorized readers. Encourage scripts to filter and slice results in JavaScript before returning them. Test CJK and escaped payloads against Claude, Codex and AGY to catch client-side truncation or spill to disk.

`preview.snapshot` has its own **20,000 UTF-8 byte** serialized cap. Remove or narrow fields progressively in this order: `actionTimeline` → `network` → `console` → `visibleText` → `accessibilityTree`. Keep stable `aria-ref` values on retained nodes and report omitted fields in the bounded response.

### Structured errors and partial progress

An invalid argument or unknown tool path returns `{ error, code, expected_signature, did_you_mean, line, col }`. Use stable error codes and report the position in the original JavaScript or TypeScript source. For an authorized matching tool, return the exact TypeScript signature generated by [`declarations.rs`](../crates/octoii-core/src/declarations.rs). A misspelled path may include an authorized suggestion and its signature. Use `null` for unavailable fields. Names, signatures and suggestions are restricted to the caller's effective tool set so a script can correct its call in the same turn.

When execution fails partway through, include the persisted `ScriptCheckpoint` reference and its completed calls with stable call identities, durable receipts and every resulting `artifact_id`. Report only progress recorded as committed. Pending or `Unknown` outcomes retain their own status. The consumer can resume from that checkpoint or plan compensation using the receipts. Replay reuses completed outcomes and dispatches no completed effect again. The error and progress report share the response cap. Spill larger authorized reports through the same artifact mechanism.

## Script execution

`octoii-script` v2 keeps QuickJS-NG `v0.18.0` as the JIT-free interpreter for iOS and other hosts. Use one engine for native single-turn CodeMode, external MCP and CLI CodeMode, multi-day durable workflows, and cross-platform community script extensions. The execution engine meters instruction steps and memory precisely and targets sub-millisecond VM startup. Measure startup separately from module loading and tool effects.

1. **Hot VM and cold replay.** Keep a running VM resident with constant `O(1)` orchestration overhead per step, independent of prior history. After a crash, suspension or cross-host lease takeover, restore the Siphon `ScriptCheckpoint` and replay recorded settlements in order. Each invocation freezes its inputs, module identities and authorized tool catalog. Completed host effects replay their receipts. `continue_as_new(state)` seals the current generation and atomically starts the next checkpoint from explicit state at a safe boundary, bounding replay history for indefinite workflows.
2. **Deterministic imports.** Resolve read-only, content-addressed ES Module `import` from authorized `BlobCap` values or pinned extension packages. The host supplies those bytes before evaluation. Module resolution performs no filesystem or network I/O inside the VM.
3. **Progress and cancellation.** `progress(...)` emits ordered deterministic events that feed MCP `notifications/progress` and Octara progress UI. Use stable event identities across replay. Carry `AbortSignal` through each child call. Scope `Promise.race` so unresolved losers receive an abort, and propagate Stop to all pending children. Cancel pending dispatch and signal in-flight effects where supported. Preserve receipts for effects that already committed.
4. **TypeScript input.** Strip erasable TypeScript types in Rust and feed the result to the same VM. Use the declarations generated by [`declarations.rs`](../crates/octoii-core/src/declarations.rs) as the tool signature authority. Scripts can be authored in TypeScript without a build step. Reject syntax that needs a runtime transform.
5. **Opaque secrets.** Scripts can carry a `SecretRef` into declared credential inputs. Only the trusted host resolves it at the approved credential sink. See [Secret references](#secret-references).

Workflows use the same checkpoint, effect and wake-up path as CodeMode. Scheduling and triggers come from the `schedule` syscall and Siphon. There is no separate workflow interpreter or scheduler.

Native `execute` accepts `language: "typescript"` for erasable TypeScript. Code-only MCP and CLI invocations select it with `// @typescript` on the first line. The default entry is an async body with `await` and `return`. A native invocation can set `entry: "module"` for static ESM syntax and return its result through the default export. Its `modules` array contains `{ specifier, source, language }` entries where `specifier` is `blake3:<hash-of-source-bytes>` and `source` is an authorized `BlobCap`. Both entry styles can use dynamic `import` from that frozen catalog. The code-only MCP and CLI entry points do not accept module capabilities as arguments.

The `state` global is `undefined` unless supplied by the native invocation or a previous `continue_as_new(state)` call. Continuation starts the same entry with the stored JSON state and a fresh generation. A tool takes its argument first and optionally `{ signal: controller.signal }` second. Use an explicit controller for nested async helpers whose tool calls are hidden from `Promise.race`. `progress(data)` emits JSON data with a sequence number scoped to the script generation. Script dates use the durable clock and UTC.

## Mutations and asynchronous settlement

Every effectful `Platform` tool accepts an optional `idempotency_key`. This includes `thread.spawn`, `thread.send`, `forge.pr_create`, `issues.create`, `schedule.create` and `ssh.exec`. In Siphon, atomically reserve `(caller_thread_id, tool_name, key)` with the canonical input digest and persist the receipt. For external work, reserve the key with its durable execution intent before dispatch, then record the outcome. After authorization, a retry with identical input returns the stored receipt as-is, including an in-flight or `Unknown` receipt when applicable. Reusing a key with changed input fails. Resolve uncertain effects through reconciliation without automatic re-dispatch.

`turn_done` means the current turn has ended. `settled` means its tracked child dispatches and watches have finished and no associated wake-up remains. `has_pending_wakeup()` reports outstanding completion or alarm work so an idle runtime can resume when that work becomes runnable. A permanent schedule can settle its registration turn and wake a new turn per occurrence.

`thread.spawn`, `forge.pr_watch` and `schedule.create` default to `notify_on_settle: true`. Subscribe to durable completion or timer events and wake the caller once for the relevant settlement. `thread.send` returns `{ id, status: "queued", after_turn }` so callers can eliminate races when waiting. `thread.wait({ id, timeout_seconds?, after_turn? })` supports waiting on any authorized thread via event subscription, defaulting to **120 seconds** (`0..=600`, where `0` immediately arms a non-blocking subscription). On timeout (or `0`), it atomically registers a one-shot durable `WatchTrigger::ThreadSettled` watch on the caller thread and returns `{ "next": "end_turn", "watching": true, "watch_id": "..." }`. Yield the turn and let the durable wake-up resume it. Polling and repeated waits that keep an MCP request open are forbidden.

## Secret references

`secret.list` returns vault labels with opaque descriptor IDs. Use the label in `secret.request` (with `mode: "authorize_existing" | "collect_new"`), the direct intent exposed as `octoii_request_secret` for external MCP. The request names a vault label, a purpose, and the exact configured HTTPS MCP consumer shown in the tool description returned by `search()`, such as `example.publish @ https://example.com/mcp`. The host-owned `SecuritySurface` presents those details and requires device authentication for approval. With `authorize_existing`, the user approves an existing label. With `collect_new`, the user enters a credential into the secure field for that request. The model receives the scoped reference after approval.

Collection creates a new label. A collision leaves the existing credential intact. Authenticated input is staged under the exact request and approving device and becomes a named credential when the approved tool effect runs. An interrupted submission can retry with the same input, and an abandoned request leaves the label available. For a thread leased by another device, the approving device needs Secrets write access and a shared coordinator. The execution device uses its own Secrets read and write access to finalize the staged value. A thread approval by itself grants neither permission. Direct peer sync may deliver the thread and vault changes independently, so remote collection requires the coordinator to publish the vault record first.

The approved result contains `secret_ref` and `expires_ms`. Pass the reference in the consumer's declared `octoii_secret_ref` input and the same purpose in `octoii_secret_purpose`. The reference is valid for one call within five minutes on the issuing node, scoped to the thread, bound Harness instance, purpose, and exact tool and HTTPS endpoint. The credential is placed in a sensitive Authorization header for that MCP session. The host strips the reference and purpose from the call arguments, disables redirects and retries, and returns only the operation's settlement. The value stays out of QuickJS, model context, logs, Inspect and repro artifacts. Credential consumers use HTTPS MCP endpoints without URL user info, query strings, or fragments. Other destinations and credential-file delivery require separate host integrations.

## Kernel syscalls and extensions

The kernel owns exactly seven syscall families. This table defines the agent-facing verbs. Typed actions and trigger kinds stay within their owning verb.

| Family | Verbs | Kernel authority |
| --- | --- | --- |
| `thread` | `list`, `read`, `search`, `spawn`, `send`, `wait`, `cancel`, `rebind`, `ask`, `submit_output`, `profiles` | Unified primary key `id`. `spawn` (`subagent \| fork \| group_member`) creates lineage-tracked threads. `send` carries messages, `artifact_ids`, or `include_output_from` merge-back and returns `after_turn`. `wait` waits up to 600s (default 120s) on any authorized thread and arms a durable `ThreadSettled` watch on timeout. `rebind` switches profile, workspace, worktree or host in place after turn settlement. `ask` raises structured `Choice` in the Action Dock. `profiles` lists `HarnessInstance` health. |
| `memory` | `list`, `read`, `search`, `write`, `edit`, `delete` | Long-term `Memory` Scope and transactional shared scratchpads selected by `scope: global \| project \| thread`. Symmetric with `fs.write`/`fs.edit` with CAS `expected_rev`. |
| `artifact` | `list`, `read`, `create`, `update` | Revisioned manifests and immutable FastCDC content addressed by `BlobCap`. Atomic `update` supports text `edits`, file additions/replacements and removals in one revision bump. |
| `view` | `list`, `read`, `open`, `update`, `close`, `send_to_user` | Durable canvas and non-blocking presentation. `open` accepts typed `file`, `diff`, `artifact`, `plan`, `scene` (`octara.scene/1`) or `html` payloads; `send_to_user` emits immediate in-turn Markdown cards. |
| `schedule` | `list`, `read`, `create`, `update`, `delete` | Six pure kernel triggers: `once`, `interval`, `cron`, `webhook`, `thread` (`WatchTrigger::ThreadSettled`) and `external` (generic extension events). |
| `secret` | `list`, `request` | Host-owned `SecuritySurface` and the zero-plaintext agent boundary (`mode: authorize_existing \| collect_new`). |
| `workspace` | `list`, `read`, `create`, `update`, `delete`, `clone`, `hosts`, `relocate`, `worktree`, `git` | Project registration, host bindings, local or cross-host `relocate` (`target_host` + `carry_dirty`), `worktree` and typed `git` (`diff \| checkpoint`). |

Authorize `thread.search` under `thread:read` for each searched thread. `memory:read` authorizes memory and permitted scratchpads, including thread-scoped scratchpads. It confers no transcript access. `thread:read` confers no memory access. Filter both queries and returned records by their respective grants.

- `thread.send` accepts `artifact_ids` as native attachments for images, PDFs and reports. Check source visibility and destination authority, then commit the references with the message so attachments sync across devices and load on demand.
- `view.send_to_user` presents a draft or preview immediately during the current turn. Associate the presentation with that turn. The final response can refer to the delivered item without repeating it.

M4A commits artifact IDs and their source thread with `thread.send`. Native attachment rendering and on-demand loading across thread scopes still need a projection. Model-created scenes accept static Octara nodes and reject host command bindings. Inline HTML uses an ephemeral webview with no external origins or scripts. The `cron` trigger supports a daily local time and time zone.

### Scoped memory and artifact edits

`memory.edit` and `artifact.update` operate on records in Siphon E2EE scopes. External Harnesses can use these operations through the authorized platform surface. `fs.edit` is a `NativeDefault` tool and is disabled for external Harnesses by default. The scoped operations have no filesystem-edit dependency.

`memory.edit` supports targeted `replace`, `append` and `patch` operations without resending the full record. When `expected_rev` is supplied, compare it with the live revision in the write transaction. On conflict, return the current revision to the authorized caller without changing the record. Without `expected_rev`, apply the operation to the current record in the same transaction. Each successful edit advances the revision.

`artifact.update` atomically applies text `edits`, file additions/replacements (`files`, `local_files`), file removals (`remove`), and title changes in a single revision bump. Prepare new immutable FastCDC `BlobCap` values for changed content and retain existing capabilities for unchanged files. Publish the new entries, increment `revision` on the logical manifest `a/<artifact_id>`, and emit `ThreadEvent::ArtifactUpdated` in one atomic commit after the referenced blobs are durable. Views open on that artifact automatically refresh from the committed manifest revision, and inline `:::artifact{id="..."}` / `octoii-artifact://<id>` references animate live updates via ephemeral `LiveEvent` hints without adding a separate document entity.

### Workspace lifecycle

`workspace.list` and `workspace.read` use one project model for Git repositories and ordinary folders. `workspace.create` registers an existing project, `workspace.update` changes its configuration, and `workspace.clone` clones a repository or copies a folder project into an authorized destination and registers it. The owning host validates paths and authority before committing registration and configuration, including `tracked_folders`, the default Profile and project-level `scripts`. `workspace.delete` only removes the registration. Files on disk remain in place.

`workspace.hosts` discovers the local host and authorized hosts paired through `octoii-tunnel` or Remote-SSH. A synced descriptor carries discovery metadata. Executing on the host requires a separate grant.

Workspace references are opaque `workspace_id` values. `Catalog/w/<workspace_id>` owns the per-device `host_bindings` map of `HostCheckout { root_path, git_common_id?, state }`. Thread, Grant, project memory and Artifact records keep the same Workspace reference as bindings change. See [Workspace identity and migration](ARCHITECTURE.md#workspace-identity-and-migration).

| Operation | Effect |
| --- | --- |
| `workspace.relocate({ id, new_path, move_files?, target_host?, carry_dirty? })` | Attach a host binding to a new local path or stage a Git checkout on an authorized `target_host` using `git bundle` and optional dirty patch. Verifies checkout identity before updating the binding. An affected external session is marked `NeedsHandoff { reason: WorkspaceRelocated }`. |

`workspace.worktree` accepts `status`, `list`, `create`, `handoff` and `remove` for Git worktrees. `workspace.git` accepts typed `action: "diff"` (reads the scoped change set) and `action: "checkpoint"` (records Git checkpoints asynchronously through hidden refs). Worktree operations and Git checkpoints require a Git-backed project.

M4A registers local projects and supports configuration changes, cloning, registration-only deletion and verified local relocation. A plain folder can relocate through `move_files: true`, which verifies its directory identity after moving it. Managed Git worktrees support status, listing, creation and removal of clean worktrees. Removing a worktree leaves its branch in place. Cross-host relocation (`target_host`), worktree handoff and relocation of a workspace with an attached external session require M5 executor coordination.

### Thread migration

Same-task moves keep the `Thread` Scope, history and cursor. Record an audit event and advance `ProviderHandleChain` in place when the execution binding changes. Check destination authority and fence dispatch before switching. See the [native and external handoff paths](HARNESS.md#in-place-migration).

| Operation | Effect |
| --- | --- |
| `workspace.worktree({ action: "handoff", thread_id, branch, base_ref, carry_dirty? })` | Switch the Thread to a worktree or branch of the same repository. |
| `thread.rebind({ id?, target: { kind: "profile" \| "workspace" \| "worktree" \| "host", ... }, handoff?, carry_dirty? })` | Rebind the Thread's driver profile, Workspace affiliation (recomputing `Grants`), worktree, or execution host in place after the current turn settles. |
| `thread.spawn({ kind: "fork", from_seq? })` | Start a separate Thread for parallel exploration at the given cursor or the current committed cursor. |
| `thread.send({ id, include_output_from, message?, artifact_ids? })` | Bring a fork's structured output and references back to the target thread with a `PeerExchange` audit event. Preserve both histories. |

M4A applies `thread.rebind` to the calling thread for local `workspace` and `profile` targets after the current turn settles. `thread.send` with `include_output_from` sends the fork's latest stored structured output. Cross-host `rebind` (`kind: "host"`) and transfer of Git state require M5.

### Dirty worktrees

`carry_dirty` has three explicit values. `none` leaves uncommitted changes at the source. `patch` applies a diff at the destination and preserves the source changes. `stash_and_patch` explicitly saves the source edits as a retained stash before applying the patch at the destination. Report any untracked or other changes the transfer cannot represent and preserve them at the source. Verify patch application before publishing a destination binding.

If a checkout change would affect dirty files and the user has supplied no policy, pause before making changes. Octara asks for a choice in one step. Agent tools return `{ needs_choice: "dirty_worktree", summary, options }`, with the affected changes and available strategies. A local `move_files` relocation also requires the user to explicitly approve moving the dirty checkout. Preserve all uncommitted changes under the selected strategy.

### Advisory responses

Migration results and authorized `workspace.list` and `thread.list` results include the same durable `advisories` records projected by Octara. Return them unchanged. Examples include `MigratedSourceRetained`, `NeedsHandoff`, `RateLimitRecovered` and `StaleWorktree`. Agents should proactively explain applicable open advisories in natural language and can show the retained-source actions. [Durable advisories](ARCHITECTURE.md#durable-advisories) defines publication and shared status.

**View old directory** inspects the authorized source. **Keep** records the user's choice. A user or agent can request **Safe cleanup** after explicit user confirmation. The owning host revalidates checkout identity, uncommitted changes and unpushed commits before deletion. The migration tools retain old directories and worktrees. The cleanup action records its outcome on the same advisory. `workspace.delete` remains registration-only.

### User-space integrations

First-party and community integrations share the `Extension`, `Registrar` and `extension.toml` contract, including effect declarations and authorization. Host-coupled tools such as `ssh`, `preview`, `device`, `notify`, `picker`, `share`, `capture`, `audio`, `location` and `usage` live in the private host crate. Protocol and API packages live in the open-source `octoii-works/octoii-extensions` repository. `forge` covers PRs and CI, `issues` integrates GitHub, Linear and Jira, and `workflows` ships standard scripts. High-use packages ship with the release as signed built-in extensions. Hot updates use the same verification and capability approval as other packages. See the [repository boundary](ARCHITECTURE.md#extension-repositories).

Register only the packages supported and enabled on that host. Native OS extensions call Octara modules through explicit grants. The preview extension uses `octara-webview` and the bounded `preview.snapshot` contract. A managed MCP service is configured once and exposed through caller-specific policy.

The flat extension namespace is `tools.<ext_id>.<op>` for every first-party and community package, including tools from managed MCP services. `Registrar` reserves `thread`, `memory`, `view`, `artifact`, `schedule`, `secret`, `workspace`, `mcp`, `fs`, `shell` and `web` as system names. Reject extension IDs that use a reserved name and reject registrations that collide with an existing tool path. Reserving a name adds no kernel syscall family.

### Agentless SSH tools

The `ext-ssh` Cargo feature on `octoii-ext-host` enables the first-party SSH extension. Its manifest registers `ssh.{hosts, exec, pty, read, write, port_forward}` as optional `Platform` tools. External agents discover them through `octoii_execute` under the same `ToolAccess` rules as native agents. `ssh.hosts` returns only the registered hosts authorized for the caller. Each operation resolves a registered host ID and checks its permitted commands, paths or forwarding endpoints. Entries in `~/.ssh/config` provide connection settings and do not grant access.

Audit every requested remote command with `octoii-shell` AST analysis and the declared `Effect`. Require `SignedApproval` bound to the exact command or interactive PTY request and registered host. Each file or forwarding operation also carries its own `Effect` and exact scope. A PTY is an explicit interactive grant. AST analysis covers submitted commands and cannot classify text subsequently typed in the remote shell. Record authorized execution and outcomes in the thread's durable `e/` stream.

Use the host's `ssh-agent` or resolve a typed `SecretRef` from `Secrets` at the approved SSH credential sink. Private keys and passphrases stay out of tool results, model context and scripts. This tool surface serves hosts that cannot run a daemon. For managed workspaces and remote Harnesses, see [Remote-SSH](ARCHITECTURE.md#ssh-access).

## Extension packages

| Form | Package and boundary |
| --- | --- |
| Harness plugin | `~/.octoii/plugins/<id>/harness.toml` launches an ACP stdio endpoint. A community package can describe an existing ACP CLI or a bridge in any language. See [Harness architecture](HARNESS.md#repository-and-drivers). |
| External MCP tool package | `extension.toml` and `SKILL.md` describe an MCP stdio or HTTP endpoint with declared `Effect`, `ToolAccess` and `SecretRef` requirements. The managed host adds approved descriptors to `Registrar`. All eligible agents discover them through CodeMode. |
| Script extension or workflow | `extension.toml`, `.js` or `.ts` sources and `SKILL.md` package logic such as `/committee`, `/handoff` or `/pr-fix-loop`. Run on macOS, iOS and Linux VPS in the same resource-bounded [script engine](#script-execution), with host effects going through authorized tools. Packages supply no native binary. |

### Extension capabilities and trust levels

Every `extension.toml` declares a closed `capabilities` set, such as `memory:read`, `view:write`, `storage:own`, `secrets:own` or `network:<domain>`. The granted object capabilities are the intersection of this declaration, explicit user approval and current caller and host policy. `storage:own` and `secrets:own` resolve only within the extension's private namespace. The owning extension identity comes from the host. Cross-extension state and secret access is denied.

Record the content-addressed SHA-256 hash of each installed community package, covering its manifest and payload. Verify the hash against the locked installation record before activation. If an update requests any new capability, keep the update pending and show the capability delta in `SecuritySurface`. Activate the new package and grants only after explicit user approval. A version change cannot silently expand the grants.

| Level | Execution and grant boundary |
| --- | --- |
| **L0** · QuickJS-NG sandbox | Construct the `octoii-script` `Host` with only the approved `tools.*` subset. Other tools are absent from the JS namespace, discovery and signatures. The VM has no ambient authority. Resource limits and per-call effect policy still apply. |
| **L1** · External MCP or host process | Show the executable or service, network destinations and accessible paths in `SecuritySurface` at install and authorization. Refuse grants the host cannot enforce. A boundary change needs approval. Mutations and other protected operations require an `Effect` check and a verified `SignedApproval`. |

Verify signed built-in packages with `octara-release` before activation. A verified release signature establishes provenance. The locked hash and capability approval still govern installation and updates.

### Declarative scene views

Agents and L0/L1 extensions should prefer `view.open` with a `scene` payload (`octara::declarative::ScenePacket`, `octara.scene/1`). Validate packet bounds, declared bindings and `view:write` before the host lowers it to `FrameScene` for native Metal presentation. Reserve `octara-modules` (`webview`) for browsing, `preview` and heavy JavaScript charts. Apply host content restrictions to `view.open` `html` payloads. Authorized blocking questions use `thread.ask`. Keep executable UI code, native plug-ins and all drawing or styling of `SecuritySurface` under host ownership.
