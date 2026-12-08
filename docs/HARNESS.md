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

## Preview an approved remote loopback service

On the receiver, create a private `browser-ports.json` at the profile root with mode `0600`. Its array entries have `peer` (origin Host ID), `workspace` (Workspace ID), `generation`, and `port`. The receiver also requires the origin’s live workspace execution grant. Use `octoii browser open --client --session <id> --target-host <host> --port 3000 --path /` to open the preview. Closing the pane or losing the authenticated Window connection cancels the lease.

Client HostPort serves passive GET and HEAD requests to the receiver’s `127.0.0.1`. Relative resources under the authorized path can load. Scripts, redirects, cookies, and authorization headers are excluded from that Client path. Ordinary Client URLs retain site behavior within the native origin policy.

## Run headless Browser checks on a Host

Install system Chrome or Chromium on the executor. The daemon looks on PATH and the standard macOS app paths. `OCTOII_CHROME_BIN` accepts a trusted absolute executable path. Hosts with a discovered executable advertise `chromium` in their signed profile.

A peer Host Browser requires a live Full workspace execution grant and an exact receiver `browser-ports.json` publication. The isolated Chromium proxy connects to the approved numeric loopback service. Browser sessions are ephemeral and scoped to the origin Session, current checkout generation, and Agent owner when present. Close a handle explicitly after verifying the page. The daemon also reaps expired and disconnected leases.

`browser observe <handle> --screenshot --json` returns the screenshot's Artifact pointer. Download remotely with `proc read <origin>/artifact:<digest>`. The origin Session signs the evidence, and the executor keeps the PNG in its bounded Artifact cache. Use `browser handoff <block>` for a reviewed Client opening of the recorded URL or HostPort.

## Memory and scheduled work

Builtin, Direct, and ACP receive bounded contextual Memory at turn startup. Pinned notes provide context and the remaining notes appear in a title index for later lookup. Repository scope is bound to the fingerprint captured at human workspace registration. Re-register an existing checkout to enroll its verified repository identity. Driver adapters use the Proc’s own context handoff and leave provider configuration files alone.

`octoii schedule list --json` shows Session tasks and recent runs. Pass a specification file to `octoii schedule create`, or use `-` to read it from stdin. `pause`, `resume`, `run`, `history`, and `rm` take the schedule ID and `--session`. The `--grant-schedule` launch flag authorizes the Agent to request schedules. A periodic Agent schedule requires root Proc depth, at least 60 seconds between runs, and a bounded run budget or expiry. `octoii schedule webhook` accepts a signed envelope bound to the exact task. The scheduler deduplicates authenticated events and keeps the payload digest out of the task’s executable input.

The local resident executes schedules under the source workspace’s authority. Recurring human-owned Spawn tasks and Script tasks that launch a Proc reuse a dedicated Session. Agent-owned tasks retain their source Session and ancestry. A Notify run records its receipt in the source Session and can raise a silent reminder in the connected desktop. Remote placement requires an enrolled scheduler authority.

A scheduled TypeScript preflight can call `tools.proc.status` with an exact local Proc instance in the source Session. It can return quietly or call `tools.proc.spawn` once. Quiet runs record history without creating a Session or raising a notification.

Profile scripts declare shortcuts, picker data, and schedules through the generated `octoii.d.ts`. Use `octoii config check` to evaluate the confined graph before approval. Disk edits take effect after the host reviews the checked graph. A Proc needs `RequestScriptChange` to propose a source change, and a separate human signs its exact diff in Auto and Full mode alike. ToolGateway routes calls from all providers through the resident ExecRouter and the same authorization gates.

The host subscribes on authenticated UDS with `ObserveConfigEvents`. It receives the current approved snapshot at subscription and updates after publication. `GetApprovedConfig` is available for a one-shot read. Failed checks send diagnostics and preserve the last approved snapshot.

## Signed headless releases

Place each resident release at `<profile>/releases/<arch>-<os>/octoii-daemon` with its signed `daemon-manifest.json`. First-time SSH provisioning also requires `octoii` and `cli-manifest.json` in the same directory, signed for the same version and target. Use `tools/sign_release.swift` on the signing host to sign each executable under its packaged basename. The verifier binds that basename and contains the publisher public key.

Build and install both sibling executables together. Set `OCTOII_STATIC_SIPHON_ARCHIVE` and `OCTOII_STATIC_SIPHON_SHA256` for releases that embed the pinned Siphon archive. Set `OCTOII_BUILD_RELEASE_VERSION` consistently when building both executables. For CLI-only integration runs, build the sibling first with `cargo build -p octoii-daemon --bin octoii-daemon` and then run `cargo test -p octoii-cli`.

On Linux, `octoii peer bootstrap ssh://user@host --name vps --ceiling full` checks the signed package before sending any binary bytes over strict host-key-verified SSH. It returns a signed SAS enrollment invitation. The named ceiling limits future workspace grants. It grants no workspace on its own. Systemd user-scoped encrypted credentials require systemd 256 or later. The manual-unlock mode leaves the daemon locked after a restart until an operator unlocks it.

Run `octoii peer upgrade <host>` or `octoii peer upgrade --all` for an explicit upgrade. The receiver verifies a newer signed package before replacing the running executable. The resident supervisor restarts the daemon and the origin verifies its new version through the authenticated tunnel. Active terminal holders remain independent. macOS installations use a consistent code-signing identity so the replacement keeps access to the profile Keychain.
