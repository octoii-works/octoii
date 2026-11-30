# Octoii

Octoii is a local-first, end-to-end encrypted personal AI OS for native desktop and mobile. A personal thread starts as a simple conversation. The v4 workbench reveals workspace and coding Harness controls as they become relevant. The desktop app and CLI read durable state directly. A resident daemon owns execution and sync, so closing the desktop window leaves active work running.

## v4 architecture

| Dependency | Target version |
| --- | --- |
| Siphon from private Git `devxiyang/siphon` | Tag `v0.0.1` at `aac9a4ed1f832c1f710a39bcb7d888d183fe2de1` |
| Octara from private Git `devxiyang/octara` | Tag `0.1.4` at `ad21f03f` |
| `octoii-e2ee` and `octoii-durable` from crates.io | `0.0.1` |
| `octoii-tunnel` from crates.io | `0.0.2` |
| `octoii-ai` from crates.io | `0.0.2` |
| QuickJS-NG in `octoii-script` | `v0.18.0` |

- **Durable agent.** Siphon owns scope snapshots, leases, native event and inbox streams, checkpoint retention and sync. Octoii owns the conversation state machine, model context, tool policy and replayable scripts.
- **Local-first reads.** The client keeps one bounded transcript projection per opened thread, pages older events without losing the reading position, and reads through `TokioPackReader`. The v4 target archives cold event ranges and advances hot snapshots incrementally across pack rollovers.
- **Authenticated lanes.** `siphon/sync/v1` carries control, `siphon/sync-bulk/v1` carries credit-bound bulk data and `octoii/exec/v1` carries confined workspace and PTY operations.
- **Privacy.** Secrets have a dedicated encrypted scope. The v4 host design adds secure device key custody, local biometric confirmation, and typed UI redaction.
- **Native presentation.** Four shared UI crates compose Octara views. The v4 design uses Liquid Glass for chrome, solid reading surfaces, Fluent Kit controls and borrowed sources for large workspace views.
- **External Harnesses.** The v4 design lets desktop and development hosts opt into the independent open-source `octoii-works/octoii-harness` adapters with `harnesses`. iOS, cloud nodes and edge Hubs default to off. Native and external agents share CodeMode through the execution surfaces in the tool contract.
- **Tool microkernel.** Seven syscall families supply shared capabilities. First-party and community integrations use the same extension contract. `octoii-script` v2 runs CodeMode, durable workflows and script extensions on one metered VM and replay path.

**Implementation status.** M2.5 established the v4 scope schemas and peer lanes. M3 adds Octara `0.1.4` native presentation and trusted prompts, with Siphon M9 Journal storage, RE v3 execution and SY v2 peer sync. The pinned Octara host limitations and the M4 workbench targets are recorded in the [architecture](docs/ARCHITECTURE.md). M4 and M5 cover external Harnesses, tools and remote integrations.

Rust edition 2024 and MSRV 1.100. The Apple deployment baselines are macOS 15.4 and iOS 18.4.

## Optional daemon control plane

Build with the `control-plane` feature and start a foreground daemon with an explicit loopback listener.

```sh
cargo run -p octoii-cli --features control-plane -- daemon --control-plane-listen 127.0.0.1:7171
```

The HTTP/1.1 service provides a capability manifest at `/.well-known/octoii-manifest.json`. Add `?thread=<thread-id>` to `/api/thread`, `/api/thread-events`, `/api/thread-events/stream`, and `/mcp`. Thread events use the native durable cursor. Pass `since=<cursor>` for the next batch of up to 64 events, or send `Last-Event-ID` to resume the SSE stream. MCP exposes the thread and event-batch reads as tools.

Each thread request requires an `Authorization: Siphon <hex>` header containing an encoded `SignedRequest` from a device with `Read` permission in the current thread roster. Use action `1`, the thread's scope and current roster ID and key epoch, a fresh nonce, and a timestamp within 30 seconds. Compute the payload digest with BLAKE3 derive-key context `octoii/v2/control-plane`. In order, hash the daemon device ID bytes, HTTP method, exact path and query, `Last-Event-ID` header bytes, and raw request body. Prefix each field with its byte length as a little-endian `u64` and encode absent fields as empty. Sign the envelope with the device key. Resuming a stream requires a fresh signature for the new cursor.

## Documentation

- [Octoii v4 architecture](docs/ARCHITECTURE.md) covers storage, deployment, peer lanes, Remote-SSH, platform boundaries and milestone gates.
- [Harness architecture](docs/HARNESS.md) defines driver families, account isolation, continuation and durable delivery.
- [Tools and extensions](docs/TOOLS.md) defines `Registrar`, CodeMode, credential references and community packages.
- [Repository instructions](AGENTS.md) defines dependency ownership and implementation constraints.
- [Original implementation specification](docs/IMPLEMENTATION_SPEC.md) records the earlier architecture. Use the v4 architecture for current design decisions.
