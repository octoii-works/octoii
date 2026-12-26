# RFC-0002 model adapter audit

Scope covers Responses and Chat Completions snapshots, SSE, registered in-process providers, request projection and native HTTP accounting. The checks use local fixtures without credentials. No persisted fields, enum tags or checkpoint encoding were changed.

## Results

| Boundary | Behavior verified | Evidence |
| --- | --- | --- |
| Ordered output | Interleaved UTF-8 text blocks, calls with identical names and supplier IDs, and reverse completion preserve declared positions. Final snapshots fill only missing suffixes. | Mixed SSE, external events and snapshot equivalence test in `src/stream.zig` |
| Pairing | A compatible Responses request reconstructs positions from the gaps in `Reply.items`. Calls and outputs use the same rewritten internal ID. Missing supplier IDs remain absent. | Mixed Thread round trip and missing-ID tests |
| Terminal state | EOF without a valid terminal permanently closes the decoder. Duplicate terminals, conflicting snapshots, invalid positions and changes of provider response ID cannot produce a dispatchable response. | Decoder failure tests and `probes/stream.py` |
| Accounting | Cumulative snapshots replace known fields. Explicit deltas use checked addition. Unknown fields remain null. Cache and reasoning breakdowns do not inflate totals. Failed attempts retain observed counts. | Usage tests in `src/provider.zig` and `src/stream.zig` |
| Registration | Exactly one callback per binding. Duplicate names, reserved names, version mismatches and events following completion fail. Registered positional events pass through the same decoder as HTTP. | Registration and mixed-stream tests |
| Isolation | Summary text, opaque reasoning and supplier IDs stay out of incompatible requests. Returning to the original binding restores the compatible continuation. | `probes/projection.py` |

The 2026-12-26 audit run passed formatting, 163 Zig tests and the ReleaseSafe installation. All four loopback probes passed, including disconnect retries, restart, cancellation, quota and authentication failures, and a real two-file read with duplicate provider IDs.

## Live verification

An OpenRouter Chat Completions stream for `deepseek/deepseek-v4.1-flash-1214` repeated the finish reason in an empty final choice carrying usage. The decoder accepts one matching usage trailer, rejects additional payload or a conflicting reason, and still requires the stream terminator. The live CLI read and corrected a temporary file, created a matching copy and recalled its identifier after process restart. These checks use the user configuration outside the repository. The opt-in reproduction is `python3 probes/live.py`.

## Host integration

- Use one decoder per attempt. Pass its successful result to Thread with the original ticket. Progress callbacks are provisional and may arrive in a different order from the final blocks. Keep dispatch behind journal confirmation.
- The native conversation host currently chooses HTTP. Hosts supporting registered providers must resolve the stable name and version on restore, pause on a missing binding, and route both summary and conversation requests through the selected implementation. Use `provider.externalWithUsage` with a reclaiming scratch allocator and record its usage on failure as well as success. Do not also bill the successful response a second time.
- `Binding.generate` accepts sequential model events. `Binding.events` accepts complete unframed protocol event payloads, including the Chat completion sentinel. Callbacks currently return a bounded batch. For incremental delivery use `Decoder.pushEvent` directly and keep thread and attempt identity in the host.
- The host owns binding identity, input projection, summary purpose, tool availability, retry budgets and stale-ticket rejection. A protocol requiring exact unchangeable duplicate supplier IDs needs a mapping-conflict check before adding that adapter. Both implemented protocols allow rewritten IDs.
- Raw private reasoning is not exposed as assistant text. The Responses adapter handles summary blocks and opaque continuation data. Unsupported event types fail closed. Other provider protocols require their own mapping.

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
