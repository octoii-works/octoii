//! RFC-0002 §1.3 & §3: Headless `ProcIo.pipe` child execution engine.
//!
//! Spawns a detached process-group subprocess via Zig 0.17.1 `std.process.spawn` with
//! strict `sandbox.buildSanitizedEnv` (NO OSC tokens injected), bounded 1 MiB async
//! stdout/stderr ring buffers, bounded `readChunk` (<= 256 KiB), and zombie-free teardown.

const std = @import("std");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;
const sandbox = @import("../sandbox/root.zig");
const protocol = @import("../protocol/root.zig");

pub const MAX_PIPE_RING_BYTES: usize = 1024 * 1024;
pub const MAX_PIPE_READ_BYTES: usize = 256 * 1024;

pub const SpawnPipeOptions = struct {
    instance: core.ProcInstance,
    session_id: core.SessionId,
    program: []const u8,
    args: []const []const u8 = &.{},
    cwd: ?[]const u8 = null,
    net_scope: core.NetScope = .full,
    host_env: []const sandbox.EnvPair = &.{},
    injected_secrets: []const sandbox.EnvPair = &.{},
    extra_env: []const sandbox.EnvPair = &.{},
};

pub const ReadChunkResult = struct {
    data: []u8,
    eof: bool,
};

const StreamRing = struct {
    mutex: std.Io.Mutex = .init,
    cond: std.Io.Condition = .init,
    buf: std.ArrayList(u8) = .empty,
    eof: bool = false,

    fn deinit(self: *StreamRing, gpa: std.mem.Allocator) void {
        self.buf.deinit(gpa);
        self.* = undefined;
    }

    fn pushBounded(self: *StreamRing, io: std.Io, gpa: std.mem.Allocator, chunk: []const u8) void {
        self.mutex.lockUncancelable(io);
        defer self.mutex.unlock(io);

        if (chunk.len >= MAX_PIPE_RING_BYTES) {
            self.buf.clearRetainingCapacity();
            self.buf.appendSlice(gpa, chunk[chunk.len - MAX_PIPE_RING_BYTES ..]) catch {};
        } else {
            const overflow = (self.buf.items.len + chunk.len) -| MAX_PIPE_RING_BYTES;
            if (overflow > 0) {
                const remain = self.buf.items.len - overflow;
                std.mem.copyForwards(u8, self.buf.items[0..remain], self.buf.items[overflow..]);
                self.buf.items.len = remain;
            }
            self.buf.appendSlice(gpa, chunk) catch {};
        }
        self.cond.broadcast(io);
    }

    fn markEof(self: *StreamRing, io: std.Io) void {
        self.mutex.lockUncancelable(io);
        defer self.mutex.unlock(io);
        self.eof = true;
        self.cond.broadcast(io);
    }

    fn readChunk(
        self: *StreamRing,
        io: std.Io,
        gpa: std.mem.Allocator,
        max_bytes: u32,
        timeout_ms: ?u64,
    ) (kernel_error.Error || std.mem.Allocator.Error)!ReadChunkResult {
        const cap: usize = @min(@as(usize, max_bytes), MAX_PIPE_READ_BYTES);
        self.mutex.lockUncancelable(io);
        defer self.mutex.unlock(io);

        const deadline_ms: ?u64 = if (timeout_ms) |ms| nowAwakeMs(io) +| ms else null;
        while (self.buf.items.len == 0 and !self.eof and cap > 0) {
            if (deadline_ms) |dl| {
                const now = nowAwakeMs(io);
                if (now >= dl) break;
                const rem_ns: i96 = @as(i96, dl - now) * std.time.ns_per_ms;
                self.cond.waitTimeout(io, &self.mutex, .{
                    .duration = .{ .raw = .{ .nanoseconds = rem_ns }, .clock = .awake },
                }) catch |err| switch (err) {
                    error.Timeout => break,
                    error.Canceled => return error.Einternal,
                };
            } else {
                self.cond.wait(io, &self.mutex) catch return error.Einternal;
            }
        }

        const take = @min(cap, self.buf.items.len);
        const out = try gpa.alloc(u8, take);
        if (take > 0) {
            @memcpy(out, self.buf.items[0..take]);
            const rem = self.buf.items.len - take;
            if (rem > 0) {
                std.mem.copyForwards(u8, self.buf.items[0..rem], self.buf.items[take..]);
            }
            self.buf.items.len = rem;
        }
        const at_eof = self.eof and self.buf.items.len == 0;
        return .{ .data = out, .eof = at_eof };
    }
};

