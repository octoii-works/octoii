# RFC-0004 storage audit

> Historical reference for the [archived runtime](https://github.com/octoii-works/octoii/tree/archive/agent-runtime-v1). See the [roadmap](ROADMAP.md) for current coverage.

> This audit covers the event journal at `0d31a773`. The [Active Segment design](rfcs/0004-storage.md) has separate recovery and publication criteria.

## Publication

The authoritative store is the sequence of LF-terminated JSON batches in `journal/` and referenced Blob bytes. The optional `checkpoint.json` is a cache. Only the current format is accepted. No migration is performed.

- Each batch has a consecutive range from `expectedSeq + 1` to `endSeq`. The digest covers the previous prefix, range, version, ordered Blob digests and exact event array bytes. The next prefix is BLAKE3 of the concatenated previous prefix and batch digest. The initial prefix is 32 zero bytes.
- [Disk](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/src/disk.zig) holds a writer lock with a generation check. It persists new objects before appending a complete batch, synchronizes the file and synchronizes the directory on roll-over. Segment names contain the starting Seq. A partial final line is discarded on reopening. A complete line with a bad digest fails verification.
- [Thread](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/src/thread.zig) withholds actions until acknowledgement. A duplicate or stale acknowledgement cannot release another operation. When publication is uncertain, provide the authoritative head. The candidate end Seq alone is insufficient. The final batch digest must also match. A retry at the old head requires its original prefix. A sequence conflict must be resolved before retrying.
- A Thread can have one outstanding receipt lookup or one outstanding commit. The lookup owns the input bytes until resolution. Model reissue, compaction and checkpoint export wait for the exchange to finish. Once a head probe starts, duplicate failure notifications cannot authorize a retry or replace the probe ticket.
- Publication and external execution have separate outcomes. A confirmed write intent can survive without a confirmed result. In this case the host must reconcile the original operation. Unknown Shell execution remains waiting.

## Checkpoint and replay

The [Journal driver](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/src/journal.zig) tries to cache state every 32 confirmed batches processed by that driver and at explicit compaction and fork boundaries. A cache write failure leaves the journal authoritative. The JSON checksum covers the exact serialized checkpoint body. Editing or reformatting the body invalidates the cache. The checksum and prefix are consistency checks for trusted storage.

The disk opener derives the head prefix from the current segment. A checkpoint is eligible only when its identity, format and checksum match. Folding its tail must link each previous prefix and end at the authoritative head digest. A same-length checkpoint from another branch of the same Thread is discarded. Missing or invalid caches fall back to full replay. Full replay validates the chain from zero. The accelerated path does not reread every sealed segment to detect old physical damage.

`Journal.restoreWindow` retains the pins, uncovered messages, receipt information needed by that window and pending or unprocessed inputs. The [window map](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/src/window.zig) translates between stable history positions and a dense array of pins followed by the uncovered suffix. Covered, unpinned messages consume no message or location slots. The compacted event records both a local position and the journal Seq that produced it. Model requests restore the provider binding recorded in `request_prepared`. Receipt lookup returns the prior turn without queuing the input again.

`Journal.restore` requests complete history. An idle Thread can also load its complete history with `Journal.hydrate`. Ordinary scripts and reads of visible references need no archive replay. For archive queries, the native driver verifies the committed digest chain one segment at a time. It applies message-producing events through the requested range and frees each completed turn after processing it. Expiration comes from the active Thread's Shell log records. Only a requested `blob://` attachment loads image bytes.

The checkpoint carries the execution phase. Cancellation awaiting a mutation result is represented by `resolving_mutation`. The driver rejects caches that lack the action, slot, result or script required by their phase. Restoring an idle Thread leaves no work to reissue. An active Thread can accept steering before the host calls `resumePending`.

A cancellation checks the pending action and its phase both during execution and replay. A dispatched write, Shell command or mutating external call keeps its original ticket until the host reports the outcome. A checkpoint followed by a cancellation in the journal tail follows the same rule. For parallel reads, cancellation skips finished slots and preserves their result positions. The driver publishes cancellation effects and terminal events only after commitment.

Event replay and checkpoint restoration share the [script and parallel slot copy routines](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/src/owned.zig). Each slot retains the sequence of its result even when siblings complete out of order. Full restoration resolves script images before resuming execution. Archive scans only project messages, so they skip the script's intermediate image data.

The native driver records a sparse index at committed idle boundaries. A point contains the message count, event sequence, prefix digest and active tools. The last point advances with each completed turn until it is at least 512 messages past its predecessor. The index fits in at most 513 points. The optional `archive` field in `checkpoint.json` holds these points under the checkpoint checksum. If adding the index exceeds the byte limit, the driver retries without it.

The driver restores points only after checking the checkpoint and journal tail against the live head. It ignores an out-of-order or out-of-range index while retaining the window. An archive scan can rebuild missing coverage from batches ending in completed turns. The driver checks the full chain before publishing rebuilt points.

For an indexed point read, the driver checks the live head, starts from the preceding boundary and verifies through the closing digest before returning data. Appends preserve stable boundaries. Unrelated segments are not rechecked during this lookup. Large turns can span several segments. Searches and reads beyond the indexed range still scan the journal.

BM25 retains frequencies and snippets for matching messages. In one `driveStorage` call the driver caches up to 16 matching records of at most 4 KiB each for follow-up text reads. Peak memory depends on the largest turn, batch and segment, the number of matches and model configuration changes. Unprocessed guidance, Shell metadata and uncompacted inputs can still enlarge caches. The standalone embedded checkpoint exporter retains the full in-memory history and has an 8 MiB limit. Hosts can always retain their journal without exporting that checkpoint.

## Fork and retention

A fork publishes one batch with a header, provenance-only citation events and one local event per inherited message. Citation IDs cannot resolve to child message bodies. Each inherited message records its parent Thread, originating turn and journal Seq. A fork copies only the latest summary, pins, uncovered suffix and required attachments and logs. It carries no input receipts or dispatch permits. The child has its own writer and model usage baseline.

The native host verifies Shell logs before passing their metadata with the tool result. A restart can reconstruct the file identity even when no checkpoint was saved. Expiry first publishes a tombstone, then verifies the corresponding record and file before deletion. Readers and recovery dependencies can defer deletion. Identity is content-based across restarts. A byte-identical replacement made before reopening may be indistinguishable. Blob sweeping requires a complete set of live roots.

## Failure coverage

- [Recovery](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/src/recovery.zig) exercises divergent checkpoints, edited cache bytes, pins, historical input lookup and replay after a new append.
- [Thread tests](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/src/thread.zig) withhold an edit on an incomplete head response and release it once the matching digest arrives.
- [Embedding](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/src/embedding.zig) tests a final output allocation failure. The prior ABI view stays visible. Repeating the exact delivery retries serialization without running the transition again. An error during application of already committed facts fences the instance and requires reopening. Exhaustive allocation fault coverage for all transitions remains open.
- [Linux pressure tests](../probes/disk_full.py) fill an isolated tmpfs during intent publication, history append, image Blob creation and direct or scripted Shell completion. Each case checks two restarts.
- Run `zig build test-scale -Doptimize=ReleaseSafe` for the [scale fixture](../probes/scale.zig). It writes 25,000 turns with four events per turn and a final compaction, then verifies that reopening reads one segment and retains ten messages and ten locations. [Recovery tests](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/src/recovery.zig) cover repeated compaction, lookup after restart and allocation failure during window restoration. The startup counters exclude the directory scan and checkpoint. A separate counter covers four point reads after saving the rebuilt index and reopening the Journal again.
