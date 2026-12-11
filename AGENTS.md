# Octoii Zig 0.17.1 Engineering & Migration Guide (`AGENTS.md`)

> **Toolchain Pin**: **Zig 0.17.1** (`minimum_zig_version = "0.17.1"`).
> **Architecture Mandate**: **零兼容、零遗留、零垫片、零历史包袱、零 Rust 机械直译**。所有模块严格按 `docs/rfc/RFC-0000` ~ `RFC-0005` 的外部语义与线协议规范，用纯正 **Zig 0.17.1 原生设计哲学**从零重构。
> **Target Audience**: Every human engineer and AI agent (Architect / Implementer / Reviewer) contributing to `octoii-zig`.

---

## 0. Zig-Native Design Philosophy

Write idiomatic Zig 0.17.1 from first principles—do **not** translate Rust patterns line-by-line. Use Zig's strengths (`comptime`, `packed struct`, tagged unions, `ArenaAllocator`, `MultiArrayList`, zero-copy slices, explicit `std.Io`) wherever they make the design simpler, smaller, and faster. Only external RFC semantics, security invariants, and wire/crypto formats (`octoii/v1` CBOR, `O1` envelope, `"octoii-grant-cbor-v1\x00"`, `octoii://pair|join`, OSC, 9 `KernelErrorCode`s) need to match the spec.

---

## 1. Zig 0.17.1 Official Syntax & Standard Library Contract (Hard Rules)

Every snippet below is **verified against local `zig 0.17.1`** (`src/root.zig` smoke tests). Do **NOT** emit Zig 0.13/0.14/0.15/0.16 idioms that were removed or deprecated in 0.17.1.

### 1.1 Removed / Changed Language Syntax & Builtins

| Topic | ❌ Forbidden (Pre-0.17) | ✅ Required (Zig 0.17.1) |
|---|---|---|
| C header interop | `@cImport({ @cInclude("foo.h"); })` | `b.addTranslateC(...)` in `build.zig` + `root_module.addImport("foo_c", mod)` |
| Enum ↔ Int | `@intFromEnum(e)` / `@enumFromInt(n)` | `@backingInt(e)` / `const e: E = @fromBackingInt(n);` (1 arg, uses result type) |
| Array fill / repeat | `[1]u8{0} ** 32` | `var buf: [32]u8 = @splat(0);` |
| `errdefer` | `errdefer \|err\| { ... }` | `errdefer cleanup();` (no error capture) |
| Void value | `void{}` | `{}` |
| `@bitCast` on C structs | `@bitCast(extern_struct)` | Forbidden on `extern struct`/`extern union`; use `@ptrCast` or explicit byte serialization |
| `@hasDecl` | Checking private decls | Returns `true` **only** for `pub` declarations |
| Compiler/lang types | `std.builtin` | `std.lang` (note: `@import("builtin")` remains the target/build info module) |
| Custom formatting | `pub fn format(self, comptime fmt, opts, writer)` + `{}` | `pub fn format(self: Self, w: *std.Io.Writer) std.Io.Writer.Error!void` + **`{f}`** |

### 1.2 Standard Library Collections & Allocators (Zig 0.17.1)

- **`std.ArrayList(T)` is unmanaged by default** (`ArrayListUnmanaged` is deprecated):
  ```zig
  var buf: std.ArrayList(u8) = .empty;
  defer buf.deinit(gpa);
  try buf.append(gpa, 0x42);
  try buf.appendSlice(gpa, "octoii");
  ```
- **Ordered Hash Maps** use `std.array_hash_map.Auto(K, V)` and `std.array_hash_map.String(V)` (unmanaged; `AutoArrayHashMapUnmanaged` / `StringArrayHashMapUnmanaged` are deprecated):
  ```zig
  var map: std.array_hash_map.Auto(u64, u32) = .empty;
  defer map.deinit(gpa);
  try map.put(gpa, 1, 100);
  ```
- **Unordered Hash Maps** use `std.AutoHashMapUnmanaged(K, V)` / `std.StringHashMapUnmanaged(V)` with `.empty` and explicit `gpa`.
- **Bit Sets** use `std.bit_set.Static(N)` / `std.bit_set.Dynamic` (`StaticBitSet` / `DynamicBitSet` are deprecated).
- **Safe/Debug Allocator**: Use `std.heap.SafeAllocator` (also backs `std.testing.allocator`; `DebugAllocator` is replaced).
- **Formatting & Hex**:
  - `std.fmt.allocPrint(gpa, "{s}:{d}", .{ name, id })`
  - `std.fmt.bufPrint(&buf, "{f}", .{value})`
  - `std.fmt.bytesToHex(bytes, .lower)` / `std.fmt.hexToBytes(&out, hex_str)`

### 1.3 `std.Io` Dependency-Injected I/O (Zig 0.17.1)

All OS I/O (files, directories, sockets, clocks, sleep, secure randomness, concurrency) takes an explicit `io: std.Io`:

- **Executable Entry Point ("Juicy Main")**:
  ```zig
  pub fn main(init: std.process.Init) !void {
      const io = init.io;
      const gpa = init.gpa;
      const arena = init.arena.allocator();
      _ = .{ io, gpa, arena };
  }
  ```
- **Unit Tests**: Always use `std.testing.allocator` (leak-checked) and `std.testing.io`.
- **Stdout / File Buffered Writer**:
  ```zig
  var stdout_buf: [4096]u8 = undefined;
  var stdout_writer = std.Io.File.stdout().writer(io, &stdout_buf);
  const out = &stdout_writer.interface;
  try out.print("hello {s}\n", .{"octoii"});
  try out.flush();
  ```
- **In-Memory Readers & Writers**:
  ```zig
  var reader: std.Io.Reader = .fixed(input_bytes);
  var fixed_writer: std.Io.Writer = .fixed(&stack_buf);

  var alloc_writer: std.Io.Writer.Allocating = .init(gpa);
  defer alloc_writer.deinit();
  try alloc_writer.writer.writeAll("payload");
  const written: []const u8 = alloc_writer.written();
  ```
- **Clocks & Entropy**:
  - Wall clock: `std.Io.Clock.real.now(io)` (`ts.nanoseconds`)
  - Monotonic clock: `std.Io.Clock.awake.now(io)` / `std.Io.Clock.boot.now(io)`
  - Secure random bytes: `try std.Io.randomSecure(io, &buf);` (or `io.random(&buf)`)
  - Filesystem: `std.Io.Dir.cwd()`, `dir.openFile(io, path, .{})`, `file.close(io)`.

### 1.4 Built-In Cryptography (`std.crypto`) — Zero External Crypto Deps

Prefer Zig's audited `std.crypto` for all core cryptography:
- **Ed25519**: `std.crypto.sign.Ed25519` (`KeyPair.generate(io)`, `KeyPair.generateDeterministic(seed)`, `kp.sign(msg, null)`, `sig.verify(msg, pk)`)
- **BLAKE3**: `std.crypto.hash.Blake3` (`Blake3.hash(data, &out, .{})`, streaming `Blake3.init(.{})` → `.update(...)` → `.final(&out)`)
- **SHA-256 / HMAC-SHA256**: `std.crypto.hash.sha2.Sha256`, `std.crypto.auth.hmac.sha2.HmacSha256`
- **Constant-Time Equality**: `std.crypto.timing_safe.eql([N]u8, a, b)`
- **Secret Zeroization**: Always scrub secret key buffers with `defer std.crypto.secureZero(u8, &secret_buf);`

### 1.5 Build System (`build.zig`) & C Translation

- Never use `@cImport`. Wire every C header (e.g., `octoii_tunnel.h`, `siphon.h`, `quickjs.h`) in `build.zig` via `b.addTranslateC`:
  ```zig
  const tc = b.addTranslateC(.{
      .root_source_file = b.path("include/example.h"),
      .target = target,
      .optimize = optimize,
      .link_libc = true,
  });
  const c_mod = tc.createModule();
  root_module.addImport("example_c", c_mod);
  ```
- Native Zig dependency (`libghostty-vt 1.0.2`):
  ```zig
  const ghostty_dep = b.dependency("ghostty", .{
      .target = target,
      .optimize = optimize,
  });
  mod.addImport("ghostty-vt", ghostty_dep.module("ghostty-vt"));
  ```

### 1.6 Built-In Fuzzing (`std.testing.fuzz` with `std.testing.Smith`)

Zig 0.17.1 uses `smith: *std.testing.Smith` (NOT raw `[]const u8`):
```zig
test "fuzz cbor decoder" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            var buf: [2048]u8 = undefined;
            const n = smith.slice(&buf);
            // Parse buf[0..n] with std.testing.allocator; errors are fine, panics/leaks are NOT.
            _ = buf[0..n];
        }
    }.testOne, .{});
}
```

---

## 2. Memory Safety & Architecture Guardrails (Roc-Proven Discipline)

1. **Strict Allocator Roles (Naming Convention)**:
   - `gpa: std.mem.Allocator`: General-purpose long-lived heap state. Every allocation MUST be paired with `defer` / `errdefer` or `deinit(gpa)`.
   - `arena: std.mem.Allocator`: Short-lived request/RPC/frame/parse lifetime. Freed in bulk at the request or frame boundary (`var arena_state = std.heap.ArenaAllocator.init(gpa); defer arena_state.deinit();`).
   - Never hide global mutable allocators inside library modules.
2. **Typed IDs & Handles — Zero Cross-Object Raw Pointers**:
   - Domain entities (`Session`, `Proc`, `Grant`, `Ask`, `Artifact`, `Event`) are addressed by typed value IDs (`SessionId`, `ProcId`, etc.) or generational indices in `std.array_hash_map.Auto` / `std.MultiArrayList`.
   - Never store raw `*Session` or `*Proc` pointers across map insertions/removals.
3. **Pure-Core Determinism (Zero Ambient Time / I/O)**:
   - Pure modules (`src/core/`, `src/osc/`, `src/stream/`, `src/layout/`, `src/protocol/`) MUST NOT call wall clocks, filesystem, network, or process syscalls.
   - Pass `now_ms: u64` and explicit buffers/seeds as function parameters so state machines are 100% deterministic and fuzzable.
