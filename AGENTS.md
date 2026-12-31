# Octoii Engineering Guide

Use **Zig 0.17.1**. [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and [docs/SPEC.md](docs/SPEC.md) define the current system; [docs/ROADMAP.md](docs/ROADMAP.md) tracks upcoming milestones.

## Architecture

- Keep `Thread` as the sole top-level runtime entity in the core kernel. Multi-thread orchestration, scheduling, MCP connections, OAuth, and UI live in host/app layers outside the core.
- Follow ordered `Event` / `Effect` transitions in `Thread.step`. Keep the core free of ambient I/O, clocks, entropy, and mutable global state; inject timestamps, seeds, and external results. Keep all native host I/O explicit through `std.Io`.
- Never dispatch tools from a partial model response. Apply identical admission checks to direct tool calls and nested Code Mode subcalls. External tools are accessible only through Code Mode (`execute`, QuickJS-ng).
- Commit and confirm state before publishing dependent effects or dispatching tools. Reconcile uncertain commits before retrying; never blindly replay unsafe external effects.
- Keep optional capabilities (such as `skills` and `heuristics`) in `packages/extensions/` (opt-in, default off) without adding fields to `Thread`. Keep zero legacy shims, zero dead code, and zero historical compatibility layers.
- Keep dependencies strictly acyclic (`packages/core` <- `packages/extensions` <- `packages/host` <- `{packages/mcp, packages/acp}` <- `apps/cli`; `packages/acp`'s `octoii_acp_wire` sub-module has zero workspace dependencies). Keep C dependencies declared only once in `packages/core/build.zig.zon` and avoid Rust. Prefer Zig std and minimal C dependencies via `b.addTranslateC`.

## Zig and Ownership

- Write source code, identifiers, comments, and user-facing strings in English (non-English test fixtures are permitted).
- Use GPA for owned state and arenas for request-scoped data. Pair every allocation with `defer`, `errdefer`, or explicit `deinit`. Never retain borrowed slices across a `Thread.step` transition or hold pointers into growing collections.
- Use typed IDs, checked arithmetic, and bounded allocations. Validate lengths, nesting depth, and item counts before allocating. Keep credentials out of persisted state, events, and diagnostics.
- Use Zig 0.17.1 syntax (`@backingInt`, `@fromBackingInt`, `@splat`, `@typeInfo`, unmanaged collections with explicit allocators). Keep unsafe casts strictly at narrow C/WASI ABI boundaries and verify C allocations for null.

## Verification

Run all checks before reporting completion:

```sh
zig fmt --check build.zig build.zig.zon packages apps probes/*.zig
zig build test --summary all
zig build -Doptimize=ReleaseSafe
(cd packages/core && zig build -Doptimize=ReleaseSafe && zig build test --summary all)
```

Use `std.testing.allocator` and `std.testing.io` in tests with zero leaks. Add `std.testing.fuzz` targets with `std.testing.Smith` for decoders and parsers, deterministic golden vectors for wire and storage formats, and recovery tests for interruption boundaries. Run ReleaseSafe tests, WASI tests, and affected `probes/` regressions for cross-host or host-layer changes.

## Collaboration

- Work directly in the current session without subagents unless explicitly instructed. Keep changes within assigned scope and report verification results and blockers accurately.
- Do not commit or push unless explicitly instructed.
- Ask for explicit confirmation before publicly sharing private user contact details.
