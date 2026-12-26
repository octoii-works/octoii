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

## Shell output and context forks

Shell capture opens a randomly named 0600 file with an exclusive lock before spawning the process. Raw bytes stream to that file while the model receives a bounded tail. Capture seals the file once and checks the named file against the open handle. Journal verifies the size, link count and BLAKE3 digest before registration. A save failure preserves the command status and preview without advertising a full log. Partial files from failed or interrupted captures can remain on disk. They lack a committed identity and are outside automatic expiration.

A fork uses the source Journal’s latest committed context. Journal selects the summary, pins, uncovered messages and their dependencies. Only selected live Shell entries cross the boundary. Each copy locks the source for reading, writes an exclusive temporary file using the destination I/O context, verifies both hashes, and publishes by a no-overwrite rename followed by directory sync. The child owns independent bytes. An existing target stops the copy. A failed fork must discard its staging directory, including any copies already renamed.

The boundary must preserve complete response batches. The Journal test with two parallel reads completes them in reverse order, tries every internal cut, and checks that all four fail without a revision change. A valid cut after the batch leaves the final answer at the front of the suffix. The source turn comes from the last consumed receipt preceding the suffix, even when another turn has since completed. A fork does not need the covered input body to establish provenance.

The disk tests in `src/recovery.zig` remove a covered log before forking and check that no covered segments are read. They verify that omitted IDs cannot resolve to new messages after appending and forking again. The CLI probes in `probes/compaction.py` and `probes/shell.py` inspect the actual child directory, then reopen the child in a new process.

A pending expiration returns `PendingCommit` until publication is reconciled. A committed expiration returns `Expired` even if a reader still holds the file. A missing live file, unexpected link, changed content or replaced path returns `Corrupt`. Collection checks all requested tombstone rows against the pinned history and State fingerprint before unlinking. It reads each affected segment once per batch. Each unlink requires the writer lock, a nonblocking exclusive file lock, a matching digest and a final path identity check. A busy reader defers cleanup. Retry after an interrupted sweep is safe. Previously removed files and an absent expired-only directory need no further deletion.

The persisted Entry identifies content by size and digest. A same-content replacement completed before opening is indistinguishable across restarts. These guarantees assume the host serializes Journal operations and filesystem users cooperate with advisory locks. A pathname check and unlink are separate system calls. The private Thread directory must remain under host control.

The Shell follow-up passed `zig test src/shell_log.zig` (26 tests including dependencies) and `zig build test --prefix /tmp/octoii-branch-check-0` (188 tests). Formatting passed and the ReleaseSafe installation completed all 13 steps using the same prefix. New cases include an injected destination write failure, a collision, an active reader, an exclusive writer, a replaced name, a changed digest, an incomplete save and a lost acknowledgement.

## Integration boundaries

- The native dispatcher calls `Journal.checkWriter()` before sending model requests and executing tools. It keeps the Journal open throughout dispatch. A successful commit cannot establish future lock ownership. The checks assume cooperating local writers and cannot fence a host that disregards the lock.
- Journal owns retention policy and record semantics. It currently keeps historical overflow and image references and reads physical content by digest. For future expirable Blob types beyond the file-backed Shell logs, persist a readable summary first, append the target record ID, reference ID and digest in an expiration record, then apply the committed record to the revision-specific index. Rebuild the index from committed records on recovery. Use `readRef` for logical lookups and `ReferenceIndex.mark` together with all checkpoint, replay, pending, fork and active reader roots before sweeping. Never sweep from a partial projection.
- The index reports `NotFound` for unknown references and `Expired` for a tombstone or unavailable snapshot. A referenced object missing from storage reports `Corrupt`. Propagate I/O failures separately. Only the caller knows whether an unknown reference came from a trusted persisted dependency and must then be treated as corruption.
- The live candidate binding is process-local. After restart, restore the authoritative State and reconcile dispatched operations using their original identities. Reopening never authorizes replay of a previous effect batch. The native Journal uses the target revision as its commit ID.

