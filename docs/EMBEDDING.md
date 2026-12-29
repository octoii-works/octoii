# Embedding Octoii

The [public C header](../include/octoii.h), [WASI reactor](../src/abi.zig) and [Zig session](../src/embedding.zig) drive a single Thread per handle. The caller owns model transport, discovery, tools, clocks and storage. The kernel runs QuickJS-ng and schedules tool requests. There is no background worker or implicit filesystem access during a step.

## Build and run

Use Zig 0.17.1 and Node.js 24 or newer for the acceptance driver. Run these commands from the repository root.

```sh
zig build embed -Doptimize=ReleaseSafe
zig build embed -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe
cc -std=c11 -Wall -Wextra -Werror -Izig-out/include probes/embed.c zig-out/lib/liboctoii.a -lm -o zig-out/bin/c-host
node probes/embed.mjs zig-out/bin/octoii-native-probe zig-out/bin/c-host zig-out/bin/octoii-reactor.wasm
```

The native build also installs a Zig-linked C consumer named `octoii-c-probe`. The separate compiler command checks that an ordinary C project can link the installed archive. The Wasm target uses WASI Preview 1 reactor initialization. No preopened directories, credentials, model service or JSPI are needed for the fixture.

## Browser host

After the two embed builds, run `python3 probes/browser.py` with Chrome or Chromium installed. Optionally pass a browser executable path. The [launcher](../probes/browser.py) records the C consumer's exact requests and responses during the Node parity run, then serves the trace and reactor only on loopback. It uses a fresh headless profile and removes it at exit.

The [browser fixture](../probes/browser.html) instantiates the same WASI reactor with fixed clocks and no filesystem or network imports. Each handle closure discards the entire Wasm instance. Restoring a Thread uses only the recorded snapshot and inputs. The fixture compares every output with the C consumer and reads a binary attachment again after growing linear memory. Peak linear bytes refer to one instance, excluding browser and JavaScript memory. The trace supplies simulated tools and storage. It does not exercise IndexedDB, browser permissions or a live provider.

## First turn

Check `octoii_abi_version()` against `OCTOII_ABI` (3) before creating a handle. Call `octoii_create` with that version, the bytes and length of a UTF-8 JSON document and an output pointer. Every input and response identifies both the JSON wire version (2) and storage format (1). A failed creation clears the output pointer.

```json
{"wire":2,"storage":1,"options":{"id":"00000000000070008000000000000001","model":"demo/one"}}
```

Supply a fresh UUIDv7 as 32 lowercase hexadecimal digits for new Threads. Use the original identity for recovery. Options mirror [Thread options](../src/thread.zig) with camelCase field names. Omit `env` for a conversation without file tools. For a writable virtual workspace use an environment descriptor such as the following.

```json
{"id":"mem","cwd":"/project","writable":true,"pathStyle":"posix","platform":"linux"}
```

The descriptor also accepts `root`, `home` and a `shell` object containing `name` and `binding`. It advertises host capabilities. The host performs actual I/O in response to effects. Keep these identifiers stable across a restart. Enable scripts with `codeMode` and hooks with `hooks.beforeToolCall` and `hooks.afterToolCall`.

Call `octoii_step` once per input. For the first example, send the following prompt.

```json
{"wire":2,"storage":1,"input":{"type":"prompt","timestamp":1,"requestId":"one","content":[{"type":"text","text":"Hello"}]}}
```

Read slot zero via `octoii_data(handle, 0)` and `octoii_len(handle, 0)`. There is no trailing NUL. Consume every item in `outputs` in order. A stale result may yield an empty array. Each element has one key, either `event` or `effect`, with a `type` discriminator inside. A scalar payload uses `value`. Messages use `role`, and content blocks use `type`. Keep entry and call IDs as decimal strings. Timestamps are Unix milliseconds supplied by the host.

For a model effect, send the model's normalized reply using the actual ticket. The following example assumes ticket 3, attempt 1. Model-supplied tool call IDs are local placeholders. Use the ticket from the eventual tool effect when returning a result.

```json
{"wire":2,"storage":1,"input":{"type":"model_event","timestamp":2,"ticket":{"id":"3","attempt":1},"data":{"type":"finished","content":[{"type":"text","text":"Hello!"}]}}}
```

