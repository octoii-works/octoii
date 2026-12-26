# Embedding Octoii

The native static library and the WASI Preview 1 reactor use the same [C interface](../include/octoii.h). ABI v1 freezes the twelve functions declared in the header, their ownership rules and the numeric constants. Other symbols in the static archive are private. Incompatible changes require a new ABI version. Check the event schema separately with `octoii_wire_version` (currently 6). Snapshot compatibility has a separate version and checksum. Only restore trusted snapshots created by the same build. The checksum detects accidental corruption and does not authenticate a snapshot.

## Build and exercise

```sh
zig build embed native-probe -Doptimize=ReleaseSafe
cc -std=c11 -Izig-out/include probes/embed.c zig-out/lib/liboctoii.a -lm -o zig-out/embed-host
zig build embed -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe
node probes/embed.mjs zig-out/bin/octoii-native-probe zig-out/embed-host zig-out/bin/octoii-reactor.wasm
```

The C program uses a line-based test transport. The native reference uses a temporary file and disk journal. The JavaScript driver supplies the same fixed model replies, timestamps, seed and file versions to the C and Wasm hosts. It compares every event and effect batch across all three hosts. Direct and scripted edits cover success, a concurrent edit and cancellation after dispatch. Each scenario interrupts during a before hook and again before the operation result is recorded. The driver checks the final file and counts tool dispatches. The Wasm host needs no JSPI or preopened directories.

The driver also restores a retry timer, rejects stale replies and checks that disabling an offline tool invalidates its outstanding hook ticket. C and Wasm simulate a cancelled shell operation without launching a command. Two restarts must return only the original reconciliation request. Both hosts repeatedly create and destroy handles, reject malformed CBOR without replacing borrowed output, then cancel with a valid CBOR event. Zig tests inject allocation failures during a transition.

## Platform requirements

Use Zig 0.17.1 and a matching target for the host and library. Native clients need a C11 compiler, libc and the platform math library. The CLI uses POSIX terminal and process facilities. The local macOS arm64 run used a 27.2 deployment target. Build for an older platform explicitly before deploying there. The [Linux acceptance record](LINUX.md) covers ARM64 musl execution and x86_64 checks under user-mode emulation. CI also runs the native Linux suites and checked x86_64 musl executables. These are validation targets, with no claim of compatibility on older systems.

The reactor needs wasm32 linear memory and WASI Preview 1 reactor initialization. The JavaScript example needs BigInt support for i64 and Node's WASI API. CI targets Node 24 and local measurements use Node 26.15.1. Only the twelve ABI functions, memory and `_initialize` are exported.

## Drive one Thread

1. Call `octoii_create` with the ABI version, setup JSON bytes, length and the address of a handle slot. The function clears the slot on failure. All calls for the same handle must be serialized.
2. Pass one event to `octoii_step` with the wire version and format. On success, read the batch and snapshot with `octoii_data` and `octoii_size`. Input buffers may be released immediately. The returned bytes are borrowed until the next successful transition or destruction. Copy both before starting asynchronous work. A host copy failure can be retried by reading those buffers again.
3. In durable mode, atomically persist the complete snapshot under a single-writer lease before publishing **any** batch effects. Resolve ambiguous storage outcomes before proceeding. Never submit the same event again to recover a lost acknowledgement.
4. Process the whole batch. An `accepted` receipt may precede a model request. Several `invoke_tool` effects can be outstanding. Route responses by the complete ticket, including attempt. Execute only `invoke_tool` effects. Apply host policies at the point of access and keep credentials and real handles outside the instance.
5. To restart, create a fresh handle with the same Thread ID and compatible options. Use `octoii_restore` with the snapshot and desired batch format. Persist its replacement snapshot and drive the returned batch normally. A non-null `reconcile` field means the original action might already have happened. Send a result on its original ticket only after establishing the outcome. Keep waiting if the outcome is unknown.
6. Stop delivering callbacks to the old handle before calling `octoii_destroy` exactly once. Destruction frees memory without cancelling external work. To cancel a turn, submit a cancel event and resolve outstanding mutations.

## Tool hooks

