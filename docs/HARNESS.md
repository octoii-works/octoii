# Provider adapters

The daemon supports `Direct`, `Acp`, and `Builtin` structured drivers. All three publish normalized Proc transcript items. A native terminal tool can instead run inside a `Pty` Proc and attach through the terminal protocol. [Proc kernel RFC](rfcs/0001-agent-os-proc-kernel.md)

## Direct and ACP

- Direct starts the registered Codex app-server or Claude stream-json executable. Account registration keeps credentials on the local host. The daemon checks the launch workspace and account and verifies the driver capabilities before accepting the first input.
- ACP requests protocol version 2 and accepts a version 1 negotiation from a compatible agent. The driver reports capabilities from the protocol actually negotiated.
- Proc-scoped MCP routes platform calls through the daemon’s controlled entry points. The provider’s own system prompt stays under the provider’s control. The daemon applies the intersection of Proc authority and the driver’s native mode.

The Workbench reads the same transcript schema regardless of driver. A committed record settles its provisional counterpart by identity. Approval, failure and unknown execution outcomes have distinct projection states. [Workbench and Stage](UI_DESIGN.md)

## Durability

The daemon records dispatch reservations before calling a provider. Its lease and checkout generation fence both dispatch and approval. An interrupted delivery remains **Unknown** when the runtime cannot prove its outcome. An offline signature represents intent in the Inbox and becomes an execution receipt only after canonical consumption. [Tools and execution](TOOLS.md)

Remote placement adds an authenticated peer and receiver-side authorization to the same Proc contract. Its required lease, origin fence and migration behavior are specified in [RFC-0001](rfcs/0001-agent-os-proc-kernel.md).