[The host contract](rfcs/0006-host.md) maps effects to their corresponding inputs. See [the executable driver](../probes/embed.mjs) for discovery, hook resolution, result transformation and tool execution. A host-supplied image must be persisted separately and referenced by digest. Inline `tool_result.imageBytes` is rejected.

A hook carries `phase` (`before` or `after`), `call` and, for a script child, `parent` containing the execute CallId. Return the ticket from `call`, including its attempt.

For an after hook, send `transformed` with the original ticket, a timestamp and a required `patch`. Use `{}` to keep all fields, an object to replace selected fields, or `null` if transformation failed. A failed or cancelled transformation preserves execution status and usage while withholding the original output. A nested call rejects its promise. Filter data that must stay out of storage before sending the original result.

## Configuration and streaming

Use `maxOutputTokens` on the initial options or resolved binding for the model capacity. The requested output limit belongs in `modelOptions.maxOutputTokens` at creation or `binding.options.maxOutputTokens` on a switch. When both are present the request must fit the model capacity. For example, this changes the model and requests at most 2,048 tokens.

```json
{"type":"configure","timestamp":2,"binding":{"ref":"demo/one","contextWindow":32768,"maxOutputTokens":8192,"options":{"maxOutputTokens":2048}}}
```

Use `configure` to change several Thread preferences in one transaction. The examples below show the inner input objects. An omitted field keeps its preference. To remove an override list it in `clear`. To clear the model, send its resolved inherited binding with `inherit: true`. Credentials must stay on the host.

```jsonl
{"type":"configure","timestamp":3,"binding":{"ref":"demo/one","contextWindow":32768},"reasoning":"high","reserveTokens":4096,"keepRecentTokens":0}
{"type":"configure","timestamp":4,"clear":["reasoning","keepRecentTokens"]}
```

Set `disabledTools` to a list of distinct exact tool names to restrict this Thread. An empty list or `clear: ["disabledTools"]` removes the Thread restriction. The host's disabled list remains in force.

```jsonl
{"type":"configure","timestamp":5,"disabledTools":["write","edit","demo.find"]}
{"type":"configure","timestamp":6,"clear":["disabledTools"]}
```

Only act on cancellation after publication. A configuration receipt can release a `committed` event, several `cancel` effects and another `commit` for the affected calls. Process the entire output in order. Resolve running calls and pending after hooks normally. A model retry can still include the previous declarations. The kernel checks current availability before each new dispatch.

The embedding command `select_model` was removed. Update callers to `configure`. Model effects, saved conversation executions and saved summary jobs now carry a decimal-string `configRevision`. Finish pending attempts before switching builds. Active snapshots without this field cannot be restored. Wire and storage version numbers are unchanged in this development series.

Supply a non-secret `source` on the initial Thread and each new binding to retain optional `providerData` on reasoning and tool-call blocks of a finished response. Only the same provider, model ID and source receive those fields in subsequent conversation requests. Reuse the original binding on restore. The storage host receives raw history bytes, including those fields. Ordinary events and summary requests do not include them. Never put credentials into continuation data.

For a streamed response, begin each item once. Send deltas by item `index` and content `block` (zero by default). A single `ended` closes that item and optionally checks the final snapshot of the indicated block. Use `text` and `refusal` for visible message blocks, and `reasoning` or `summary` only for material the provider permits you to display. Begin a tool item with `part: "arguments"` and its tool name. Arguments use block zero. Do not mix raw transport frames into these events.

```jsonl
{"type":"began","index":0,"part":"arguments","name":"read"}
{"type":"delta","index":0,"block":0,"part":"arguments","text":"{\"path\":"}
{"type":"ended","index":0,"part":"arguments","snapshot":"{\"path\":\"README.md\"}"}
{"type":"finished","status":"completed"}
```

Wrap each of those objects in `model_event.data` with the request ticket and timestamp on `model_event`. Tool argument fragments never produce a display update. A successful `finished` is required for dispatch. If `finished.content` is supplied, flatten it in item and block order. Its text, names and decoded arguments must match the stream. A snapshot-only provider may send just `finished`.

## Offline tools and reconnects

An external tool can supply a single-line `namespaceDescription` of up to 512 UTF-8 bytes. All supplied nonempty labels for a namespace must agree. Updating a label changes the Code Mode section in the next conversation request. The script directory and dispatch contract remain independent of this label.