A `configure` event can include a `binding` with `provider_identity` and `image_input`. During a turn the selection takes effect at the next logical request or when the turn ends. Route each `request_model` by its `binding` and `config_revision`. Keep the previous endpoint available for retries, including after restart. The restored snapshot carries the active and staged identities. The host resolves them locally. Incompatible provider data is omitted from projected requests and remains available if the original model returns.

Wire version 6 accepts `none`, `mutations` or `all` for each hook scope. Both default to `none`. A host can log, modify or skip calls independently of the terminal. Respond to `run_hook` with `hook_resolved` and the exact ticket. Its `outcome` is `proceed`, `skip` or `failed`. Optional replacement arguments on `proceed` trigger another hook attempt. Respond to `run_after` with `transformed` and the same ticket. Do not dispatch an operation twice while waiting for a callback. Only the current message and snapshot layouts are supported.

The shared driver also restarts a script at the second of two identical edit hooks. A duplicate hook reply and a delayed result from the first edit produce no effects. The second edit uses its own operation ID and receives a version conflict. The native driver checks the actual file contents.

The shared driver interrupts a result hook after the host submits a successful read, restores the snapshot, then cancels the turn. It repeats the sequence with two parallel reads on the same Thread. A third turn must see three results with the observed status and version. The original text, file paths and late transformations must be absent. Each host runs the same events and compares its batches with the native reference.

With `after_tool_call` set to `all`, a read of `history://` or `blob://`, a scripted history search and the enclosing `execute` each produce their own result hook. A child names its parent operation. After the final child settles, the parent hook uses the original execute ticket. The next operation still advances past the children. Reopening a pending parent result requires only the recorded result and ticket. A late child transformation cannot complete the parent.

The shared host driver also uses a one-slot ordinary event queue. It completes the second of two identical reads first, restores the first with a fresh attempt and verifies that queued guidance follows both results. At the turn boundary it fills the queue, applies an independent confirmation callback and then submits the queued input. Repeated input and old cancellation packets cannot start another turn. This adapter-level test complements the Journal tests for unresolved publication.

## Validation errors

Wire version 6 represents a schema-invalid call in request history as `call.action.invalid`, with the original `name`, JSON `arguments` string and a diagnostic `reason`. Its result has the same call ID, outcome `failed` and rejection `invalid_arguments`. This variant is only a record. It never appears as an invocable tool or as a hook request. A host should dispatch only the operations in `invoke_tool`. A valid sibling in a complete response may run and survive restoration independently.

## Unprocessed input

Wire version 6 includes `finished.unprocessed`, an ordered array of input IDs. These inputs were accepted during the turn and never injected into a model request. The array is empty after success. Display the matching guidance from the host’s input records. The batch omits its text. A duplicate input with the same ID and contents only acknowledges its original turn. Use a fresh ID if the user explicitly submits the guidance again.

## Script scheduling

Wire version 6 supports a zero-delay script continuation. When the effect is `schedule_timer`, persist the snapshot and enqueue a single `timer_fired` event on a later host iteration. Echo the complete effect payload, including the parent ticket and the job count. Never run a tool while the script is still assembling a batch. A stale or duplicate wake has no effect.

```json
{"v":6,"event":{"now_ms":5,"data":{"timer_fired":{"ticket":{"thread":7,"turn":1,"operation":2,"attempt":1},"jobs":128}}}}
```

The live handle retains a suspended QuickJS runtime between slices. The durable snapshot contains only the script input, ordered settlements and last yielded job count. A restored wait returns the original timer. Its acknowledgement rebuilds the queue to that cursor and continues without repeating completed tools. Cancellation discards the live runtime. Each slice allows 128 pending jobs, with a total of 1,024 per script. Synchronous loops are subject to the independent interrupt budget.

The header still exports ABI v1. Use wire version 6 for setup, events, batches and restore calls. Snapshot envelope version 6 and Journal checkpoint version 11 only accept the current layout.

## Wire examples

Setup is UTF-8 JSON. The example declares a virtual workspace with no process capability.

```json
{"v":6,"id":7,"options":{"seed":43,"before_tool_call":"mutations","tools":{"shell":false}}}
```

