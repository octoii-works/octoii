# Octoii

Octoii is a portable coding agent under development. The design puts one Zig core behind a native CLI, an embedded library and a WebAssembly host. Each host supplies its own workspace and model access.

**Current status** — The native CLI supports interactive and non-interactive tasks against Responses and Chat Completions endpoints. The library provides a single `Thread` runtime entity driven by unified `Command`/`Result` -> `Effect` transitions and a single pure `apply(PersistedEvent)`, `Model` carrying its own `ProviderBinding`, optional independent `Workspace` and `Store`, JSONL authoritative journals with rebuildable `checkpoint.json` caches, QuickJS-ng Code Mode, structured compaction, latest-window `/fork`, and scoped instructions and skills. The [embedding guide](docs/EMBEDDING.md) covers JSON-only C ABI v2 and the WASI reactor.

The [approved architecture](docs/rfcs/0000-architecture.md) describes the next storage and message model. The commands, file paths and SDK examples below describe the current implementation at `0d31a773`. See the [roadmap](docs/ROADMAP.md) for the transition to Active Segments.

## Build

Use Zig 0.17.1. Zig fetches pinned QuickJS-ng, stb, stb_image_resize and libwebp sources. The resulting library needs no external image commands.

```sh
zig build test
zig build -Doptimize=ReleaseSafe
./zig-out/bin/octoii --help
./zig-out/bin/octoii --version
```

For a separate Linux machine, build the [portable test bundle](docs/LINUX.md) with `zig build test-bins`. The target runs both test executables without a local Zig installation.

## Run one task

The [configuration schema](docs/config.schema.json) supports editor validation. Associate it with the file in your editor settings. The parser rejects unknown keys, including an inline `$schema` property. Runtime checks also enforce byte limits, duplicate key rejection, endpoint trust and the selected model's context window. A failed `/reload` reports the source layer and schema location and leaves the previous configuration active.

Put the following in `~/.octoii/config.json`, substituting the model and base URL of a trusted endpoint. Use `responses` or `completions` for the protocol. The CLI appends `/responses` or `/chat/completions`. For authenticated HTTPS on macOS or Linux, run `/login` at an idle prompt and verify the displayed endpoint before entering the key. Input is hidden. An empty line, Esc or Ctrl+C cancels. The command stores the key locally without making a model request. You can also configure a separate `~/.octoii/auth.json` object mapping the provider name to `{"baseUrl":"<exact configured URL>","apiKey":"<token>"}`. Keep this file private. Project endpoints and MCP services remain inactive candidates.

```json
{
  "model": "local/example",
  "providers": {
    "local": {"protocol": "completions", "baseUrl": "http://127.0.0.1:11434/v1", "contextWindow": 32768}
  },
  "compaction": {"threshold": 80, "keepTurns": 4}
}
```

```sh
./zig-out/bin/octoii -p "Explain the current workspace"
git diff | ./zig-out/bin/octoii -p --json "Review these changes"
./zig-out/bin/octoii -p -m local/example "Find references to Thread"
```

The native CLI runs with the current process's filesystem access. Both interactive and `-p` modes can read and change files **without prompting**, including files outside the current directory. Absolute paths, parent components and explicit symlinks follow operating system rules. The working directory anchors relative paths and Thread selection. The selected provider receives the prompt, pipe input, instructions, skill metadata and requested tool results. Choose a trusted provider and use an isolated host when you need a smaller access scope.

The CLI provides `read`, `glob`, `grep`, `execute`, `write` and `edit`. On macOS and Linux, `--shell` additionally enables shell commands for that invocation. Set `tools.disabled` to omit specific tools. Directory searches skip hidden entries unless `hidden` is true and do not recurse through symlinks. Skills list their actual SKILL.md path for on-demand reads.

Set `contextWindow` to the model's full context capacity in tokens. The core reserves up to 4,096 tokens for output and 256 for safety, capped at one quarter and one sixty-fourth of the window respectively. Enter the full window without subtracting either reserve.