Publish complete directories at a serial boundary. Mark only namespaces expected to return as offline. Supply the same fields at creation when restoring a durable Thread. New scripts see only ready tools. An existing script can wait for a tool in its frozen directory. A committed `binding_required` event carries its name and ticket. The host can wait outside the kernel or release the handle and restore later.

The following inner inputs take a namespace offline, restore its original definition and resume the waiting ticket. Use the actual definition, ticket and timestamp.

```jsonl
{"type":"replace_bindings","externalTools":[],"offlineNamespaces":["demo"]}
{"type":"replace_bindings","externalTools":[{"name":"demo.find","namespaceDescription":"Fixture data","description":"Find","inputSchema":{"type":"object"}}],"offlineNamespaces":[]}
{"type":"resume_binding","ticket":{"id":"9","attempt":1},"timestamp":20}
```

Replacing the directory produces no dispatch. Omitting a namespace from both lists withdraws it. Resume then rejects the pending call with `unavailable`. Already dispatched calls use normal interruption rules. A completed pre-call hook keeps its final arguments across restart.

Native Zig hosts can share one fresh, noninteractive client within a single workspace and credential scope. Use one binding per Thread with Code Mode enabled.

```zig
var shared = try oct.McpClient.Shared.init(&client, io, environ);
var binding = shared.bind(&thread);
defer binding.deinit();
try binding.connect();
driver.external = binding.external();
```

Keep these values at stable addresses. The host owns the client and must close it after all bindings stop. Use only the adapter to access the client while drivers are active. Concurrent reconnects share one attempt. Each driver receives its own catalog snapshot. Calls on this transport are serialized. Use separate clients for per-session progress or elicitation callbacks.

## Switching environments

Send `{"type":"replace_env","env":{"id":"project-b","cwd":"/work","writable":true}}` inside the normal input envelope on an idle handle. Use the same descriptor format as creation. Validate the directory and run discovery against the candidate environment. Return `discovered` with the original ticket and binding. A successful response with no outputs completes the switch. A failed discovery returns an error and retains the old capabilities. New prompts are busy during discovery. To withdraw the request send `{"type":"cancel_env_change","ticket":{"id":"9","attempt":1}}` using the actual discovery ticket. A stale reply cannot complete another switch. An explicit `"env":null` removes the environment without discovery.

## Durability