Example JSON events in order (use the ticket returned by the model request):

```jsonl
{"v":6,"event":{"now_ms":1,"data":{"input":{"id":1,"text":"Hello"}}}}
{"v":6,"event":{"now_ms":2,"data":{"response":{"ticket":{"thread":7,"turn":1,"operation":1,"attempt":1},"value":{"text":"Hello!"}}}}}
```

JSON events and batches follow [Input and Batch](../src/embedding.zig) and [Event and Effect](../src/thread.zig). Use decimal strings for integers outside JavaScript's safe range. The host sends complete normalized responses only. A stream that fails before completion must produce an interrupted event. Use `tools_changed` to restrict or restore tools within the original capability ceiling.

On a retryable transport failure, use `model_failed` with the original ticket, reason (`transport`, `rate_limit` or `temporary`), any known usage and `retry_after_ms`. When the batch contains `wait_model`, persist the snapshot, schedule the absolute `due_ms` using the same time base as `now_ms`, then send `retry_due` with the new ticket. A premature or stale wakeup cannot dispatch a request. The adapter supplies the original provider and unchanged request bytes. A restored wait needs only the remaining delay. For a terminal interruption without retry use `interrupted`.

CBOR uses the same typed shapes with definite-length arrays in declaration order, unsigned integer tags, byte strings and null optionals. A union is a two-element array of tag and payload. The event cancelling turn 1 at time 2 is `82 06 82 02 82 08 01` in hex. Setup remains JSON. Snapshots are opaque binary independent of the selected event format.

For Wasm, use `octoii_alloc` for input and the handle slot, then `octoii_free` with each original allocation and exact length. Reacquire typed views from `memory.buffer` after any call that may grow memory. Use only issued handles. The host checks offsets and lengths before reading returned bytes and must never free borrowed batches or snapshots.

The current transaction implementation reconstructs a candidate from its bounded snapshot for each event. This makes failures atomic and costs work proportional to history size. Event inputs are limited to 8 MiB and serialized snapshots and batches to 9 MiB. Use the native disk journal for larger histories.

## Reactor measurements

On macOS arm64 with Zig 0.17.1 ReleaseSafe and Node 26.15.1, the unstripped reactor was 8,994,556 bytes. Set `OCTOII_MEASURE=1` on the Node driver to print measurements. The following medians use seven independent Node processes, running success, conflict and cancellation for direct edits, then for scripts. The median first initialization took 4.277 ms from WebAssembly instantiation through WASI initialization, excluding file reads. Each instance runs sixteen handle lifecycle checks before the scenario. Only the successful, non-conflict cases appear below.

| Scenario | Restore before hook | Restore uncertain edit | Maximum linear memory | Largest snapshot |
| --- | ---: | ---: | ---: | ---: |
| Direct | 0.156 ms | 0.135 ms | 5,111,808 bytes | 3,442 bytes |
| QuickJS | 2.809 ms | 1.795 ms | 5,570,560 bytes | 5,605 bytes |

Each restore timing covers the synchronous restore export, including decoding, replay validation and serialization. It excludes module initialization, host copies, the deliberate corruption check and the asynchronous host work. Linear memory is the high-water capacity, including stack reservation and two deliberate 64 KiB growth operations. These small fixtures do not measure live heap, long-history latency or model inference.

## Browser fixture

Build the ReleaseSafe reactor and run `python3 probes/browser.py`. An optional argument selects a Chrome or Chromium executable. The fixture uses an isolated headless profile and serves only [the test page](../probes/browser.html) and the local reactor on loopback. It needs no Node runtime or JSPI.

On macOS arm64, Chrome 159.0.8154.113 completed four consecutive runs. The page drives a QuickJS read and conditional edit against an in-memory file, copies the snapshot, grows memory and destroys the original handle. A fresh WebAssembly instance restores the pending edit hook with the same ticket and completes the turn. The host supplies a fixed clock for QuickJS initialization and leaves filesystem and process capabilities unavailable. This is a test adapter for this reactor's WASI imports. It does not implement a general WASI runtime.