pub const PipeExitCallback = struct {
    ctx: ?*anyopaque = null,
    on_exit: ?*const fn (ctx: ?*anyopaque, instance: core.ProcInstance, session_id: core.SessionId, code: ?i32, reason: core.ExitReason) void = null,
};

pub const PipeProc = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    instance: core.ProcInstance,
    session_id: core.SessionId,

    child: std.process.Child,
    pid: std.posix.pid_t,
    stdin_file: ?std.Io.File,

    stdout_ring: StreamRing = .{},
    stderr_ring: StreamRing = .{},

    stdout_thread: ?std.Thread = null,
    stderr_thread: ?std.Thread = null,
    reap_thread: ?std.Thread = null,

    mutex: std.Io.Mutex = .init,
    exit_cond: std.Io.Condition = .init,
    exited: bool = false,
    reaped: bool = false,
    paused: bool = false,
    stop_requested: bool = false,
    exit_code: ?i32 = null,
    exit_reason: ?core.ExitReason = null,
    exited_ms: ?u64 = null,
    exit_cb: PipeExitCallback = .{},

    pub fn spawn(io: std.Io, gpa: std.mem.Allocator, opts: SpawnPipeOptions, exit_cb: PipeExitCallback) !*PipeProc {
        if (opts.program.len == 0 or std.mem.indexOfScalar(u8, opts.program, 0) != null) {
            return error.Eperm;
        }

        var arena_state = std.heap.ArenaAllocator.init(gpa);
        defer arena_state.deinit();
        const aa = arena_state.allocator();

        var sanitized = try sandbox.buildSanitizedEnv(aa, opts.host_env, opts.net_scope, opts.injected_secrets);
        _ = &sanitized;

        var env_map: std.process.Environ.Map = .init(aa);
        var has_path = false;
        for (sanitized.items) |p| {
            if (std.mem.eql(u8, p.key, "PATH")) has_path = true;
            try env_map.put(p.key, p.value);
        }
        if (!has_path) try env_map.put("PATH", "/usr/local/bin:/usr/bin:/bin");

        for (opts.extra_env) |p| {
            if (std.mem.indexOfScalar(u8, p.key, 0) != null or std.mem.indexOfScalar(u8, p.value, 0) != null) {
                return error.Eperm;
            }
            if (core.secrets.isReservedOrDangerousEnvName(p.key)) return error.Eperm;
            try env_map.put(p.key, p.value);
        }

        // Inject ONLY kernel identity vars — NEVER inject OSC7901_TOKEN / OSC7577_TOKEN on Pipe procs!
        const proc_hex = try std.fmt.allocPrint(aa, "{f}", .{opts.instance.proc_id});
        const sess_hex = try std.fmt.allocPrint(aa, "{f}", .{opts.session_id});
        try env_map.put("OCTOII_PROC_ID", proc_hex);
        try env_map.put("OCTOII_SESSION_ID", sess_hex);

        const argv = try aa.alloc([]const u8, opts.args.len + 1);
        argv[0] = opts.program;
        @memcpy(argv[1..], opts.args);

        const cwd: std.process.Child.Cwd = if (opts.cwd) |c| .{ .path = c } else .inherit;

        var child = try std.process.spawn(io, .{
            .argv = argv,
            .cwd = cwd,
            .environ_map = &env_map,
            .stdin = .pipe,
            .stdout = .pipe,
            .stderr = .pipe,
            .pgid = 0,
        });
        errdefer child.kill(io);

        const self = try gpa.create(PipeProc);
        errdefer gpa.destroy(self);

        const pid = child.id.?;
        const stdin_file = child.stdin;
        const stdout_file = child.stdout.?;
        const stderr_file = child.stderr.?;
        // Manage pipe FDs explicitly so reader threads & writeStdin control close timing safely.
        child.stdin = null;
        child.stdout = null;
        child.stderr = null;

        self.* = .{
            .io = io,
            .gpa = gpa,
            .instance = opts.instance,
            .session_id = opts.session_id,
            .child = child,
            .pid = pid,
            .stdin_file = stdin_file,
            .exit_cb = exit_cb,
        };

        self.stdout_thread = try std.Thread.spawn(.{}, pipeReaderMain, .{ self, stdout_file, &self.stdout_ring });
        errdefer {
            stdout_file.close(io);
            if (self.stdout_thread) |t| t.join();
        }
        self.stderr_thread = try std.Thread.spawn(.{}, pipeReaderMain, .{ self, stderr_file, &self.stderr_ring });
        errdefer {
            stderr_file.close(io);
            if (self.stderr_thread) |t| t.join();
        }
        self.reap_thread = try std.Thread.spawn(.{}, reaperThreadMain, .{self});
        return self;
    }

    pub fn deinit(self: *PipeProc) void {
        self.mutex.lockUncancelable(self.io);
        const need_kill = !self.exited and !self.reaped;
        if (self.stdin_file) |f| {
            f.close(self.io);
            self.stdin_file = null;
        }
        self.mutex.unlock(self.io);

        if (need_kill) {
            std.posix.kill(-self.pid, .KILL) catch std.posix.kill(self.pid, .KILL) catch {};
        }

        if (self.reap_thread) |t| {
            t.join();
            self.reap_thread = null;
        }
        if (self.stdout_thread) |t| {
            t.join();
            self.stdout_thread = null;
        }
        if (self.stderr_thread) |t| {
            t.join();
            self.stderr_thread = null;
        }

        self.stdout_ring.deinit(self.gpa);
        self.stderr_ring.deinit(self.gpa);
        self.gpa.destroy(self);
    }

    pub fn writeStdin(self: *PipeProc, data: []const u8, close_stdin: bool) kernel_error.Error!u64 {
        self.mutex.lockUncancelable(self.io);
        const f = self.stdin_file orelse {
            self.mutex.unlock(self.io);
            return error.Ebusy;
        };
        if (close_stdin) {
            self.stdin_file = null;
        }
        self.mutex.unlock(self.io);

        var written: usize = 0;
        while (written < data.len) {
            const n = std.c.write(f.handle, data[written..].ptr, data.len - written);
            if (n > 0) {
                written += @intCast(n);
                continue;
            }
            const err = std.posix.errno(n);
            if (err == .INTR) continue;
            if (close_stdin) f.close(self.io);
            return error.Einternal;
        }

        if (close_stdin) f.close(self.io);
        return @intCast(written);
    }

    pub fn readChunk(
        self: *PipeProc,
        gpa: std.mem.Allocator,
        stream_kind: protocol.PipeStream,
        max_bytes: u32,
        timeout_ms: ?u64,
    ) (kernel_error.Error || std.mem.Allocator.Error)!ReadChunkResult {
        const ring = switch (stream_kind) {
            .stdout => &self.stdout_ring,
            .stderr => &self.stderr_ring,
        };
        return try ring.readChunk(self.io, gpa, max_bytes, timeout_ms);
    }

    pub fn signal(self: *PipeProc, sig: core.StopSignal) kernel_error.Error!void {
        self.mutex.lockUncancelable(self.io);
        if (self.exited) {
            self.mutex.unlock(self.io);
            return;
        }
        if (sig != .interrupt) self.stop_requested = true;
        self.mutex.unlock(self.io);

        const posix_sig: std.posix.SIG = switch (sig) {
            .interrupt => .INT,
            .terminate => .TERM,
            .kill => .KILL,
        };
        std.posix.kill(-self.pid, posix_sig) catch {
            std.posix.kill(self.pid, posix_sig) catch |err| switch (err) {
                error.ProcessNotFound => return,
                error.PermissionDenied => return error.Eperm,
                else => return error.Einternal,
            };
        };
    }

    pub fn pause(self: *PipeProc) kernel_error.Error!void {
        self.mutex.lockUncancelable(self.io);
        if (self.exited) {
            self.mutex.unlock(self.io);
            return error.Ebusy;
        }
        self.paused = true;
        self.mutex.unlock(self.io);

        std.posix.kill(-self.pid, .STOP) catch std.posix.kill(self.pid, .STOP) catch return error.Einternal;
    }

    pub fn resumeProc(self: *PipeProc) kernel_error.Error!void {
        self.mutex.lockUncancelable(self.io);
        if (self.exited) {
            self.mutex.unlock(self.io);
            return error.Ebusy;
        }
        self.paused = false;
        self.mutex.unlock(self.io);

        std.posix.kill(-self.pid, .CONT) catch std.posix.kill(self.pid, .CONT) catch return error.Einternal;
    }

    pub fn waitExit(self: *PipeProc, timeout_ms: ?u64) kernel_error.Error!struct {
        timed_out: bool,
        code: ?i32,
        reason: ?core.ExitReason,
    } {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        const deadline_ms: ?u64 = if (timeout_ms) |ms| nowAwakeMs(self.io) +| ms else null;
        while (!self.exited) {
            if (deadline_ms) |dl| {
                const now = nowAwakeMs(self.io);
                if (now >= dl) return .{ .timed_out = true, .code = null, .reason = null };
                const rem_ns: i96 = @as(i96, dl - now) * std.time.ns_per_ms;
                self.exit_cond.waitTimeout(self.io, &self.mutex, .{
                    .duration = .{ .raw = .{ .nanoseconds = rem_ns }, .clock = .awake },
                }) catch |err| switch (err) {
                    error.Timeout => return .{ .timed_out = true, .code = null, .reason = null },
                    error.Canceled => return error.Einternal,
                };
            } else {
                self.exit_cond.wait(self.io, &self.mutex) catch return error.Einternal;
            }
        }
        return .{ .timed_out = false, .code = self.exit_code, .reason = self.exit_reason };
    }

    fn pipeReaderMain(self: *PipeProc, file: std.Io.File, ring: *StreamRing) void {
        defer file.close(self.io);
        defer ring.markEof(self.io);

        var buf: [8192]u8 = undefined;
        while (true) {
            const n = std.posix.read(file.handle, &buf) catch break;
            if (n == 0) break;
            ring.pushBounded(self.io, self.gpa, buf[0..n]);
        }
    }

    fn reaperThreadMain(self: *PipeProc) void {
        const term = self.child.wait(self.io) catch {
            self.recordExit(null, .lost, false);
            return;
        };
        var code: ?i32 = null;
        const base_reason: core.ExitReason = switch (term) {
            .exited => |c| blk: {
                code = @intCast(c);
                break :blk .{ .code = @intCast(c) };
            },
            .signal => |s| .{ .signal = @intCast(@backingInt(s)) },
            else => .lost,
        };
        self.recordExit(code, base_reason, term == .exited or term == .signal);
    }

    fn recordExit(self: *PipeProc, code: ?i32, base_reason: core.ExitReason, allow_stopped_override: bool) void {
        self.mutex.lockUncancelable(self.io);
        const reason: core.ExitReason = if (allow_stopped_override and self.stop_requested)
            .stopped_by_caller
        else
            base_reason;
        self.exited = true;
        self.reaped = true;
        self.exit_code = code;
        self.exit_reason = reason;
        self.exited_ms = @intCast(@max(0, @divTrunc(std.Io.Clock.real.now(self.io).nanoseconds, std.time.ns_per_ms)));
        self.exit_cond.broadcast(self.io);
        self.mutex.unlock(self.io);

        if (self.exit_cb.on_exit) |f| {
            f(self.exit_cb.ctx, self.instance, self.session_id, code, reason);
        }
    }
};