## Latest Thread selection

The CLI orders committed Threads by state file modification time. The native store writes an explicit real-clock timestamp to its private temporary file before syncing it. A fast parent compaction and child fork can otherwise share the automatic Linux timestamp. [Linux acceptance](LINUX.md) documents the reproduction and repeated resume checks.

## Input receipts

Journal checkpoint 11 associates each input with its one-based local message position. A zero position after the receipt cursor denotes pending guidance. A zero position before the cursor denotes unprocessed guidance. The same commit publishes the position and the corresponding history message. Receipt rows remain immutable. Reopening a compacted window can fetch a specific receipt by sequence without loading the rest of the prefix.

The Journal fixtures restore a queued turn, lose the confirmation of cancellation or interruption, reconcile, and resend an original ID. The terminal notification preserves receipt order and the original turn is acknowledged once. The disk fixture reopens a compacted Thread, reads one receipt including its pipe boundary and verifies that the fork contains only the pinned message. The original prompt never re-enters model history through the receipt lookup.

## In-memory transition failures

The parallel completion tests in `src/memory.zig` inject allocator failures on a final transformation and on cancellation. Each failed step preserves the time, phase, published history, pending hook and completed sibling. Retrying the event publishes the original order exactly once. A separate Code Mode fixture disables 31 reads while a glob hook remains pending. It checks the tool configuration, revision, settlement bytes, replay order and revoked tickets across allocation failures. Capacity retained by the batch arena can grow during an unsuccessful attempt. Thread teardown releases that arena.

Additional allocation sweeps exercise a single response containing a direct history read, a history search and a scripted read. They retry a completed write receipt, a transformed write result and the final parallel read receipt. Each sweep injects a failure at successive allocator calls until the whole transition succeeds without injection. The original ticket, phase, pending child, replay cursor, batch count and history length must remain available on failure. In the write fixture the retry yields only a read, and a duplicate write receipt is ignored.

Thread rollback retains the current backing allocations of growable lists. It discards newly appended results and response arenas, restores the previous measurement and call positions, and trims the script settlement list to its prior length. QuickJS resource limits still yield a paired script error. Host allocator failures propagate as `OutOfMemory`. A separate QuickJS fixture uses `JS_NewRuntime2` to fail one backing request at a time during startup, bridge compilation, a simulated read, replay and a 1 MiB ArrayBuffer allocation. It requires an allocation error and zero live backing blocks after each run. Small objects inside a QuickJS arena share a backing allocation.

QuickJS-ng 0.18.0 could abort during label resolution when the backing allocator returned null while compiling the bridge. Each runtime now reserves 64 KiB outside its JS heap limit. On a backing allocation failure the allocator uses this block for a small request or releases it before retrying a larger one. The driver rejects the transition at the next engine boundary, even if the fallback allocation succeeded. This test covers individual backing allocation failures. It does not simulate sustained system-wide memory exhaustion.

Persistent storage failures after a successful in-memory step follow the Journal publication protocol. A blocked Thread reports `waiting` and rejects direct events, reissue and compaction. Calls to `pending` and `resumeAfter` cannot expose withheld actions. Successful reconciliation clears the process-local flag. The terminal publication test holds an incoming request across both a pre-publication interruption and a lost acknowledgement. Only the first confirmed delivery starts a new turn.

## Verification

