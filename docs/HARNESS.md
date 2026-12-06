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
3. Create a signed invitation with `octoii peer invite --workspace <workspace-id> --ceiling full`. Exchange the returned tokens through `octoii peer join <token>` on the indicated hosts. Compare the six-digit SAS on both hosts and pass it through `--sas` when prompted. The completed enrollment registers the signed contacts and the exact receiver grant. Run the daemon with `--no-relay` to restrict it to direct paths.
4. Launch with `octoii proc spawn --session <session-id> --host vps --checkout <receiver-path> -- <absolute-program> [args]`. Use `--name` to choose a Session-local handle. Passing `--pty` makes the peer command attachable via `octoii proc attach vps/<name>`, with one explicitly acquired controller. `proc send --stdin` accepts a single UTF-8 line up to 240 bytes on an unowned remote PTY with canonical input and echo enabled. `octoii proc read vps/p3 --since 0 --json` reads retained output through the authenticated receiver, and `octoii proc wait vps/p3` waits for Session state to settle. Signed exit receipts can also arrive through the Session Inbox when the origin reconnects.

This launch route covers explicitly authorized Full-access pipe and PTY commands. The receiver revalidates its local registration, grant, current Hub lease and exact action signature. A lost start reply leaves the Proc **Unknown**. Pairing and replica provisioning grant separate privileges. `peer revoke` removes the receiver’s grant for subsequent requests.

On each host, `octoii session relocate-workspace <workspace-id> <destination>` advances the registered checkout generation after local Procs and receiver-side dispatches settle. Recovery resumes the journaled registration change after interruption. Existing approvals and peer grants carry their prior generation. For execution at the new checkout, approve the new receiver generation.

Use `--isolation worktree --sync-dirty` to send the tracked text changes against the origin HEAD to a receiver-owned linked checkout. `octoii proc read <host/proc> --diff` returns the completed patch for review. Its `--json` response includes the base commit. The transfer is limited to 512 KiB and 256 tracked paths.

When a Proc entry or tool response spills to a large artifact, the signed Session carries its origin, BLAKE3 digest and size. Use `octoii proc read <host>/artifact:<digest>` to print its verified bytes. The daemon keeps a bounded local artifact cache.

## Peer authority

Authorized agents can read host profiles with `octoii peer list --json` and inspect peer status. A peer change requested by an authorized agent returns a ticket and exit code 2, including in Auto and Full mode. A human reviews the exact operation, target and authorization parameters in the host confirmation surface or with `octoii proc approve <ticket>`. Pairing still requires an SAS check. Install and upgrade verify both the release signature and the binary digest.

## Signed headless releases

Place each package at `<profile>/releases/<arch>-<os>/octoii` with its signed `manifest.json`. The release build links the SHA-256-pinned Siphon archive supplied through `OCTOII_STATIC_SIPHON_ARCHIVE` and `OCTOII_STATIC_SIPHON_SHA256`. `OCTOII_BUILD_RELEASE_VERSION` sets the version reported by that executable. Use `tools/sign_release.swift` on the signing host to sign the built binary with the publisher key in its Keychain. The verifier contains the matching public key.

On Linux, `octoii peer bootstrap ssh://user@host --name vps --ceiling full` checks the signed package before sending any binary bytes over strict host-key-verified SSH. It returns a signed SAS enrollment invitation. The named ceiling limits future workspace grants. It grants no workspace on its own. Systemd user-scoped encrypted credentials require systemd 256 or later. The manual-unlock mode leaves the daemon locked after a restart until an operator unlocks it.

Run `octoii peer upgrade <host>` or `octoii peer upgrade --all` for an explicit upgrade. The receiver verifies a newer signed package before replacing the running executable. The resident supervisor restarts the daemon and the origin verifies its new version through the authenticated tunnel. Active terminal holders remain independent. macOS installations use a consistent code-signing identity so the replacement keeps access to the profile Keychain.