- Enable `durable` when creating the session. A commit supplies the original state and history as strings. Preserve their UTF-8 bytes exactly. Append the history to the indicated segment at the expected boundary. Offsets and revisions in positions are decimal strings. Publish execution log appends, script Store data and attachments before publishing the new state.
- Return a `committed` input with `ticket`, `expected` (null for first publication) and `position`. On uncertain publication return `commit_failed` with `kind` set to `unknown`. Reconcile the verification load against the stored bytes. A verified result uses `{"type":"verified","ticket":...,"expected":...,"position":...}`. An unpublished result uses `{"type":"unpublished"}`.
- If saving an optional execute text attachment fails before publication, send `commit_failed` with `kind` set to `output_unavailable`. Discard the old proposal and publish the returned replacement with its new ticket. It preserves the preview and required images, removes the failed file reference and reports a warning. Never use this for an uncertain commit or for missing required data.
- Create a fresh handle to resume. Send `{"wire":2,"storage":1,"input":{"type":"restore","timestamp":9}}`. Respond to the load using `loaded` with the returned ticket and a `result` of type `snapshot`. Supply `state`, `segments` and, where applicable, `start`, `executionLog` and `codeStore`. A lookup load expects `{"type":"lookup","value":...}` with the original line or null. If the lookup could not be performed, send `{"type":"failed"}` as its result. The kernel rejects the prompt with a storage error. Only a successful lookup can establish that a key was absent.
- For conversation and summary retries, deliver `wake` with the timer ticket and a timestamp at or after `dueMs`. Dispatch only a new model effect after confirmation. Recovery resumes a turn's timer at the saved deadline and abandons an unpublished standalone compaction. A reserved attempt does not consume usage.
- A conversation that needs shorter tool text stores the optional `execution.previewBytes` limit in its state. Preserve it across retries. The original history remains available to later requests with a larger window.
- Pending summary snapshots now require `retryPolicy`, `retryAt` and `invalidated` in `execution.summary`. Finish in-flight summaries before upgrading from a build that lacks these fields. No conversion is provided.
- `octoii_fork` takes a fresh child and an idle parent. Read the resulting child outputs as for a successful step. Follow [the segmented publication and attachment rules](../README.md#context-and-forks). The host owns dependency transfer.

## Ownership and failures

Only one caller may drive a handle at a time. Inputs are borrowed for the call. Output pointers are borrowed until the next mutating call or destruction. Copy the entire response and any needed attachment bytes before reentering the kernel. Each attachment has a zero-based `index`, `size`, `kind` and hexadecimal `digest`. Read its body from slot `index + 1`. Slots are local to this response. Never free a borrowed slot.

Bind asynchronous callbacks to the individual handle lifetime. A restored hook can have the same Thread ID, ticket and phase as an old request. Retire the old callback target before destroying its handle. Never pass a freed pointer to the ABI. The [browser host](../probes/browser.html) invalidates the old instance and tests delivery of an already resolved promise after the replacement reissues the hook.

In Wasm, allocate input buffers with `octoii_alloc` and release them with `octoii_free` using the original byte length. Read the new handle through a four-byte output cell. Refresh memory views after every allocating call and check offsets and lengths before slicing. A live handle and valid allocation provenance are caller obligations. Destroy each handle once via `octoii_destroy`.

| Code | Meaning | Caller action |
|---|---|---|
| 0 | Success | Consume ordered outputs |
| 1 | Invalid argument or no pending output | Correct the call |
| 2 | Unsupported version | Check all three versions |
| 3 | Invalid frame or operation | Correct the input |
| 4 | Busy | Retain the undelivered input until the pending operation completes |
| 5 | Allocation failure | Resolve memory pressure before continuing |
| 6 | Resource limit | Reduce the input or loaded window |
| 7 | Accepted input, output encoding pending | Call `octoii_retry_output` without resending the input |
| 8 | Storage conflict or corruption | Stop dispatch and reconcile the store |

The creation frame limit is 4 MiB. Step and output frames are bounded at 192 MiB. JSON input is checked before building a tree, with depth 32 and 524,288 tokens. Individual messages and storage segments have tighter limits. Encoding retries retain the original output sequence. A frame exceeding the output cap cannot be recovered by allocating more memory. Tool failures and terminal turn failures travel in the ordered response.

## Acceptance scope

Run `python3 probes/acceptance.py zig-out/bin/c-host` to check the independent C consumer against offline fixtures. This includes cancelled and failed transformations, contradictory model responses, ambiguous commit acknowledgements, interrupted requests, timer recovery and receipt lookup failures.

The driver compares complete ordered outputs for 17 scenarios, including a disconnect after a pre-call hook and a configuration change during a multi-block streamed reply. The Zig reference executes the real built-ins on a memory filesystem. The C and Wasm consumers use independent virtual tool results supplied by the JavaScript host. The fixtures cover a plain conversation, direct and scripted editing, a restart at the edit hook, missing or ambiguous targets, unrelated concurrent changes and a lost post-edit commit receipt. Every editing case requires exactly two reads and one edit. The driver also checks invalid frames, binary output, Wasm memory growth and a Wasm fork.

Four durable hook cases restart after the final read result has been committed and before transformation. They check that the modified arguments and original ticket survive recovery, a late pre-call decision is ignored and the read runs once. A replacement can give the model one text value and the script a different structured value. A failed transformation withholds the original output and rejects the nested promise with `hook_failed`.

The browser run compares 596 frames across 31 fresh Wasm instances, including 12 restores and 12 discarded late hook replies. The Node runner also measures median restore time and peak linear memory. Results depend on the build and host. The shared driver uses fixed model responses. The separate [native HTTP probe](../probes/credentials.zig) exercises recovery and credential selection against a loopback HTTPS server.

The printed restore time includes handle creation, the restore request and snapshot delivery. It excludes module instantiation, external storage latency and subsequent commits. The memory figure is the high-water size of linear memory, including a forced page growth. It does not measure process RSS. The [archived ABI v2 guide](https://github.com/octoii-works/octoii/blob/archive/agent-runtime-v1/docs/EMBEDDING.md) describes the previous runtime.
