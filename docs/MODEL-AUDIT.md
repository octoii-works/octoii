# RFC-0002 model adapter audit

> Historical reference for the [archived runtime](https://github.com/octoii-works/octoii/tree/archive/agent-runtime-v1). See the [roadmap](ROADMAP.md) for current coverage.

> This audit covers the adapter implementation through `0d31a773`. The [revised message model](rfcs/0002-model.md) requires new projection tests.

Scope covers Responses and Chat Completions snapshots, SSE, registered in-process providers, request projection and native HTTP accounting. The deterministic checks use local fixtures without credentials. Live model checks run separately using temporary workspaces.

## Results

| Boundary | Behavior verified | Evidence |
| --- | --- | --- |
| Ordered output | Interleaved UTF-8 text blocks, calls with identical names and supplier IDs, and reverse completion preserve declared positions. Final snapshots fill only missing suffixes. | Mixed SSE, external events and snapshot equivalence test in `src/stream.zig` |
| Pairing | A compatible Responses request reconstructs positions from the gaps in `Reply.items`. Calls and outputs use the same rewritten internal ID. Missing supplier IDs remain absent. | Mixed Thread round trip and missing-ID tests |
| Terminal state | EOF without a valid terminal permanently closes the decoder. Duplicate terminals, conflicting snapshots, invalid positions and changes of provider response ID cannot produce a dispatchable response. | Decoder failure tests and `probes/stream.py` |
| Accounting | Cumulative snapshots replace known fields. Explicit deltas use checked addition. Unknown fields remain null. Cache and reasoning breakdowns do not inflate totals. Failed attempts retain observed counts. | Usage tests in `src/provider.zig` and `src/stream.zig` |
| Registration | Exactly one callback per binding. Duplicate names, reserved names, version mismatches and events following completion fail. Registered positional events pass through the same decoder as HTTP. | Registration and mixed-stream tests |
| Isolation | Summary text, opaque reasoning and supplier IDs stay out of incompatible requests. Returning to the original binding restores the compatible continuation. | `probes/projection.py` |

Before the JSONL refactor, the Debug and ReleaseSafe suites each passed 215 tests. The native reference, C and WASI acceptance driver passed 50 host runs. WASI passed 173 tests and skipped 42. All eleven native CLI probe suites passed, including registration, Shell capture and cross-process recovery. The configuration probe checked 25 schema cases in both layers, including rejection of project-level log retention overrides. These suites overlap in coverage.

## Historical live verification

An OpenRouter Chat Completions stream for `deepseek/deepseek-v4.1-flash-1214` repeated the finish reason in an empty final choice carrying usage. The decoder accepts one matching usage trailer, rejects additional payload or a conflicting reason, and still requires the stream terminator. The live CLI read and corrected a temporary file, created a matching copy and recalled its identifier after process restart. These checks use the user configuration outside the repository. The opt-in reproduction is `python3 probes/live.py`.

## Correction after a validation error

Both built-in protocols preserve the submitted name and raw argument string when a built-in rejects a complete JSON object. The local provider supplies a string where a write requires an integer version. It checks that the next request includes the original call, the matching ID and a typed rejection, then requests a valid read. The invalid write never creates a file. A separate shared-host trace restores a pending read between two rejected edits and then submits an incomplete JSON argument. That final response produces no actions.

## CLI terminal results

`probes/registered.py` returns `error.UserCancelled` from a registered binding. The CLI commits the cancellation, exits with 130, and emits exactly one final result with status `cancelled`. A second process can start the next turn on that Thread. Plain output keeps the cancellation notice on stderr.

`probes/provider.py` closes the JSONL reader after the started event and releases the terminal response only after the pipe closes. The CLI exits unsuccessfully. Reopening that Thread without input returns `MissingTask` and leaves the two original model requests as the only requests. This exercises the case where the turn commits but the client misses the final event.

The cancellation probe also queues a random guidance marker while the first real response is held back. The terminal reports that input as unprocessed. A new process continues the Thread and retrieves the original identifier. Neither request contains the marker. Local probes separately exercise a provider error on restart and paging through thirteen unprocessed inputs after cancellation.

## Host integration

- Use one decoder per attempt. Pass its successful result to Thread with the original ticket. Progress callbacks are provisional and may arrive in a different order from the final blocks. Keep dispatch behind journal confirmation.
- The native driver accepts versioned registrations via `octoii_cli.runWithProviders`. Both conversation and summary use the selected transport. The journal binds a fingerprint before dispatch. A changed implementation version changes the request identity. Registrations cannot shadow configured HTTP provider names.
- Live OpenRouter Responses events may contain private reasoning and a public summary with overlapping part indices. The decoder keeps bounded incremental hashes for private text, checks end snapshots and only exposes public summary blocks and supported opaque continuation data.
- `Binding.generate` accepts sequential model events. `Binding.events` accepts complete unframed protocol event payloads, including the Chat completion sentinel. Callbacks currently return a bounded batch. For incremental delivery use `Decoder.pushEvent` directly and keep thread and attempt identity in the host.
- The host owns binding identity, input projection, summary purpose, tool availability, retry budgets and stale-ticket rejection. A protocol requiring exact unchangeable duplicate supplier IDs needs a mapping-conflict check before adding that adapter. Both implemented protocols allow rewritten IDs.
- Raw private reasoning is not exposed as assistant text. The Responses adapter handles summary blocks and opaque continuation data. Unsupported event types fail closed. Other provider protocols require their own mapping.

The live relay allows one additional TLS handshake if the first connection is reset, times out or ends before any HTTP request is sent. It never retries an HTTP POST itself. The steering case checks that the original request excludes a freshly generated identifier, the next request includes the new instruction exactly once and the model returns the new identifier. A dropped handshake interrupted one full matrix run. The other 20 scenarios passed in that run. Steering subsequently passed three consecutive runs with two requests each.

## Reproduction

Run from the repository root with Zig 0.17.1. The Python probes start loopback servers and isolate temporary home directories.

```sh
zig fmt --check build.zig src
zig build test --prefix /tmp/octoii-model-audit
zig build -Doptimize=ReleaseSafe --prefix /tmp/octoii-model-audit
for probe in stream projection provider retry; do
    python3 "probes/$probe.py" /tmp/octoii-model-audit/bin/octoii
done
```


## Opt-in DeepSeek matrix

The test relay contacts OpenRouter and incurs charges. It reads the `openrouter` credential only from the invoking user's `~/.octoii/auth.json`. The CLI receives an isolated home, generated fixtures and a loopback endpoint. The test directories are temporary. File tools retain normal process access.

Build the three hosts using [the embedding guide](EMBEDDING.md), then run the following from the repository root.

```sh
zig build registered-probe -Doptimize=ReleaseSafe
python3 probes/deepseek.py
python3 probes/deepseek.py --protocol completions search code history retry disconnect
```

The matrix checks Responses streaming and snapshots, tool execution, image resizing and recognition, skill resources, scoped instructions, history search, direct conflicts, structured compaction, terminal reload, fork and resume. The relay injects one HTTP 429 or removes the stream terminal to exercise retry boundaries. The registered provider replays public message blocks from a real response. The three-host driver uses normalized model calls from direct and scripted native edits, then injects crashes, file conflicts and cancellation at controlled boundaries. Its independent timer, stale-packet and Shell fixtures are deterministic. No live model decides whether a commit occurred or whether a mutation should be retried.


### DeepSeek results on 2026-12-26 and 2026-12-27

The following 23 scenarios passed with `deepseek/deepseek-v4.1-flash-1214`. The main run used Responses and the Chat Completions snapshot was also verified separately. The relay checks `store: false` and rejects server conversation handles on Responses requests. A separate direct CLI run edited and wrote files, then restored the Thread in a second process.

| Cases | What was checked |
| --- | --- |
| plain, responses, responses-snapshot, snapshot | Plain stdout, JSONL final event, independent piped input, both protocol snapshots and streamed output |
| correction | The relay replaces the first live read arguments with a string limit. The next request includes the validation failure, and a corrected read retrieves the random token. |
| jobs | One execute call with 270 awaits before a file read and 150 afterwards. The fixture checks the exact script, stored result and final identifier. |
| shell | A fixed fixture produced 2,502 lines and exited 3. The model found a random identifier outside the preview by reading or searching the log, without repeating the command. |
| search, skills, image, code, history | Glob and grep, user skill resource and project instructions, oversized PNG, parallel QuickJS reads, historical record lookup |
| terminal, compact | Model selection, reload, usage display, manual compaction, fork, new, resume, automatic summarization and recall |
| switch | Two live requests use the same DeepSeek model through two provider configurations. Steering during the held streaming response produces one snapshot request on the second configuration. [Local PTY tests](../probes/model_switch.py) use distinct model names and inject failures around activation. |
| cancel, steer, restart | Withheld live response, terminal cancellation, exactly-once steering, process kill and same-request retry |
| conflict, retry, disconnect | Concurrent file modification, simulated rate limit, missing stream terminal, unchanged request bytes and attempt accounting |
| registered, hosts | Registered replay of public output and cross-host replay of live direct and scripted edits |

On 2026-12-27 all 23 scenarios passed in two groups. The 21 CLI cases used 47 relay requests. Registered and three-host replays used seven more. These counts include injected failures. The terminal fixture checks the committed child history immediately after compaction and fork. The only inherited message is the pinned user record. A separate compaction marker identifies the inherited boundary. The model recalls the identifier in the child and again after a process restart. Deterministic tests separately cover the case where an earlier reply occupies a Blob and the case where the retained suffix begins after a tool batch.

These are paid integration checks against a nondeterministic model. They do not substitute for deterministic malformed-input, resource-limit, storage fault or OS-specific tests. The native file operations in these cases use the process's normal filesystem access.
