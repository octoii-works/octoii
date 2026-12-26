# Octoii Coding Agent engineering guide

Use Zig 0.17.1. The approved [RFC series](docs/rfcs/0000-architecture.md) defines the product. The [roadmap](docs/ROADMAP.md) tracks implementation. The terminal runtime at tag `archive/terminal-runtime-v1` is historical reference only.

## Architecture

- Keep one cohesive library with Thread as the only top-level runtime entity. The native CLI is a consumer. Keep multi-Thread orchestration, memory services, scheduling and MCP connections in the host.
- Follow RFC-0001 for ordered Event / Effect transitions. No ambient I/O, clocks, entropy or mutable global state in the core. Inject time, seeds and external results. Keep all host I/O explicit through std.Io in native code.
- Apply RFC-0002 to model responses. Never dispatch tools from a partial response. Use the same admission checks for direct and nested calls. External tools are accessible only through Code Mode. QuickJS-ng is the single planned script engine.
- Follow RFC-0004 for load / commit. Publish dependent actions only after confirmation. Reconcile uncertain external effects before considering any retry.
- Keep the toolchain independent of Rust, Siphon, Beak and the old terminal stack. Prefer Zig std and established libraries. Keep dependencies explicit in build.zig.zon. Use b.addTranslateC for C headers.

## Zig and ownership

- Write source code, identifiers, comments and user-facing strings in English. Non-English fixtures are allowed when needed for tests.

- Use gpa for owned state and arena for short-lived request data. Pair allocations with defer, errdefer or explicit deinit. Never retain borrowed buffers across a state transition or a pointer into a moving collection.
- Use typed IDs, checked counters and bounded allocations. Validate lengths, recursion depth and item counts before allocating. Keep credentials out of persisted state and diagnostics.
- Use Zig 0.17.1 syntax, including @backingInt, @fromBackingInt, @splat, @typeInfo and unmanaged collections with explicit allocators. Check local std declarations when unsure.
- Keep unsafe casts at narrow ABI boundaries. Check C allocations for null and provide deinit wrappers. Test ownership, failure paths and round trips.

## Verification

Run all three checks before reporting completion.

```sh
zig fmt --check build.zig src
zig build test
zig build -Doptimize=ReleaseSafe
```

Use std.testing.allocator and std.testing.io in tests as needed. Require zero leaks. Add std.testing.fuzz targets with std.testing.Smith for decoders and parsers, deterministic golden vectors for wire and storage formats, and recovery tests for interruption boundaries. CI also runs ReleaseSafe tests.

## Collaboration

- Work directly in the current session without subagents. Keep changes within the assigned scope. Report verification results and blockers.
- Do not commit or push unless instructed. Get explicit confirmation naming the branch and local or remote scope before deleting, rewriting or repointing any archive/* branch.
- Ask for explicit confirmation before publicly sharing the user's private Gmail address.