fn nowAwakeMs(io: std.Io) u64 {
    const ns = std.Io.Clock.awake.now(io).nanoseconds;
    if (ns <= 0) return 0;
    return @intCast(@divTrunc(ns, std.time.ns_per_ms));
}

test "PipeProc runs headless /bin/sh, streams stdin/stdout/stderr, omits OSC tokens, and reaps cleanly" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var proc = try PipeProc.spawn(io, gpa, .{
        .instance = .{ .proc_id = core.ProcId.fromBytes(@splat(0x55)), .instance_gen = 1 },
        .session_id = core.SessionId.fromBytes(@splat(0x66)),
        .program = "/bin/sh",
        .args = &.{ "-c", "read line; printf 'out:%s:%s\\n' \"$line\" \"$OSC7901_TOKEN\"; printf 'err-msg\\n' >&2" },
    }, .{});
    defer proc.deinit();

    const written = try proc.writeStdin("hello-pipe\n", true);
    try std.testing.expectEqual(@as(u64, 11), written);

    const outcome = try proc.waitExit(5_000);
    try std.testing.expect(!outcome.timed_out);
    try std.testing.expectEqual(@as(?i32, 0), outcome.code);

    const out_chunk = try proc.readChunk(gpa, .stdout, 1024, 1000);
    defer gpa.free(out_chunk.data);
    try std.testing.expectEqualStrings("out:hello-pipe:\n", out_chunk.data);

    const err_chunk = try proc.readChunk(gpa, .stderr, 1024, 1000);
    defer gpa.free(err_chunk.data);
    try std.testing.expectEqualStrings("err-msg\n", err_chunk.data);
}
