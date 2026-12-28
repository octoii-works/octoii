# Octoii

Octoii is a portable coding agent kernel in Zig. The [RFCs](docs/rfcs/0000-architecture.md) define the target behavior. The [roadmap](docs/ROADMAP.md) tracks implementation and acceptance.

This branch supports Phase 3 built-in tool calls in memory and with a durable Store. The host supplies timestamps, a thread identity, a model implementation and optional execution capabilities. HTTP providers, instruction discovery, Code Mode, the CLI and the C ABI are scheduled for later phases. The [previous runtime](https://github.com/octoii-works/octoii/tree/archive/agent-runtime-v1) remains available at the Git tag `archive/agent-runtime-v1`.

## Build and verify

Use Zig 0.17.1. The build links libc and the pinned image codecs. On Linux and macOS the library also includes a process status helper. Node.js runs the optional WASI tests and QuickJS-ng probe.

```sh
zig fmt --check build.zig src
zig build test
zig build test -Doptimize=ReleaseSafe
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi
zig build probe -Dquickjs-probe=true
```

The [public consumer test](probes/kernel.zig) imports `octoii` through the build module. The core tests include [image handling](src/env/image.zig) and [pattern matching](src/tools/pattern.zig). The [QuickJS-ng probe](probes/quickjs.zig) checks fixed scripts on native and WASI. Other probes that depend on the previous runtime remain as migration fixtures.

## In-memory Thread

The [consumer test](probes/kernel.zig) shows a complete two-turn driver. Create a Thread with a host-generated UUIDv7 and a ModelRef, then call `step` with one input at a time.

1. Submit a `prompt` with a timestamp in milliseconds, content blocks and an optional request ID. A fresh turn emits `committed`, `input_accepted`, `turn_start`, `step_start` and a model effect in that order.
2. Consume the entire output slice before calling `step` again. A model effect carries the ticket, instructions and ordered conversation items. Copy any output needed across calls. The slice and its nested data are borrowed until the next step or deinitialization.
3. Return `model_event` inputs with the same ticket. Send either a complete snapshot in `finished` or indexed `began`, `delta` and `ended` events followed by `finished`. Only a complete successful response enters history. For calls, supply a complete assistant snapshot with tool_call blocks. The kernel assigns fresh CallIds regardless of provider identifiers.
4. A prompt during generation adds guidance to the current turn. The next request consumes it after the complete response. An identical request ID and input returns the original receipt. A conflicting input is rejected.
5. Cancel by the turn's initial entry ID. Dispatch the cancellation effect for the matching model ticket. The kernel closes the stream locally and ignores late events. Unprocessed guidance remains in history and is excluded from subsequent requests.

In-memory commits track a logical JSONL position. They do not survive process exit. The host owns the model operation and should stop it when disposing the Thread. The Thread owns its history until `deinit()`. A failed allocation leaves the input retryable.

Current in-memory limits are 1,024 content blocks per prompt, 1,024 bytes per request ID, 128 queued guidance messages totaling at most 4 MiB of encoded messages, and 128 output items per response. The message codec limits below also apply.

## Execution environment

Provide an optional [ExecutionEnv](src/env.zig) in ThreadOptions. Set cwd to an absolute target directory. Pass a FileSystem from MemoryFS.interface or NativeFS.interface. Reuse the same backing instance and stable file namespace ID across threads. The Thread copies descriptor strings. The host keeps the implementations, mutex and callbacks alive until all operations finish.

- A read-only view exposes read, grep and glob. A writable view also exposes write and edit. Paths follow the target style, including absolute paths and parent directories. A supplied home enables tilde expansion. Native operations run with the host's permissions.
- Add a Shell only when command execution is intended. NativeShell supports Linux and macOS and takes an explicit base environment, log directory and stable execution target binding. It supports direct argv, environment overrides, optional millisecond timeouts, bounded output tails and merged logs. Provide a nonblocking sink when observing raw progress.
- The model effect carries the available tool definitions. Execute each tool effect once outside step using `octoii.executeTool(env, io, arena, invocation, timestamp)`. Submit the returned tool_result with its original ticket. Preserve image_bytes under the returned digest before releasing the arena. Optional tool_progress text is provisional.
- Enable either hook independently using ThreadOptions.hooks. Answer a pre-call hook with hook_resolved and a post-call hook with transformed. Only the former can change arguments. The latter can change the delivered output while preserving status and usage. The current driver processes a batch in declaration order, including reads.
- On recovery, an unconfirmed write, edit or shell call produces an interrupted result. A read, grep or glob can run again with a new attempt on the same target. An already recorded result waiting for transformation returns to the post-call hook. The [consumer tests](probes/kernel.zig) cover these boundaries, including a real Shell command and a reopened DiskStore.

The current stage accepts up to 32 tool calls in one complete snapshot. Streaming text and reasoning remain supported separately. Automatic project instruction checks before writes are scheduled with instruction discovery in Phase 5.

## Durable Thread

Set `ThreadOptions.durable = true` to drive the [Store protocol](src/storage.zig). The [embedded example](probes/kernel.zig) supplies a test backend. For a native host, open `DiskStore.open(io, threads_dir, id)`, wrap it with `Store.init(&disk)`, and keep the disk object alive at a stable address until all storage calls finish. Close it with `disk.deinit()`. It holds an exclusive writer lock inside the thread's directory.

- Start a fresh Thread with a prompt. For an existing ID, start with `thread.restore(now_ms)` and dispatch its load effect. Return `store.load(arena, request)` as `Input.loaded`. The arena can be released after the input is consumed.
- On a commit effect, queue ordinary inputs. Return the receipt from `store.commit(arena, candidate)` as `Input.committed`. The Thread publishes dependent events and actions only after confirming the ticket, expected position and new position. A cancellation can produce a second commit.
- When publication is uncertain, return `commit_failed` with the matching ticket and `kind = .unknown`. Dispatch the resulting verification load. The native store checks the exact state and appended history bytes. Stop on a conflict or lost writer lock. Only report `.unpublished` when the old state is certain and the writer has stopped. Use `retry = false` to reject a definitively unpublished prompt.
- Recovery of an interrupted model request commits a new attempt before dispatch. The logical call ID stays fixed for up to five retries. A published cancellation only needs terminal cleanup. Restoring an idle Thread emits no old events. Retrying an accepted prompt with the same request ID returns the original receipt.

The [native store](src/native/store.zig) appends whole commits to numbered JSONL segments with an 8 MiB target and atomically publishes `state.json`. Recovery reads the published prefix of all segments and ignores unpublished tails. The current implementation bounds recovery to 64 MiB of history and 100,000 entries, reserving space for completing the active turn. The system instructions and any active model binding must match on restore. This phase persists conversation records and image references only. Hosts still own the referenced image bytes. Compaction, nested script execution logs, pricing aggregation and Code Mode storage belong to later phases.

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
