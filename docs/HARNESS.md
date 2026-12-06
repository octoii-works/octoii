# Provider adapters

The daemon starts the structured adapters through the `ProcDriver` contract. It supports `Direct`, `Acp`, and `Builtin` structured drivers. All three publish normalized Proc entries. A native terminal tool can instead run inside a `Pty` Proc and attach through the terminal protocol. [Proc kernel RFC](rfcs/0001-agent-os-proc-kernel.md)

## Direct and ACP

- Direct starts the registered Codex app-server or Claude stream-json executable. Account registration keeps credentials on the local host. The daemon checks the launch workspace and account and verifies the driver capabilities before accepting the first input.
- ACP requests protocol version 2 and accepts a version 1 negotiation from a compatible agent. The driver reports capabilities from the protocol actually negotiated.
- Proc-scoped MCP routes platform calls through the daemon’s controlled entry points. The provider’s own system prompt stays under the provider’s control. The daemon applies the intersection of Proc authority and the driver’s native mode.

The native window reads the same `ProcEntry` schema regardless of driver. A committed record settles its provisional counterpart by identity. Use `octoii proc read <proc> --since <seq> --json` to page committed entries. `octoii proc watch <proc>` opens the main-screen companion in a terminal. Enter stages a draft and Ctrl+S confirms sending it. Redirected output and `--json` produce newline-delimited events. Approval, failure and unknown execution outcomes have distinct projection states. [Native window](UI_DESIGN.md)

## Durability

The daemon records dispatch reservations before calling a provider. Its lease and checkout generation fence both dispatch and approval. An interrupted delivery remains **Unknown** when the runtime cannot prove its outcome. An offline signature represents intent in the Inbox and becomes an execution receipt only after canonical consumption. [Tools and execution](TOOLS.md)

Remote placement adds an authenticated peer and receiver-side authorization to the same Proc contract. Its required lease, origin fence and migration behavior are specified in [RFC-0001](rfcs/0001-agent-os-proc-kernel.md).

## Pairing a remote command host

1. Register the two checkout directories under the same logical Workspace ID. On the receiver, `octoii session create --workspace <receiver-path> --workspace-id <origin-workspace-id>` registers the local directory and verifies its local filesystem identity.
2. Provision the Session’s current signed roster and recipient-sealed key envelopes. The origin has the canonical writer role. The receiver has read and detached Inbox write access. Install the receiver entry in `<profile>/proc.v1/exec-replicas.json` and the Hub endpoint in `<profile>/proc.v1/hub-endpoints.json`.
3. Verify the origin's `octoii peer identity` and `octoii peer agreement-key` out of band. On the receiver, authorize its Ed25519 identity and enrolled X-Wing public key with `octoii peer grant <origin-id> <workspace-id> <generation> --agreement-key <origin-xwing-hex> --ceiling full`. Export the receiver daemon’s contact with `octoii peer address`. On the origin, install it with `octoii peer route <receiver-id> <contact-file> --name vps`.
4. Launch with `octoii proc spawn --session <session-id> --host vps --checkout <receiver-path> -- <absolute-program> [args]`. Use `--name` to choose a Session-local handle. Passing `--pty` makes the peer command attachable via `octoii proc attach vps/<name>`, with one explicitly acquired controller. `proc send --stdin` accepts a single UTF-8 line up to 240 bytes on an unowned remote PTY with canonical input and echo enabled. `octoii proc read vps/p3 --since 0 --json` reads retained output through the authenticated receiver, and `octoii proc wait vps/p3` waits for Session state to settle. Signed exit receipts can also arrive through the Session Inbox when the origin reconnects.

This launch route currently covers explicit Full-access pipe commands. The receiver revalidates its local registration, grant, current Hub lease and exact action signature. A lost start reply leaves the Proc **Unknown**. Pairing and replica provisioning grant separate privileges. `peer revoke` removes the receiver’s grant for subsequent requests.

On each host, `octoii session relocate-workspace <workspace-id> <destination>` advances the registered checkout generation after local Procs and receiver-side dispatches settle. Recovery resumes the journaled registration change after interruption. Existing approvals and peer grants carry their prior generation. For execution at the new checkout, approve the new receiver generation.
