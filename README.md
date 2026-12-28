# Octoii

Octoii is a portable coding agent kernel in Zig. The [RFCs](docs/rfcs/0000-architecture.md) define the target behavior. The [roadmap](docs/ROADMAP.md) tracks implementation and acceptance.

This branch contains the Phase 0 library. It implements typed identities, a shared entry and call sequence, and message encoding for the four roles. The Thread loop, persistent store, CLI and C ABI are scheduled for later phases. The [previous runtime](https://github.com/octoii-works/octoii/tree/archive/agent-runtime-v1) remains available at the Git tag `archive/agent-runtime-v1`.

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