4. **Defensive Bounds on Untrusted Input**:
   - Enforce RFC hard limits *before* allocating:
     - CBOR frame max size / recursion depth
     - Decompression max size (`2 MiB`, anti-zip-bomb check before allocating output)
     - OSC payload max length, secret redaction, constant-time HMAC token verification
     - `SessionLayout` schema version (`1`), ratio (`100..=900`), unique IDs, `u64::MAX` overflow guard
5. **Release Safety & Zero-Leak Gate**:
   - All tests run with `std.testing.allocator` (`SafeAllocator`): **0 leaks, 0 double-frees, 0 UAF**.
   - Production builds verify under `-Doptimize=ReleaseSafe` (keeps bounds checks, integer overflow checks, and illegal behavior checks active).
   - Never use `@ptrCast` / `@alignCast` / `undefined` carelessly outside thin FFI boundary files (`src/ffi/`, `src/tunnel/`, `src/storage/siphon.zig`, `src/services/quickjs.zig`).

---

## 3. Target Module Layout & Migration Phases

Reference Rust Oracle (read-only for byte-for-byte CBOR / RFC parity tests): `/Users/devxiyang/code/devxiyang/octoii` (`refactor/microkernel`).

```text
octoii-zig/
├── AGENTS.md                 # This specification (authoritative)
├── build.zig / build.zig.zon # Zig 0.17.1 build graph + ghostty-vt 1.0.2 + TranslateC FFI
├── docs/rfc/                 # RFC-0000 .. RFC-0005 (Single Source of Truth)
└── src/
    ├── root.zig              # Top-level library exports & module wiring
    ├── main.zig              # CLI / daemon entrypoint
    ├── core/                 # Phase 1: IDs, KernelError (9 codes), Session, Proc, Grant, Ask, Event, Artifact, Clock
    ├── osc/                  # Phase 1: OSC 133/7900/7901/7577/7/8/52 streaming parser & HMAC gate
    ├── stream/               # Phase 1: FrameBatcher (DEC 2026 / 8ms), LZ4 codec (2 MiB cap), ViewportCheckpoint
    ├── layout/               # Phase 1: SplitTree, TabLayout, SessionLayout (JSON + invariants)
    ├── protocol/             # Phase 1: Canonical CBOR codec + octoii/v1 WireFrame & RpcCall/RpcReply
    ├── tunnel/               # Phase 0/2: Thin Zig wrapper around octoii-tunnel-ffi C ABI
    ├── storage/              # Phase 2: O1 versioned envelope + local atomic 0600 store + libsiphon C ABI
    ├── sandbox/              # Phase 2: FsScope + NetScope + macOS Seatbelt / Linux Landlock
    ├── vault_proxy/          # Phase 2: SSRF-checked egress proxy, TLS, secret injection & streaming redaction
    ├── daemon/               # Phase 3: Microkernel, PTY (ghostty-vt native!), Pipe, UDS + QUIC transport, Guard loop
    ├── client/               # Phase 4: UDS + QUIC client & terminal/event stream handles
    ├── cli/                  # Phase 4: RFC-0003 ergonomic CLI (status, inbox, doctor, reply, wait, shell-init)
    ├── services/             # Phase 4: Home config/memory, ScheduleEngine, MCP clients, QuickJS-ng Code Mode
    └── ffi/                  # Phase 5: Thin C ABI (`octoii.h` + `liboctoii.a` / XCFramework for Swift/macOS/iOS)
```

---

## 4. Verification Checklist (Mandatory Before Reporting Done)

Every task / PR MUST pass **all** of the following commands with exit code `0`:

```bash
zig fmt --check build.zig src
zig build test
zig build -Doptimize=ReleaseSafe
```

Additional gates per layer:
- **Pure modules (`core`, `osc`, `stream`, `layout`, `protocol`)**: Must have `std.testing.fuzz` targets for all decoders/parsers and zero ambient `std.Io` clock/OS calls.
- **Wire / Protocol / Storage (`protocol`, `core`, `storage`)**: Must include golden CBOR / `O1` envelope byte vectors verified byte-for-byte against the Rust reference repo (`/Users/devxiyang/code/devxiyang/octoii`).
- **FFI / C ABI (`tunnel`, `storage`, `services`, `ffi`)**: Every C-allocated handle MUST have an explicit Zig `deinit()` wrapper, null-check, and leak-free round-trip test.

---

## 5. Collaboration & Review Protocol

- **Architect / Reviewer**: Designs module boundaries, owns `AGENTS.md`, `build.zig`, and unsafe C-ABI FFI shims; audits every deliverable for Zig 0.17.1 idioms, memory safety, allocator hygiene, RFC conformance, and security boundaries.
- **Implementer**: Works strictly within assigned file boundaries (`src/<module>/**`), does NOT touch `build.zig.zon` or unrelated modules unless instructed, does NOT run `git commit` / `git push`, and reports exact test & build outputs.
