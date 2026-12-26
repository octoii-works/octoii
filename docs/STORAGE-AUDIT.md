# RFC-0004 native storage audit

Scope covers the native disk backend, in-memory storage and Blob ownership, and the deterministic State codec. The native backend assumes a private directory, one cooperating writer, serialized calls, local advisory file locks and atomic same-directory rename. The caller must make the Thread directory durable in its parent before relying on it.

## Findings and corrections

| Boundary | Enforced behavior |
| --- | --- |
| Writer handoff | Opening a writer advances and syncs the generation in the independently locked file. `Disk.checkWriter` checks its path, inode, link count, exclusion of an independent shared open and generation. Lost locks, replacement and handoff at the same revision stop the former writer. |
| Publication | Blob files and their directory are synced before JSONL append. Whole lines roll into the next segment. Changed segments and their directory are synced before temporary State, rename and parent sync. A final writer check precedes successful return. |
| Uncertain outcome | Pending changes bind the change digest and ordered Blob references. Collection and different candidates are blocked. A matching replacement is acknowledged only after checking the touched segment range, staged content and directory sync. An unexpected change of head, including rollback to an older valid State, stops publication. |
| Recovery | State version, checksum, identity, revision and cursor are validated first. The current committed segment must match its length, digest and record sequence before cleanup. Sealed segments are verified on demand. Oversized or malformed committed data reports corruption, and unsupported versions remain distinct. |
| Collection | The writer verifies State and every marked digest before deleting unmarked objects. A damaged live Blob aborts the sweep. Readers own their returned byte copies. A failed sweep can be repeated with fresh marks. |
| Reference identity | `blobs.ReferenceIndex` projects reference IDs and digests for one Thread revision. `Disk.readRef` distinguishes an unknown reference, explicit expiry, unavailable revision, wrong Thread and missing or damaged live bytes. Expiring one identity leaves other references to the same digest live. |

## Integration still required

- The native dispatcher calls `Journal.checkWriter()` before sending model requests and executing tools. It keeps the Journal open throughout dispatch. A successful commit cannot establish future lock ownership. The checks assume cooperating local writers and cannot fence a host that disregards the lock.
- Journal owns retention policy and record semantics. It currently keeps historical overflow and image references and reads physical content by digest. For explicitly expirable raw output, persist a readable summary first, append the target record ID, reference ID and digest in an expiration record, then apply the committed record to the revision-specific index. Rebuild the index from committed records on recovery. Use `readRef` for logical lookups and `ReferenceIndex.mark` together with all checkpoint, replay, pending, fork and active reader roots before sweeping. Never sweep from a partial projection.
- The index reports `NotFound` for unknown references and `Expired` for a tombstone or unavailable snapshot. A referenced object missing from storage reports `Corrupt`. Propagate I/O failures separately. Only the caller knows whether an unknown reference came from a trusted persisted dependency and must then be treated as corruption.
- The live candidate binding is process-local. After restart, restore the authoritative State and reconcile dispatched operations using their original identities. Reopening never authorizes replay of a previous effect batch. The native Journal uses the target revision as its commit ID.

## Verification

The tests inject interruptions around Blob, segment, temporary State, rename and sync boundaries. They also cover partial cross-segment writes, lost acknowledgements, same-revision writer handoff, lock replacement, stale State replay, corrupt dependencies, shared references, allocation failures, fixed CBOR vectors and parser fuzz entry points. These are local filesystem tests with deterministic fault injection. Physical power loss, actual disk exhaustion and remote filesystem behavior were not exercised.

Observed with Zig 0.17.1 on macOS arm64 in the shared working tree. The full installation build ran concurrently with the final regression edits. Both standalone tests below include those edits.

| Check | Result |
| --- | --- |
| `zig fmt --check build.zig src` | Passed on rerun |
| `zig test src/disk.zig` | 20 passed |
| `zig test -O ReleaseSafe src/disk.zig` | 20 passed |
| `zig build test --prefix /tmp/octoii-storage-audit --summary all` | 160 passed |
| `zig build -Doptimize=ReleaseSafe --prefix /tmp/octoii-storage-audit --summary all` | 13 of 13 steps passed |