The tests inject interruptions around Blob, segment, temporary State, rename and sync boundaries. They also cover partial cross-segment writes, lost acknowledgements, same-revision writer handoff, lock replacement, stale State replay, corrupt dependencies, shared references, allocation failures, fixed CBOR vectors and parser fuzz entry points. The [Linux storage pressure probe](LINUX.md#optional-storage-pressure-check) separately exercised actual ENOSPC in a dedicated 512 KiB tmpfs. The five cases cover a failed state write before dispatch, an incomplete JSONL line, a 4 KiB prefix of an overflow Blob and uncommitted results from both direct and scripted Shell execution. Each case reopens the Thread twice. Physical power loss and remote filesystems remain outside these tests.

Earlier disk-only baseline on macOS arm64 with Zig 0.17.1. See the [acceptance audit](ACCEPTANCE.md) for the broader verification scope.

| Check | Result |
| --- | --- |
| `zig fmt --check build.zig src` | Passed on rerun |
| `zig test src/disk.zig` | 20 passed |
| `zig test -O ReleaseSafe src/disk.zig` | 20 passed |
| `zig build test --prefix /tmp/octoii-storage-audit --summary all` | 160 passed |
| `zig build -Doptimize=ReleaseSafe --prefix /tmp/octoii-storage-audit --summary all` | 13 of 13 steps passed |

## Missing registrations

After `BindingMismatch`, call `Journal.restoreRequirements(arena)` to inspect the saved phase, options and staged model. Compare the saved identities, names, versions and schemas with local registrations. The host owns the implementations. Treat the catalog as diagnostic data and never register a tool merely because it appears in a checkpoint. The arena owns the decoded strings. This query leaves both the revision and the pending operation unchanged.

The recovery test removes a required external tool twice at a child hook. Restoring the original registration reissues only that hook, then reuses the preceding read result. A separate disk test rejects a different tool version after dispatch and requires reconciliation with the original ticket.

## Asynchronous Zig hosts

Use `Journal.init` with an in-memory mirror of the host store. Drive that Journal exclusively through `begin`, `storageReply` and `continueStorage`. The native disk adapter uses synchronous `step`. The C and Wasm hosts publish a complete snapshot as described in [embedding](EMBEDDING.md).

1. Pass one Thread event to `begin`. When the result is `storage`, keep later application events in arrival order with backpressure. A blocked event remains owned by the caller. Observe `Thread.status()` and the committed revision while saving. Other Thread fields may already contain candidate state.
2. A `commit` borrows its bytes and attachment store until the reply. Keep the Journal at a stable address. Copy new references in ID order with `attachments.objectAt(index)`. Persist their bytes and mapping before publishing the JSONL page and checkpoint. Return `committed` with the original request, commit ID, target revision and cursor. Release only the returned `actions`. A repeated reply is stale.
3. On `commit_failed` with a known unpublished result, retry the frozen candidate using `continueStorage` after resolving the error. For an unknown result the next effect is a head load. Read the authoritative latest head under writer exclusion. A matching candidate digest releases its actions. A matching previous head permits retry. Any other head blocks progress. Do not substitute a historical view. A local allocation failure after remote confirmation also resumes through `continueStorage` without resending a commit.
4. A duplicate input requests the original receipt page at the selected revision. Echo the request identity, including operation and revision, on `loaded`. Missing, expired, failed and corrupt reads remain distinct. Retry the pending lookup with `continueStorage`. Later inputs and model completions remain queued. Successful lookup returns the existing receipt without advancing the revision.

Operations are scoped to one serialized connection. Drain old replies before reconnecting. The host must recover its durable pages and attachments into the local mirror before restoring a Thread. This adapter retains every page in memory. It has no remote paging cache or network transport.

## Append-only transition records

Checkpoint 11 indexes marker sequence numbers separately from receipts, output expiration and messages. Configuration records identify the selected provider by digest and record the revision, tool set and deferred flag. Compaction records identify the covered message boundary and summary digest. The summary itself stays in the checkpoint. A terminal record carries the turn ID and outcome. A retry reuses the same page. An unchanged save adds no marker.

Window recovery subtracts marker, receipt and expiration counts from each physical segment boundary before evaluating pins and the retained suffix. Historical message IDs, Shell output references and fork provenance remain independent of the number of intervening markers. The disk collector validates committed expiration rows before skipping them during Blob marking.
