# AGENTS.md

## Engineering rules

- Write small Rust functions with clear names and explicit errors. Use typed operations for behavior choices. A boolean that represents data belongs in a config or typed state.
- Choose the simplest design that owns each concept once. Remove obsolete paths in the migration that replaces them. Keep production code free of compatibility shims, legacy aliases and silent fallbacks.
- Follow the active milestone in [Octoii v4 architecture](docs/ARCHITECTURE.md). The target coordinates below guide the rollout. Cargo manifests and `Cargo.lock` describe the current build. Update implementation and lockfiles only when the applicable milestone is authorized.
- Keep Durable ReAct, live/durable convergence and safety invariants in the microkernel. Compose host and product policies through the [six SPI](docs/ARCHITECTURE.md#six-policy-spi). Keep observers off the execution hot path and apply `ToolAccess` at every effect boundary.

## Dependency ownership

- **Siphon** uses private Git `ssh://git@github.com/devxiyang/siphon.git`, `tag = "v0.0.1"`, v4 pin `96d4a655c98b105c455847258710c194a1ac6f2b`. Select the host's `preset-desktop`, `preset-mobile`, `preset-cloud-node`, `preset-edge-hub` or `preset-dst` with `default-features = false`. Keep authentication, leases, native event cursors, archival, GC, sync and sandbox mechanics in Siphon. Use its orthogonal reader, retained, detached and archivable traits at the smallest relevant boundary.
- **Octara** uses private Git `ssh://git@github.com/devxiyang/octara.git`, `tag = "0.1.4"`, v4 pin `ad21f03f07530d44655571422f5ca78924847b1f`. Use Octara's typed styles, theme and material tokens, Fluent Kit, native virtualization, borrowed-source SPI, Inspect and platform modules. Apple hosts use direct Metal. Register OS adapters in the host.
- Keep both private engines as standard Cargo Git dependencies. Never vendor them or commit local source patches. Verify the resolved lockfile revisions when a tag is refreshed.
- Keep the open-source Rust adapters in `octoii-works/octoii-harness` independent of Octoii, Siphon, Octara and Node SDKs. Only execution hosts that opt into `harnesses` link adapters and external process lifecycle code. Leave it off by default on iOS, cloud nodes and edge Hubs. Keep cross-host descriptors pure data in `octoii-core`. Follow the [Harness architecture](docs/HARNESS.md).
- Consume `octoii-e2ee 0.0.1`, `octoii-durable 0.0.1`, `octoii-tunnel 0.0.2` and `octoii-ai 0.0.2` from crates.io. They own cryptographic envelopes and roster checks, external capability interfaces, key-addressed peer transport, and model vocabulary and provider drivers, respectively. Enable Tunnel's `e2ee` feature where roster admission is required.
- Keep JIT-free QuickJS-NG `v0.18.0` isolated in `octoii-script` as the sole embedded C11 runtime. CodeMode, durable workflows and script extensions share one deterministic, bounded execution and checkpoint path. Keep other product crates in Rust and exclude C SQLite and OpenSSL.

## Product and host boundaries

- `octoii-core` owns product Scope schemas, `AgentMachine`, approvals and grants, context compaction, tools and View/ViewRef. `octoii-shell` owns shell AST analysis. Each `Extension` registers its own tools and declared effects through `Registrar`.
- Keep `octoii-runtime` embeddable and `?Send`. Keep UDS listeners, external HTTP/SSE/MCP listeners, webhooks, workspace/PTY hosting and resident services in `octoii-daemon`. The native command path uses Siphon directly. An optional external projection may attach a bridge to the same authorized scope and cursor without placing a bridge worker on the native hot path.
- `octoii-client` owns the serializable command contract and read-side `ReactiveStore`. Use `TokioPackReader`, verified snapshot advancement and Siphon's delta/reset path. Preserve bounded history, per-thread UI state and durable follow-up queues. Desktop and CLI use the resident writer for mutations. Mobile embeds the runtime. Keep HTTP and browser shell layers out of the native state path.
- Preserve the four-crate UI DAG. `octoii-ui` composes `octoii-ui-views` and `octoii-ui-settings`, both over `octoii-ui-core`. UI consumes the client contract and does not open its own writer or run host services. Keep one active transcript viewport and stable logical identities for scroll and copy.
- Keep v4 peer lanes distinct. Use `siphon/sync/v1` for control, `siphon/sync-bulk/v1` for credit-bound bulk, and `octoii/exec/v1` for workspace, PTY and managed effects. Verify per-scope authorization after connection admission. The exec host verifies local workspace registration, live lease and the exact signed command before protected execution. Keep execution receipts durable.
- Remote-SSH carries the same authorized exec contract over an existing SSH route. Keep agentless `ssh.*` separate behind `ext-ssh` and require explicit host registration and operation authorization.
- Limit the kernel tool surface to `thread`, `memory`, `view`, `artifact`, `schedule`, `secret` and `workspace`. Register schemas, exposure, access and effects once in `Registrar`. Use the same `Extension` and `extension.toml` contract for first-party and community integrations. Keep external Harness tools behind `octoii_execute`, the direct `octoii_request_secret` intent or `octoii exec` for PTY agents. Keep extension UI declarative and `SecuritySurface` host-owned. Follow the [tool contract](docs/TOOLS.md).
- Keep Secrets in a separate `HighSensitivity` scope. Treat the device master key as host-custodied through the secure-store module. Keep credentials `Redacted<T>` across state and platform API boundaries. Limit `SensitiveCx::with` to specific reviewed destinations, and keep raw values out of UI semantics, logs, Inspect and repro fixtures. Require host authentication for sensitive reveals and protected approvals.

## Verification and repository hygiene

- Put inline Rust unit tests in a final `#[cfg(test)] mod tests` block. Use deterministic `SimCluster` fixtures for multi-device behavior and real integration tests for transport, storage recovery and default-stack execution.
- Run the tests, strict Clippy, formatting and diff checks for the active milestone. Assert private Git pins and target dependency boundaries. Use redacted headless replay and native evidence for UI acceptance. Keep development profiles and benchmark data isolated from the installed app.
- Ask for explicit confirmation before publicly sharing the user's private Gmail address or deleting, rewriting or repointing an `archive/*` branch. Name the branch and whether it is local or remote.
- Prefer the current conversation. Use scoped subagents when parallel work or independent review improves the result. Default to high reasoning unless the user requests a different effort.
