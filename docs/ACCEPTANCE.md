# Octoii acceptance audit

This record tracks the seven [approved RFCs](rfcs/0000-architecture.md). Numbers refer to the acceptance rows or bullets in document order, excluding table headers. Each entry names the test or fixture to inspect. Partial evidence and open implementation work are called out explicitly. A passing build alone does not close an open item.

## Verification record

The current [JSONL storage audit](STORAGE-AUDIT.md) covers the authoritative log, incremental host protocol, cache validation, fork provenance and limits. The [application interface](../src/api.zig) tests input acceptance, steering, cancellation, fork and restore. The [model audit](MODEL-AUDIT.md) includes historical paid measurements from the previous storage format. These do not establish live-provider acceptance for this revision.

Debug and ReleaseSafe each passed 179 tests on macOS arm64. The [Linux ARM64](LINUX.md#jsonl-verification) Debug build passed the same 179 tests. WASI passed 150 and skipped 29 platform-specific cases. All twelve local Python suites passed, including 25 configuration schema cases. The shared native, C and WASI driver passed 44 runs on each platform. The Linux guest also ran five disk pressure scenarios. Headless Chrome completed a fresh-instance scripted edit on macOS.

## Cross-module behavior

| RFC-0000 case | Evidence | Remaining work |
| --- | --- | --- |
| Shared task, steps 1–4 | [Shared host driver](../probes/embed.mjs) compares direct and scripted read, edit and verification. It restarts before the write hook, changes the file for the conflict case and interrupts after the write. | The C and Wasm workspaces are simulated. Only the native reference modifies a real file. |
| 1. Missing receipt | [Recovery](../src/recovery.zig) tests a duplicate prompt during lookup and a historical input omitted from a compacted cache. | A recovered receipt must leave no new guidance queued. |
| 2. Parallel work with guidance | The shared driver submits two identical reads, returns B first, queues guidance and restores. Only A gets a new attempt. A and B precede the guidance in history. | The race winner and Promise.all order are checked separately in [recovery](../src/recovery.zig). |
| 3–4. Pending hooks | [Recovery](../src/recovery.zig) exercises a saved tool result, a nested hook, and revocation during restart. | Rebinding an offline third-party tool is host-specific. |
| 5. Compaction and model changes | [Compaction tests](../src/compaction.zig) exercise steering, changed baselines, smaller models and restart. | The callback switches to a smaller model and queues two inputs. The stale summary is discarded and both inputs retain their order. |
| 6–7. Failed publication and Shell ambiguity | [Disk recovery](../src/disk.zig), [journal publication](../src/journal.zig), [disk-full probe](../probes/disk_full.py) and the shared host driver cover publication uncertainty, repeated recovery and no repeated Shell execution. | A physical device losing power is outside these fixtures. |

## Per-RFC acceptance

| RFC and rows | Executable evidence | Scope |
| --- | --- | --- |
| 0001, 1–4 | [Memory](../src/memory.zig), [terminal](../probes/terminal.py), [shared host driver](../probes/embed.mjs) | Deterministic turn IDs, steering, late packets, partial parallel cancellation and hook revocation. The terminal fixture flushes response.completed, withholds EOF, queues a final input and verifies one follow-up request with one copy of the input. |
| 0001, 5–7 | [Journal](../src/journal.zig), [compaction](../src/compaction.zig), [retry](../probes/retry.py) | Receipt lookup across a moving head, duplicate failure notifications during publication checks, blocked model reissue, compaction steering and frozen retries. |
| 0001, 8–10 | [Recovery](../src/recovery.zig), [embedding](../src/embedding.zig), [memory](../src/memory.zig), [Code Mode](../src/codemode.zig) | Reverse completion, cancellation before and after checkpoint restoration, mutation reconciliation, output serialization failure and borrowed output. See [failure coverage](STORAGE-AUDIT.md#failure-coverage) for limits. |
| 0002, 1–5 | [Stream](../src/stream.zig), [HTTP fixture](../probes/stream.py) | Bytewise UTF-8, mixed blocks, missing IDs, malformed and incomplete attempts. |
| 0002, tool dispatch boundary | [Provider correction](../probes/provider.py), [shared driver](../probes/embed.mjs), [memory](../src/memory.zig) | A complete but schema-invalid call yields an error under its own ID. Valid siblings proceed. An invalid JSON fragment still invalidates the response. The provider probes inspect both outbound protocols before correcting the call. |
| 0002, 6–9 | [Retry](../probes/retry.py), [projection](../probes/projection.py), [journal](../src/journal.zig) | Duplicate and stale responses, durable calls, model-specific data and request identity. [Active switching](../probes/model_switch.py) checks retry bytes, restart on each side of activation and refusal of mismatched endpoints. |
| 0002, 10–11 | [Provider](../src/provider.zig), [stream](../src/stream.zig), [registered host](../probes/registered.py) | Cumulative usage, explicit deltas, external adapters and ordered projection. |
| 0003, 1–3 | [Memory](../src/memory.zig), [registry](../src/registry.zig) | External tools, recursive calls, revocation and argument rewrites with a new attempt. |
| 0003, 4–6 | [Recovery](../src/recovery.zig), [shared host driver](../probes/embed.mjs) | Prior read results, edit conflicts, distinct tickets and race order. All three hosts restart between identical edits. The first ticket stays resolved and the second returns a version conflict. |
| 0003, 7–12 | [Memory](../src/memory.zig), [Code Mode](../src/codemode.zig), [disk-full probe](../probes/disk_full.py) | Caught rejections, return values, replay conflicts, unacknowledged Shell execution, unsettled calls and bounded execution. Direct history reads run locally, including mixed batches and hook transformations. A script completes 32 sequential history reads in one step. |
| 0004, 1–6 | [Disk](../src/disk.zig), [storage](../src/storage.zig), [disk-full probe](../probes/disk_full.py) | Publication interruptions, partial lines, writer handoff, disk pressure and damaged checkpoint recovery. |
| 0004, 7–10 | [Journal](../src/journal.zig), [recovery](../src/recovery.zig), [Shell logs](../src/shell_log.zig) | Input conflicts, reverse delivery, unknown mutations and independent fork retention. |
| 0004, 11–15 | [Scale](../probes/scale.zig), [events](../src/events.zig), [recovery](../src/recovery.zig), [commit gate](../src/thread.zig) | 100,000 events followed by compaction, divergent caches at identical Seq, malformed records, reads and incomplete head confirmations. |
| 0005, 1–5 | [Context](../src/context.zig), [compaction](../src/compaction.zig), [preparation](../src/preparation.zig) | Thresholds, pinned tasks, complete batches and retained earlier inputs. |
| 0005, 6–9 | [Compaction](../src/compaction.zig), [CLI probe](../probes/compaction.py), [projection](../probes/projection.py) | Separate budgets, stale summaries, atomic replacement and bounded overflow handling. |
| 0005, 10–12 | [Instructions](../src/instructions.zig), [recovery probe](../probes/recovery.py), [history](../src/history.zig) | Subtree checks, precedence, failed reload, stable pagination and expiry. The recovery probe discovers two levels of instructions on the first scripted write. The target stays absent and a sibling write succeeds. |
| 0006, 1–6 | [Shared host driver](../probes/embed.mjs), [C fixture](../probes/embed.c), [embedding](../src/embedding.zig) | Complete traces, stale results, memory growth, copied JSON, corrupt checkpoints, repeated text and identical edits interrupted between calls. |
| 0006, 7–11 | [Config](../src/config.zig), [schema](../probes/config.py), [provider](../probes/provider.py), [terminal](../probes/terminal.py), [recovery](../probes/recovery.py), [login](../probes/login.py) | Endpoint isolation, reload, CLI arguments, piping, edits, broken stdout, terminal input and state restoration. |

## Storage interfaces and limits

- The low-level `thread.Thread` emits load and commit effects in durable mode. The application driver uses a Journal internally. The C and Wasm hosts use JSON control messages and dedicated binary buffers for attachments.
- Normal execution and recovery share the single pure `Thread.apply(PersistedEvent)`. Uncommitted replayable reads execute in memory and replay on crash; side effects and recoverable hooks commit dependencies, script delivery prefixes, and `tool_intent`/`hook_requested` before dispatch; unknown outcomes probe `head` or emit `tool(reconcile: true)` on the original ticket. [Storage audit](STORAGE-AUDIT.md) documents the protocol and host responsibilities.

## Scale result

On macOS arm64 with Zig 0.17.1, `zig build test-scale -Doptimize=ReleaseSafe` wrote 100,000 events followed by one compaction. The ten-message window reopened from a 2,381-byte cache with one segment read (1,043,525 bytes) out of seven. These counters measure journal reads only. The restored Thread retained ten messages and ten locations for 50,000 historical messages. The probe then searches for a term present in 24,997 archived and recent inputs, follows the pagination cursor and reads the second hit. The probe saves the extra turn and 85 index points in a 20,896-byte checkpoint and reopens the Journal again. The first four reads after that restart, at positions 599, 600, 25,001 and 49,989, accessed four segments in total. The measurement excludes the earlier scan that built the index. The probe does not isolate peak memory during search.

## Reproduction

Run the build commands in the [engineering guide](../AGENTS.md), then `zig build test -Doptimize=ReleaseSafe` and `zig build test -Dtarget=wasm32-wasi`. The [Linux bundle](LINUX.md), [embedding driver](EMBEDDING.md), [storage audit](STORAGE-AUDIT.md) and [model probes](MODEL-AUDIT.md) describe their own prerequisites and limits. Live model probes require explicit credentials and incur charges.