The latest successful provider usage supplies the measured portion of the active context. For a response spanning several requests, a provider can supply `context_tokens` for the last request alone. Octoii then adds the output count to that value and keeps cumulative usage separate. For Responses and Chat Completions, cached and reasoning tokens are already included in the totals. Only unseen material such as tool results and new user inputs is added to that measurement. A missing or zero report leaves the last compatible measurement in use. If the model, instructions, tool declarations or projection change, the CLI estimates the new projection locally. It uses roughly four encoded UTF-8 bytes per token, plus message framing and image tiles. Use `/context` for the measured and estimated amounts. The reported usage does not establish a model's context limit. Set `imageInput` to false for a text-only deployment.

The CLI requests streaming by default. Set `stream` to false for providers that reject streaming requests. A JSONL `progress` event carries provisional text only. The host waits for the final validated response before dispatching tools. Run `python3 probes/stream.py` to check fragmented UTF-8, live delivery, conflicting snapshots and interruption.

Plain mode writes the final answer to stdout. In JSON mode require the final `result` event and inspect its status. Run `python3 probes/provider.py` after building to test both protocols, tool replay and interrupted responses using a temporary directory and loopback server. No account is needed.

For an opt-in live test, run `python3 probes/live.py` with a configured provider. It incurs provider usage and creates a Thread in the normal store. It checks edits and file creation in a temporary working directory, then starts another process to verify recall. The process retains normal filesystem access.

## Stateless model requests

Each call carries its complete projected input. The Thread owns history, summaries, tool results and continuation data. The Responses adapter sets `store: false` and never sends `previous_response_id` or a conversation handle. The Chat Completions adapter and registered providers consume the same logical request. This describes application state management. Provider logging and retention depend on the chosen service.

For OpenRouter, set the provider protocol to `responses` and its base URL to `https://openrouter.ai/api/v1`. A tested model selector is `openrouter/deepseek/deepseek-v4.1-flash-1214` with `contextWindow` of 1048576. Keep the API key in the user credential file.

A Zig host can import the `octoii_cli` build module and call `runWithProviders(init, registrations)`. Each registration supplies a versioned `provider.Binding`, context window and image capability. Its name is the provider prefix in `-m name/model`. Callbacks and contexts live in the host. They must remain valid until the driver returns. Registering the same name in JSON and code fails. See [registered.zig](probes/registered.zig) and run `zig build registered-probe && python3 probes/registered.py`.

## Model attempts and context

