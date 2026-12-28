# Octoii

Octoii is a portable coding agent kernel in Zig. The [RFCs](docs/rfcs/0000-architecture.md) define the target behavior. The [roadmap](docs/ROADMAP.md) tracks implementation and acceptance.

This branch implements Phase 1. A host can drive a multi-turn conversation in memory with fixed model responses or normalized text and reasoning streams. The host supplies timestamps, a thread identity and the model implementation. Persistent recovery, tool dispatch, HTTP providers, the CLI and the C ABI are scheduled for later phases. The [previous runtime](https://github.com/octoii-works/octoii/tree/archive/agent-runtime-v1) remains available at the Git tag `archive/agent-runtime-v1`.

## Build and verify

Use Zig 0.17.1. The kernel import is independent of libc and external runtimes. The component tests use the pinned image codecs. Node.js runs the optional WASI tests and QuickJS-ng probe.

```sh
zig fmt --check build.zig src
zig build test
zig build test -Doptimize=ReleaseSafe
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi
zig build probe -Dquickjs-probe=true
```

The [public consumer test](probes/kernel.zig) imports `octoii` through the build module. The [component tests](src/components_test.zig) exercise image handling and pattern matching independently. The [QuickJS-ng probe](probes/quickjs.zig) checks fixed scripts on native and WASI. Other probes that depend on the previous runtime remain as migration fixtures.

## In-memory Thread

The [consumer test](probes/kernel.zig) shows a complete two-turn driver. Create a Thread with a host-generated UUIDv7 and a ModelRef, then call `step` with one input at a time.

1. Submit a `prompt` with a timestamp in milliseconds, content blocks and an optional request ID. A fresh turn emits `committed`, `input_accepted`, `turn_start`, `step_start` and a model effect in that order.
2. Consume the entire output slice before calling `step` again. A model effect carries the ticket, instructions and ordered conversation items. Copy any output needed across calls. The slice and its nested data are borrowed until the next step or deinitialization.
3. Return `model_event` inputs with the same ticket. Send either a complete snapshot in `finished` or indexed `began`, `delta` and `ended` events followed by `finished`. Only a complete successful response enters history. This stage has no tools or retry policy.
4. A prompt during generation adds guidance to the current turn. The next request consumes it after the complete response. An identical request ID and input returns the original receipt. A conflicting input is rejected.
5. Cancel by the turn's initial entry ID. Dispatch the cancellation effect for the matching model ticket. The kernel closes the stream locally and ignores late events. Unprocessed guidance remains in history and is excluded from subsequent requests.

In-memory commits track a logical JSONL position. They do not survive process exit. The host owns the model operation and should stop it when disposing the Thread. The Thread owns its history until `deinit()`. A failed allocation leaves the input retryable.

Current in-memory limits are 1,024 content blocks per prompt, 1,024 bytes per request ID, 128 queued guidance messages totaling at most 4 MiB of encoded messages, and 128 output items per response. The message codec limits below also apply.

## Message ownership

```zig
const std = @import("std");
const octoii = @import("octoii");

pub fn example(gpa: std.mem.Allocator) !void {
    const msg: octoii.Message = .{ .user = .{
        .content = &.{.{ .text = .{ .text = "Read README.md" } }},
    } };
    const bytes = try msg.encode(gpa);
    defer gpa.free(bytes);

    const parsed = try octoii.Message.decode(gpa, bytes);
    defer parsed.deinit();
    std.debug.assert(parsed.value == .user);
}
```

Constructed messages borrow their input slices. Decoding owns all nested strings, arrays and JSON values until `deinit()`. The provisional message codec accepts up to 1 MiB, 32 nesting levels and 16,384 structural tokens per message. These limits apply to this codec only. The final storage and embedding formats are still under review.

[Engineering guide](AGENTS.md) · [MIT license](LICENSE)
