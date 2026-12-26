# Octoii acceptance audit

This record tracks the seven [approved RFCs](rfcs/0000-architecture.md). Numbers refer to the acceptance rows or bullets in document order, excluding table headers. Each entry names the test or fixture to inspect. Partial evidence and open implementation work are called out explicitly. A passing build alone does not close an open item.

## Verification record

On 2026-12-27 macOS arm64 passed all 215 Zig tests in Debug and ReleaseSafe, the ReleaseSafe install, the formatting check and 12 Python suites including schema validation. WASI passed 173 tests and skipped 42. The shared host driver checked 50 runs. The [browser test](EMBEDDING.md#browser-fixture) ran a scripted edit across two Chrome WebAssembly instances. [Linux](LINUX.md) covers ARM64, emulated x86_64 and disk-full recovery. [DeepSeek](MODEL-AUDIT.md) covers 23 live scenarios with 54 relay requests.

## Cross-module behavior

| RFC-0000 case | Evidence | Remaining work |
| --- | --- | --- |
| Shared task, steps 1–4 | [Shared host driver](../probes/embed.mjs) compares direct and scripted read, edit and verification. It restarts before the write hook, changes the file for the conflict case and interrupts after the write. | The C and Wasm workspaces are simulated. Only the native reference modifies a real file. |
| 1. Missing receipt | [Journal](../src/journal.zig) window restore temporarily removes the receipt segment. Lookup fails without advancing the ticket, receipt count or revision. Restoring the segment returns the original turn. | The [asynchronous test](../src/recovery.zig) blocks both later input and a final model response during lookup, including after a missing page. Only the matching retry recovers the original turn. |
| 2. Parallel work with guidance | The shared driver submits two identical reads, returns B first, queues guidance and restores. Only A gets a new attempt. A and B precede the guidance in history. | The race winner and Promise.all order are checked separately in [recovery](../src/recovery.zig). |
| 3–4. Pending hooks | The driver checks cancelled result transformations, nested parent tickets, offline hooks and explicit revocation. | [Recovery](../src/recovery.zig) removes the registration twice, identifies the missing version and restores the original child hook without repeating a completed read. |
| 5. Compaction and model changes | [Compaction tests](../src/compaction.zig) exercise steering, changed baselines, smaller models and lost acknowledgements. | The callback switches to a smaller model and queues two inputs. The stale summary is discarded and both inputs retain their order. |
| 6–7. Failed publication and Shell ambiguity | [Disk recovery](../src/disk.zig), [journal publication](../src/journal.zig), [disk-full probe](../probes/disk_full.py) and the shared host driver cover publication uncertainty, repeated recovery and no repeated Shell execution. | A physical device losing power is outside these fixtures. |

## Per-RFC acceptance

| RFC and rows | Executable evidence | Scope |
| --- | --- | --- |
| 0001, 1–4 | [Memory](../src/memory.zig), [terminal](../probes/terminal.py), [shared host driver](../probes/embed.mjs) | Deterministic turn IDs, steering, late packets and hook revocation. The terminal fixture flushes response.completed, withholds EOF, queues a final input and verifies one follow-up request with one copy of the input. |
| 0001, 5–7 | [Journal](../src/journal.zig), [compaction](../src/compaction.zig), [retry](../probes/retry.py) | Receipt identity, terminal acknowledgement loss, blocked input, compaction steering and frozen retries. |
| 0001, 8–10 | [Recovery](../src/recovery.zig), [embedding](../src/embedding.zig), [memory](../src/memory.zig), [Code Mode](../src/codemode.zig) | Reverse completion, mutation reconciliation, allocation failure sweeps and borrowed output. See [failure coverage](STORAGE-AUDIT.md#in-memory-transition-failures) for limits. |
| 0002, 1–5 | [Stream](../src/stream.zig), [HTTP fixture](../probes/stream.py) | Bytewise UTF-8, mixed blocks, missing IDs, malformed and incomplete attempts. |
| 0002, tool dispatch boundary | [Provider correction](../probes/provider.py), [shared driver](../probes/embed.mjs), [memory](../src/memory.zig) | A complete but schema-invalid call yields an error under its own ID. Valid siblings proceed. An invalid JSON fragment still invalidates the response. The provider probes inspect both outbound protocols before correcting the call. |
| 0002, 6–9 | [Retry](../probes/retry.py), [projection](../probes/projection.py), [journal](../src/journal.zig) | Duplicate and stale responses, durable calls, model-specific data and request identity. [Active switching](../probes/model_switch.py) checks retry bytes, restart on each side of activation and refusal of mismatched endpoints. |
| 0002, 10–11 | [Provider](../src/provider.zig), [stream](../src/stream.zig), [registered host](../probes/registered.py) | Cumulative usage, explicit deltas, external adapters and ordered projection. |
| 0003, 1–3 | [Memory](../src/memory.zig), [registry](../src/registry.zig) | External tools, recursive calls, revocation and argument rewrites with a new attempt. |
| 0003, 4–6 | [Recovery](../src/recovery.zig), [shared host driver](../probes/embed.mjs) | Prior read results, edit conflicts, distinct tickets and race order. All three hosts restart between identical edits. The first ticket stays resolved and the second returns a version conflict. |
| 0003, 7–12 | [Memory](../src/memory.zig), [Code Mode](../src/codemode.zig), [disk-full probe](../probes/disk_full.py) | Caught rejections, return values, replay conflicts, unacknowledged Shell execution, unsettled calls and bounded execution. |
| 0004, 1–6 | [Disk](../src/disk.zig), [storage](../src/storage.zig), [disk-full probe](../probes/disk_full.py) | Write, sync and rename boundaries, ENOSPC, split segments, cursor identity, writer handoff and damaged snapshots. |
| 0004, 7–10 | [Journal](../src/journal.zig), [recovery](../src/recovery.zig), [Shell logs](../src/shell_log.zig) | Input conflicts, reverse delivery, unknown mutations and independent fork retention. |
| 0004, 11–12 | [Journal](../src/journal.zig), [storage](../src/storage.zig) | The 100,000-row fixture checks exactly two segment reads and 45,696 bytes with ten visible messages. Cursor vectors, truncation and invalid lengths run separately. These counters cover history reads only. |
| 0005, 1–5 | [Context](../src/context.zig), [compaction](../src/compaction.zig), [preparation](../src/preparation.zig) | Thresholds, pinned tasks, complete batches and retained earlier inputs. |
| 0005, 6–9 | [Compaction](../src/compaction.zig), [CLI probe](../probes/compaction.py), [projection](../probes/projection.py) | Separate budgets, stale summaries, atomic replacement and bounded overflow handling. |
| 0005, 10–12 | [Instructions](../src/instructions.zig), [recovery probe](../probes/recovery.py), [history](../src/history.zig) | Subtree checks, precedence, failed reload, stable pagination and expiry. The recovery probe discovers two levels of instructions on the first scripted write. The target stays absent and a sibling write succeeds. |
| 0006, 1–6 | [Shared host driver](../probes/embed.mjs), [C fixture](../probes/embed.c), [embedding](../src/embedding.zig) | Full trace equality, no process capability, a one-slot host queue, stale completions, copied output, malformed CBOR and Wasm memory growth. The queue fixture tests host ordering. Native publication is tested separately with real Journal faults. |
| 0006, 7–12 | [Config](../src/config.zig), [schema](../probes/config.py), [provider](../probes/provider.py), [terminal](../probes/terminal.py), [recovery](../probes/recovery.py), [login](../probes/login.py) | Endpoint isolation, reload, CLI arguments, piping, edits, broken stdout, terminal input and state restoration. |

## Storage interfaces and limits

- The [Journal](../src/journal.zig) exposes a typed asynchronous exchange for Zig hosts. [Recovery tests](../src/recovery.zig) check wrong revisions, stale attempts, an unknown publication outcome on each side of the commit, failed receipt reads and an image attachment. This path uses a local in-memory mirror. The native disk adapter remains synchronous. The C and Wasm adapters exchange complete snapshots and rely on the host for publication ordering.
- Configuration, compaction and terminal records have independent JSONL sequence numbers. The restore test verifies digest-only summary metadata, lost terminal confirmation and no duplicate rows on an unchanged save. Disk tests exercise expiry and Blob collection across these records. [Storage audit](STORAGE-AUDIT.md) documents the protocol and remaining host responsibilities.

## Reproduction

Run the build commands in the [engineering guide](../AGENTS.md), then `zig build test -Doptimize=ReleaseSafe` and `zig build test -Dtarget=wasm32-wasi`. The [Linux bundle](LINUX.md), [embedding driver](EMBEDDING.md), [storage audit](STORAGE-AUDIT.md) and [model probes](MODEL-AUDIT.md) describe their own prerequisites and limits. Live model probes require explicit credentials and incur charges.