The baseline at `0d31a773` allows two retries with a cumulative wait budget of 10 seconds. The [approved retry policy](docs/rfcs/0002-model.md#modelerror-与-retrypolicy) allows five retries after the initial request for temporary service errors, rate limits and transport failures. Delays are 2, 4, 8, 16 and 32 seconds. The policy honors a longer numeric `Retry-After` up to 60 seconds per wait. An unreadable minimum, an excessive wait, invalid credentials, exhausted quota, explicit truncation or a protocol error ends the attempt without a blind retry. Retried requests may incur provider charges.

The journal commits the request fingerprint, attempt ticket, retry budget and deadline. Restarting during a wait keeps that deadline. If the encoded request has changed, the CLI refuses to reuse the attempt. New guidance waits for the next logical request. Failed attempts can have usage too. Reports stay in the checkpoint until the next committed message archives them in JSONL. Summary attempts carry their own purpose and chunk number. Cached and reasoning counts are breakdowns of reported totals.

Responses output preserves ordered blocks, visible refusals, reasoning summaries and opaque continuations. The latter are replayed only to compatible bindings. Other models and the summarizer see visible text without the opaque data. Run `python3 probes/retry.py` and `python3 probes/projection.py` to exercise retries, restarts and model switching without a real account.

## Continue a Thread

The CLI stores journals under `~/.octoii/threads/<workspace-hash>/<thread-id>`. They include input, pipe data, model output and tool results. Keep this directory private. From the same working directory, run `octoii -c` for the latest committed Thread, `octoii -r` for the picker or `octoii -r THREAD_ID` for an exact match. An unfinished request requires its original provider binding, model and tool policy. A completed Thread can start a new turn with `-m provider/model`.

Use `/fork` at an idle prompt to continue from the last committed turn in a new Thread. The child receives only the latest committed context, consisting of the current summary, pinned inputs and messages after the summary boundary. Before the first compaction this includes all conversation messages. The child gets independent receipts and copies only the images and logs needed by that window. It records the original Thread and turn for inherited messages. It does not copy pending calls, replay tools or change workspace files.

In print mode, a completed turn exits with 0. A failed request exits with 2. A confirmed cancellation exits with 130 and emits a single terminal `cancelled` result in JSON mode. A killed process can leave an incomplete stream. Treat EOF without a final result as an interruption and inspect the Thread before retrying.

A durable Thread awaiting reconciliation returns exit code 3 and a `waiting` result in JSON mode. Edits check the original file version again under lock. After an interrupted write, a matching content digest can establish the observed result without repeating the operation. A mismatch remains pending for reconciliation.

Automatic compaction uses the configured threshold and prefers to preserve the last four turns. Set `compaction.model` to a qualified model name to use a separate summary model. That provider receives the history selected for summarization. The summary request declares no tools. Use `/compact` at an idle prompt for immediate compaction. A provider error with code `context_length_exceeded` permits one retry after a successful reduction. Run `python3 probes/compaction.py` to verify all three paths across process restarts.

### Terminal controls

Use Enter to submit a task or add guidance to a running turn. The CLI commits guidance before reporting it queued. Esc cancels the current model request and turn. Ctrl+C clears a draft first and cancels on an empty line. Ctrl+D exits on an empty prompt. Use the arrow keys to navigate history and edit UTF-8 text, Tab to complete a slash command, and Shift+Enter for a newline on terminals that send a distinct key sequence. The horizontal view follows the cursor when the window narrows.

Ctrl+O toggles tool details and displays the most recent tool output preview. Use `--verbose` to start expanded. Bracketed paste is treated as literal input, even when it begins with a slash. Run `python3 probes/terminal.py` for the interactive loopback tests.

When cancellation or failure leaves queued guidance unused, the terminal shows a preview and keeps it out of later requests. Run `/unprocessed` to list the latest ten entries, `/unprocessed before ID` to page back or `/unprocessed ID` to view one prompt. Piped data stays hidden. Submit a new message to use the guidance again. In print mode the JSONL result includes `unprocessed` as an array of decimal input IDs when any remain.

The CLI reads user and project `AGENTS.md` files at startup. Before a write or edit it checks the target directory and its ancestors. If new or changed rules apply, the call fails before dispatch and the next model request includes the refreshed instructions. Subdirectory rules override conflicting parent rules only inside their own subtree. The workspace checks again before applying the mutation.

Interactive commands include `/new`, `/fork`, `/resume THREAD_ID`, `/context`, `/compact`, `/model [provider/model]`, `/login`, `/reload`, `/help` and `/exit`. During a turn, type `/model provider/model` to select the next model without starting a turn. In-flight requests and their retries keep the original model. The new configuration must expose the same tools. Use `/reload` while idle for other changes. When resuming interrupted work without `-m`, the CLI resolves the recorded model name locally and verifies the binding before sending anything. Run `python3 probes/model_switch.py` to exercise both sides of activation.

Run `python3 probes/recovery.py` for cross-process editing, conflict, instruction change and configuration reload checks with a pseudo-terminal.

The native filesystem adapter uses exclusive creation and advisory locks for conditional replacements. Concurrent writers must cooperate with file locking. Replacement writes are in place and may be partial after interruption. Reconcile `OutcomeUnknown` before any retry.

## In-memory tool calls

Select `.none` (default), `.mutations` or `.all` independently for `before_tool_call` and `after_tool_call`. The host owns policy and user interaction. A `hook` effect carries an invocation and `stage` (`before` or `after`). Respond with `hook_resolved` on the original ticket (`{ thread, operation, attempt }`) and an `outcome` of `proceed`, `skip` or `failed`. Only `tool` effects request execution (with `reconcile: true` when an uncertain mutation requires outcome verification). The native CLI uses a pre-mutation hook to record the expected content digest for recovery.

The `write` action requires `path`, `content` and an explicit `condition`: `"missing"` (create only if absent), `"any"` (unconditional replace/create), or `"version"` with the 32-character lowercase hex `FileVersion` returned by `read`. A stale version or missing-file conflict fails without changing the file. Without a `Workspace` (`workspace: null`), `Thread` runs pure chat with only a `Model` and hides workspace tools.

### File and search conventions

- `read` uses a one-based line offset. A page contains at most 2,000 lines and 64 KiB, with the original line endings. Continue at `Result.next_offset`. A single line larger than the byte budget returns `LineTooLong`.
- For PNG, JPEG, GIF, WebP and BMP, `read` detects the format from the file contents. Omit line ranges. The attachment in `Result.image` carries the returned bytes, dimensions and MIME type. Text-only models (`.image_input = false`) receive a paired tool error.
- Upright images within 1,568 pixels on the long edge and 3.75 MiB pass through unchanged. Larger images are fitted to that edge without upscaling and encoded as PNG. The host samples the first frame, preserves aspect ratio and alpha, and halves the target edge until the PNG fits the byte budget. The workspace file and its version stay unchanged.
- Source limits are 20 MiB, 32,768 pixels per axis and 33,554,432 pixels total. The host checks headers before decoding. For JPEG, PNG and WebP, the host reads EXIF orientation before deciding whether to convert. All eight orientations are supported, including mirrored layouts. When correction is needed, the host transforms the first frame after fitting and returns an upright PNG without the orientation tag, even for small inputs. Missing or invalid orientation metadata leaves pixel order unchanged.
- `edit` requires the current version and one exact, nonempty match. It rejects ambiguous matches, including overlapping occurrences. Bytes outside the replacement are unchanged.
- `glob` supports `*`, `?`, entire `**` segments and flat alternatives such as `src/**/*.{ts,zig}`. Square brackets in paths are literal. Patterns without a slash match basenames at any depth.
- `grep` searches text lines, skips invalid UTF-8 and NUL-containing files, and accepts an optional `include` glob. Use `literal: true` for exact text or `ignoreCase: true` for ASCII case folding. The bounded regex subset includes anchors, dot, grouping, alternation, ASCII ranges, `\d`, `\w`, `\s` and the quantifiers `*`, `+`, `?`. Counted repeats, lookaround and backreferences are unsupported.
- Both searches accept a workspace-relative `path`, skip hidden descendants unless `hidden` is true, and return JSON with `matches` and an optional `nextOffset`. Offsets count matches from zero. Results sort by path then line. The default limit is 100 rows, with a maximum of 200 and a 64 KiB page budget. Use the same workspace contents across pages.
- The in-memory prototype limits searches to workspaces with at most 16,384 files, 8 MiB of scanned file content per grep request and a shared matcher work budget. Exceeding a budget fails the request instead of claiming a complete search.

### Trusted shell host

Shell is disabled by default. Use `octoii --shell` or `octoii --shell -p "Run the project tests"` only in a trusted environment. Commands have the process environment and filesystem access, can modify files, and run without prompting. Host commands may print sensitive material. Shell logs are plaintext and the provider receives the preview.

For embedding, set `tools.shell` on the Thread and route each shell invocation to `octoii.shell.run` on macOS or Linux. The host supplies an open working directory and environment map. The in-memory executor never launches processes. Keep the returned output alive through `thread.step`, then call `deinit`.

For trusted commands, `run` invokes `/bin/sh -c`. Use `runWithPolicy` to deny execution or supply an absolute isolation launcher and its arguments. The launcher must enforce the desired OS restrictions before starting the shell. A failed launcher never falls back to trusted execution.

The deadline covers capture and process exit, even after both pipes close. The default is 120 seconds and the maximum is 600 seconds via `timeoutMs`. Run in an `std.Io` concurrent task to support cancellation. Cancellation and timeout kill the process group. Descendants that create another session require host containment. Reconcile possible side effects before retrying.

### Shell logs

See [tool descriptions and saved output](docs/TOOL-OUTPUT.md) for the design references and recovery tests.

The native CLI streams stdout and stderr to an exclusive `0600` file below the current Thread's `shell/` directory. The combined file follows observed chunk order. Separate pipes cannot establish exact ordering between writes. SDK hosts can pass a directory to `runLogged`. The simpler `run` and `runWithPolicy` helpers use `.octoii/shell/` under the supplied working directory.

Short text is returned inline. Longer output keeps up to 2,000 trailing lines or 50 KiB, with a UTF-8 safe suffix for a single oversized line. Use `output_path` to search the log with `grep` or page by line with `read`. Code Mode exposes `structuredContent.outputPath` on success or `error.outputPath` on nonzero exit. The full file is limited to 64 MiB. When saving fails or reaches that limit, the preview reports the incomplete capture and omits the full-log reference. The shell exit status is independent of capture. Timeout or cancellation can leave a partial log.

The host owns the log files. Releasing the output frees the returned buffers and leaves the files in place. By default logs have no time limit. Set `shellLogRetentionDays` in your user configuration to a positive integer up to 36500 to set a deadline on future logs. At an idle boundary, the host can retire unpinned logs covered by a committed summary. A durable expiration record precedes deletion. Existing readers can finish. Project configuration cannot set the lifetime. Large explicit files use bounded line buffers for `grep` above 8 MiB and `read` above 20 MiB. These reads are unversioned and unsuitable as an edit baseline. A grep line over 1 MiB or a read line over 64 KiB can exceed the line budget.

## Code Mode

A complete response with a schema error receives a paired `invalid_arguments` result for the affected call. `FileVersion` values are opaque 32-character lowercase hex strings; use `condition: "missing"` on `write` when creating a new file. Scripts can catch a validation error and correct the arguments. Malformed JSON, truncation and missing stream terminals prevent the entire batch from running.

The seventh tool, `execute`, accepts a JavaScript async function body. The core evaluates the script in QuickJS-ng. Hooks apply independently to each child. Each child has a separate ticket and a parent operation ID.

```js
const file = await tools.read({ path: "config.json" })
return JSON.parse(file.structuredContent.text).model
```

Register external tools in `Options.bindings`. Keep the bindings immutable for the lifetime of the Thread. Each has a name, nonzero version, description and JSON object schema. The supported subset includes typed properties, required fields, nested arrays, string enums and boolean `additionalProperties`. Unsupported constraints fail admission. `Options.external` is a name-only shorthand for version 1. Only mark read-only, retry-safe bindings as `parallel`. The host enforces permissions and provides MCP connections.

Use `tools.search(query)` for up to 32 matching names and descriptions, `tools.describe("repo.lookup")` and `tools["repo.lookup"]({ q: 3 })` for discovery and invocation. Call `image((await tools.read({path:"photo.jpg"})).structuredContent)` to return one selected attachment. A script may issue up to 32 calls. Compatible reads run together. Direct results enter history in declaration order. Script promises settle in delivery order, preserved by replay in a fresh VM with the original clock and seed. QuickJS has a 16 MiB heap limit, a 256 KiB stack limit, an interrupt budget and a limit of 1,024 pending jobs per script. The CLI handles script continuations automatically. Embedded hosts [acknowledge each 128-job slice](docs/EMBEDDING.md#script-scheduling) on their next event loop iteration.

A before hook can supply replacement JSON in `hook_resolved.arguments` with `proceed`. The core validates the arguments and invokes the hook again with a new attempt. It ignores late responses for the previous attempt.

Select `.after_tool_call = .all` to receive `hook` effects (`stage: .after`) for completed host actions, internal history lookups and the parent script. Reply with `transformed` using the same ticket. The hook can replace displayed text without changing execution status.

## Zig application interface

Use [octoii.Thread](src/api.zig) for a single conversation. The application supplies a Model descriptor, a provider with planning and submission callbacks, and a dispatcher for timers, cancellation, external bindings and hooks. A Workspace is optional. Omit the Store for a private memory journal. Pass a borrowed Journal to persist or reopen a Thread.

```zig
var agent = try octoii.Thread.init(gpa, id, options);
defer agent.deinit();
const receipt = try agent.prompt(now_ms, .{
    .id = octoii.ids.InputId.fromU64(1),
    .text = "Read the project instructions",
});
return receipt;
```

The receipt identifies the accepted input and turn. Another prompt while running joins that turn. Copy callback arguments before scheduling asynchronous work. Return the result through `agent.resolve` on a later tick. Subscribe through `options.observer`. Use `cancel`, `configure`, `compact` and `fork` on the same instance. The application driver owns its private memory journal. Keep any supplied Store and callback contexts alive until deinit. The low-level `octoii.thread.Thread.step` interface is available to hosts that need asynchronous storage.

## Recovery and request planning

Use `journal.Journal.init` in memory or `Journal.open` with a dedicated native directory per Thread (`writer.lock`, `journal/000001.jsonl`, optional rebuildable `checkpoint.json`, `blobs/<64-hex>`, `shell/`). A `Thread` can also run without any `Store` (`durable: false`), confirming transitions immediately in memory.

In durable mode, `Thread.step` emits incremental `commit` and `load` effects; `Journal.step` executes them synchronously against the Store. Replayable read-only calls may execute uncommitted in memory and replay on crash, while side-effecting tools and recoverable hooks always commit dependencies, script delivery prefixes, and `tool_intent`/`hook_requested` before dispatch. On an unknown commit outcome, `Thread` probes authoritative `head` before deciding whether to confirm or retry. Only sweep blobs with a complete set of live roots.

Use `Journal.restoreWindow` for a compacted window, or call `Journal.restore` for full history. The window keeps pinned messages and the uncovered suffix with stable history references. The native driver saves a sparse history index in the optional checkpoint. Indexed reads verify the relevant range even after reopening. Missing coverage can require a scan. Searches still scan the journal and release completed turns as they go. Use `Journal.hydrate` on an idle Thread to keep the complete history in memory. Both restore methods try to load a valid `checkpoint.json` plus any tail batches or fall back to folding `journal/*.jsonl` from Seq 1 through the exact same `Thread.apply(PersistedEvent)`. Then call `Journal.resumePending` (or `Thread.resumePending`) once to re-present hooks, retry eligible reads and model requests (on a new attempt), and emit `tool` effects with `reconcile: true` on the original ticket for uncertain mutations. Scripts can use `tools.history.search(query, offset, limit)` and read a returned `history://<seq>` reference. An image result includes a `blob://<seq>` link to that attachment in the current Thread.

Use `preparation.Material.discoverNative` with directory handles for scoped instructions and a skill index. Skill metadata currently supports single-line fields. Check `changedNative` before writes and reload changed material. Pass a request effect, token counter and summary callback to `compaction.prepareCommitted` to obtain the model conversation. It selects complete batches, validates the structured summary and commits the new projection before release.

Run the cross-target suite using Node.js with WASI Preview 1:

```sh
zig build test -Dtarget=wasm32-wasi
```

## QuickJS-ng feasibility probe

```sh
zig build probe -Dquickjs-probe=true
```

This opt-in step uses QuickJS-ng 0.18.0 and Node.js with WASI Preview 1 (tested on Node 26.15.1). Zig fetches the pinned sources on demand. The same [probe](probes/quickjs.zig) runs as a native executable and as a wasm32-wasi command. Node runs the test harness, while QuickJS-ng executes the script in both targets.

The fixture suspends two reads, resolves B, disposes the VM, replays B in a fresh VM and then resolves A. It checks Promise ordering, loop interruption, memory limits and allocator cleanup. Only fixed test code runs. The probe measures the engine separately from the in-memory Thread integration. See the [measurements and scope](docs/ROADMAP.md).

## Design

Start with the [approved RFCs](docs/rfcs/0000-architecture.md) and [implementation roadmap](docs/ROADMAP.md), both in Chinese. See the [engineering guide](AGENTS.md) for development and verification rules.

## Earlier terminal runtime

The previous source, build files, headers and documentation are preserved at commit [c6abb679](https://github.com/octoii-works/octoii/tree/c6abb679b883fe4c2a95729366a114a60f2f5cc5), tagged `archive/terminal-runtime-v1`. To inspect its build requirements without switching branches, run:

```sh
git show c6abb679:README.md
```

[MIT license](LICENSE)
