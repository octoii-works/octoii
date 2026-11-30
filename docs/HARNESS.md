# External Harness architecture

This document defines the v4 boundary for adapting external coding agents. [Architecture](ARCHITECTURE.md) owns host placement, feature isolation and the rollout. [Tools and extensions](TOOLS.md) owns tool discovery and execution authority.

## Repository and drivers

The Rust crates from `octoii-works/octoii-harness` are published on crates.io at `0.0.2` under MIT OR Apache-2.0. They adapt local executables over stdio and stay independent of the closed-source `octoii`, `siphon` and `octara` repositories and Node SDKs. The optional `harnesses` feature lets the daemon compose adapters as a `StepDriver`. The host owns durable delivery, credentials, approval authority and tool exposure. See [Mechanism and policy](ARCHITECTURE.md#2-mechanism-and-policy).

| Crate | Contract |
| --- | --- |
| `octoii-harness-core` | Defines `HarnessAdapter`, `HarnessCapabilities`, `ContinuationIdentity`, the continuation planner, `CanonicalTurnEvent` and `EnvSanitizer`. |
| `octoii-harness-acp` | One Rust client using only stable ACP v1 over stdio (`agent-client-protocol` 5.6.1). Declarative `AcpDialect` descriptors carry launch and account isolation differences. Probe the configured `agy acp`, `opencode acp`, `copilot`, `cursor`, `gemini`, `goose`, `hermes`, `kimi` and `kiro` executables. Admission requires protocol 1. |
| `octoii-harness-codex` | Speaks `codex app-server --stdio` directly. Multiplexes provider threads within one process per `CODEX_HOME`, serialized at launch by a lock on the canonical profile directory. |
| `octoii-harness-claude` | Speaks `claude --input-format stream-json --output-format stream-json` with Rust framing and event normalization. |
| `octoii-harness-plugin` | Loads `~/.octoii/plugins/<id>/harness.toml`. The manifest declares executable and argv, `protocol_versions = [1]`, environment requirements and capability bounds. The process always speaks ACP v1 over stdio, whether it is an existing CLI or a community bridge in any language. |

The three driver families are ACP v1, Codex and Claude. Initialize ACP once at version 1 and reject any other returned version. Use stable v1 create and load, session configuration and permission requests where the agent advertises them. Stream v1 session updates while awaiting the prompt response, which reports the stop reason. This adapter projects standard permission requests and plans. Structured elicitation and provider-specific fork are outside the current adapter contract. Migrate the whole ACP adapter family when the next protocol becomes stable and is deployed by the major CLI providers. [ACP specification](https://github.com/agentclientprotocol/agent-client-protocol/)

### Antigravity frontend contract

Launch the official `agy acp` executable directly, using its documented profile environment and unmodified ACP messages. Use the user-authorized local CLI account for interactive work. The host never extracts or reproduces OAuth tokens, impersonates an agent user-agent or endpoint, overrides the provider system prompt, or runs unattended loops against personal OAuth. Unattended automation requires an explicit API key or a native provider. Use the [UI design](UI_DESIGN.md) for account and attention surfaces.

A provider registered without Resume support reuses its open session. When the session has retired, the next explicit user turn starts a fresh provider session with a recorded Handoff. An interaction withdrawn by the provider is recorded as `Unknown` when the user responds to it. The host cannot query its final disposition through the current adapter contract.

`HarnessCapabilities` is a declared upper bound. Runtime negotiation may narrow it. A missing permission mode, control or continuation operation stays unavailable. Automatic consent cannot stand in for a provider permission mode. Adapters convert provider output to `CanonicalTurnEvent` and correlate it with the correct provider handle and logical turn.

### Native interaction projection

The adapter declares which native questions, approvals, step lists and lightweight same-model exploration subagents it can intercept. Normalize them into `CanonicalTurnEvent` with provider request identity and project through the shared [Live Bus and durable takeover](ARCHITECTURE.md#durable-react-microkernel). Questions and approvals go through `SecuritySurface`. Octoii records the authorized resolution and returns it to the originating native request under the [lease fence](#delivery-approvals-and-lifecycle).

Keep the native tool as the sole route for a projected interaction. Expose complementary Octoii capabilities through the [external Harness routing contract](TOOLS.md#external-harness-routing).

## Account and continuation identity

Each `HarnessInstance` owns a clean, exclusive host-local `profile_dir`. Bind CLI configuration directly to that directory, without symlink overlays or shadow profiles.

| Driver | Profile binding |
| --- | --- |
| Codex | `CODEX_HOME` |
| Claude | `CLAUDE_CONFIG_DIR`. Keep the host `HOME` intact. |
| Gemini and AGY | `GEMINI_HOME`. AGY also sets `AGY_ACP_FORCE_FILE_STORAGE=1`. |
| OpenCode | `OPENCODE_CONFIG_DIR` |

`EnvSanitizer` strips nested session variables, including `CLAUDECODE`, `CLAUDE_CODE_SESSION_ID` and the audited set of 19 inherited `GEMINI_*` and `GOOGLE_*` variables. Keep the exact set in the dialect and test it. Apply the chosen instance's allowed environment after sanitization. Merge `127.0.0.1,localhost,::1` into `NO_PROXY` for the injected local services. Locked, unreadable or missing account credentials yield `Unavailable`. Ambient host credentials are ineligible.

`Catalog` syncs the non-sensitive `HarnessInstanceDescriptor` and `AgentProfile.notes` so an orchestrator can choose workers by intent. Local OAuth files stay in the owning host's `profile_dir`. API keys use the independent `Secrets` scope and the [reference injection contract](TOOLS.md#secret-references).

### Local development account

Use a CLI and daemon built with `harnesses`. In the daemon's data directory, create `harness/<driver>/<instance-id>/profile/` and initialize the provider account in that profile using its documented profile binding. The instance directory, profile directory, configuration file and credential files must be owned by the daemon user and private to that user. Use permissions `0700` for the directories and `0600` for the files.

Save `instance.json` beside `profile/`. This Codex example uses a local OAuth credential file.

```json
{
  "executable": "/absolute/path/to/codex",
  "credential_files": ["auth.json"]
}
```

For secrets stored in Octoii, `secret_refs` maps a provider environment variable to an Octoii secret name. The daemon resolves the value at launch. For built-in ACP providers, set `acp_provider` to the registered dialect ID and provide an absolute `executable` path. For a community ACP provider, set `plugin` to its registered manifest ID. Set `default_mode` and `plan_mode` to the corresponding provider permission modes when supported. Each executable must accept the requested mode during session negotiation.

Create a separate JSON descriptor to sync in Catalog. This descriptor names the `work` account.

```json
{
  "identity": {
    "driver": "codex",
    "host": "REPLACE_WITH_OWNING_DEVICE_ID",
    "instance_id": "work"
  },
  "name": "Work Codex",
  "notes": "Coding account for this workspace",
  "capabilities": ["resume", "steer", "approval_requests", "questions", "step_lists", "exploration"]
}
```

Use the daemon's device ID and an existing registered workspace ID. Supply `--model` when you want a provider-specific model. The command prints the new thread ID.

List only capabilities verified for the configured executable. An explicit steer in an active turn requires `steer` in the descriptor and in the negotiated adapter controls.

```sh
octoii new --workspace-id "$workspace_id" --harness-descriptor codex-work.json
```

### Continuation planning

`ContinuationIdentity` binds the provider handle to its driver, account instance and owning host. The thread stores `DriverBinding` and a monotonic `ProviderHandleChain`. Append explicit lineage for a replacement handle or fork. A fork has its own identity and cannot record itself as a resume.

| Planner result | Condition |
| --- | --- |
| `Reuse` | The bound instance and provider handle still serve the requested configuration. |
| `SwitchInSession` | The same provider session advertises and accepts the requested change. |
| `RestartAndResume` | The original account, driver, host and canonical handle can be verified, and the driver supports real resume. |
| `CreateWithHandoff` | A change of account, driver, host or indexed `cwd` requires a new provider session using the same `Handoff` contract as cross-thread delegation. Credentials and grants retain their existing scope. |
| `Reject` | The required capability, account, authority or verified continuation is unavailable. |

### Handoff

`Handoff` requires `narrative`, unrestricted Markdown for intent, decisions, caveats and next steps. The sender can provide only the narrative. Optional typed anchors let the recipient inspect supporting material on demand.

| Optional field or anchor | Meaning |
| --- | --- |
| `source_thread` and cursor | Anchor to a committed position in the source thread's Siphon `e/` stream. |
| `ViewRef`, `ArtifactId`, `ScratchpadKey`, `GitRef` | Reference existing views, immutable artifacts, shared notes or Git checkpoints with their source identity. |
| `output_schema` | Describe the expected machine-readable output of the recipient. The narrative remains free Markdown. |

Persist the handoff with the dispatch intent. Anchors carry identity and lineage without copying source rows or blob content into the handoff. The recipient resolves only needed ranges or artifacts, subject to source authorization. Cross-host reads use the same references and fetch authorized content on demand. The handoff itself conveys no credentials, grants or provider session authority.

### In-place migration

An external CLI may index its provider session by `cwd`. When the selected checkout moves, mark the affected binding `NeedsHandoff { reason: WorkspaceRelocated }` and surface the durable `NeedsHandoff` advisory. Leave the provider's `~/.claude`, `~/.codex` and instance directories intact. On the next send, resolve the new `HostCheckout` and use `CreateWithHandoff` with authorized thread context. `OctoiiNative` uses the new checkout directly.

`workspace.worktree` handoff changes the checkout or branch within the same Workspace. `thread.move` changes the Workspace and applies destination `Grants`. `thread.handoff` changes the driver or account profile. `thread.migrate` changes the owning host and can transfer authorized Git state as a `git bundle` and optional dirty patch. The native path uses Siphon lease handoff. The external path verifies the target profile and checkout before creating its provider continuation. Fence the original executor before the destination dispatches. Keep the original `Thread` Scope, record the change in its audit stream and advance `ProviderHandleChain` in place for the replacement binding.

Reserve `thread.fork` for parallel exploration. It creates a distinct Thread at an explicit `from_seq` or the current committed cursor. `thread.merge_back` records the selected fork result and references in the target Thread without rewriting either history. The [migration tool contract](TOOLS.md#thread-migration) owns dirty-worktree choices and [advisory responses](TOOLS.md#advisory-responses) reports retained sources.

## Delivery, approvals and lifecycle

- **Write ahead.** Commit the intended turn, lease, binding and dispatch identity before handing it to a provider process. Persist the outcome when confirmed. If the host loses certainty after the handoff, record `Unknown`. Reconcile with the provider when possible. Any explicit reissue has its own logical turn identity. Automatic resend of `Unknown` is forbidden.
- **Fence approvals.** A Siphon fenced CAS resolves the exact pending request and records the `resolvedBy` device. Only the winning resolution can be delivered to the child under the active lease. Reconcile uncertain delivery before any further action using the same `Unknown` rule.
- **Serialize each agent.** Route start, turn, steer, approval, interrupt, wake and stop through one per-agent lifecycle channel. The `ProcessSupervisor` owns drain and teardown. Use `can_stop_runtime()` and `has_pending_wakeup()` to retain the next durable wake. Closing the desktop window detaches the view.
- **Keep directory and workspace identity separate.** `(host, cwd)` describes process placement. `workspace_id` identifies durable registration and policy. A path or a synced descriptor cannot grant host access. Remote launch uses the leased `octoii/exec/v1` boundary defined in [Architecture](ARCHITECTURE.md#three-peer-lanes).
- **Isolate background work.** Use hidden Git refs for asynchronous worktree checkpoints. The job records the captured revision and exposes pending, completed or failed state independently of the Siphon turn checkpoint. Limit Git concurrency across `High > Normal > Background` so maintenance leaves capacity for interactive changes. An optional standalone `octoii-pty` worker owns terminal I/O and lifetime across UI detach and reattach.

M4 validates negotiation, instance isolation, continuation identity and ambiguous delivery. M5 validates remote launch, concurrent approval fencing, Git limits and PTY reattachment on the authorized host.
