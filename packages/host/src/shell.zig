//! POSIX host. The caller supplies the environment and output directory.
const std = @import("std");
const Io = std.Io;
const Allocator = std.mem.Allocator;
const core = @import("octoii_core");
const sh = core.env_shell;
const Capture = core.OutputCapture;
const os = @import("builtin").os.tag;

// Best-effort progress is independent of capture. Never wait for queue
// space while the child may be blocked writing to either pipe.
fn forward(queue: *Io.Queue(u8), stop: *const Io.Event, io: Io, sink: sh.Progress) void {
    var buffer: [4096]u8 = undefined;
    while (true) {
        const n = queue.get(io, &buffer, 1) catch return;
        if (stop.isSet()) return;
        sink.emit(sink.context, buffer[0..n]);
    }
}

pub const NativeShell = struct {
    base: *const std.process.Environ.Map,
    log_dir: Io.Dir,
    interpreter: []const u8,
    binding: []const u8,

    pub fn init(io: Io, base: *const std.process.Environ.Map, log_dir: Io.Dir, binding: []const u8, explicit: ?[]const u8) !NativeShell {
        if (os != .linux and os != .macos) return error.UnsupportedPlatform;
        const interpreter = if (explicit) |path| blk: {
            if (!std.fs.path.isAbsolute(path)) return error.InvalidPath;
            try checkInterpreter(io, path);
            break :blk path;
        } else try select(io, base);
        return .{ .base = base, .log_dir = log_dir, .binding = binding, .interpreter = interpreter };
    }

    fn checkInterpreter(io: Io, path: []const u8) !void {
        try Io.Dir.accessAbsolute(io, path, .{ .execute = true });
        // Execute permission on a directory only permits traversal.
        if ((try Io.Dir.cwd().statFile(io, path, .{})).kind != .file) return error.ShellUnavailable;
    }

    fn select(io: Io, base: *const std.process.Environ.Map) ![]const u8 {
        if (base.get("SHELL")) |path| {
            if (std.fs.path.isAbsolute(path)) for ([_][]const u8{ "sh", "bash", "zsh", "dash", "ksh" }) |candidate| {
                if (!std.mem.eql(u8, std.fs.path.basename(path), candidate)) continue;
                checkInterpreter(io, path) catch |err| switch (err) {
                    error.Canceled => return err,
                    else => continue,
                };
                return path;
            };
        }
        for ([_][]const u8{ if (os == .macos) "/bin/zsh" else "/bin/bash", "/bin/bash", "/bin/sh" }) |path| {
            checkInterpreter(io, path) catch |err| switch (err) {
                error.Canceled => return err,
                else => continue,
            };
            return path;
        }
        return error.ShellUnavailable;
    }
    pub fn interface(self: *NativeShell) sh.Shell {
        return .{ .context = self, .name = std.fs.path.basename(self.interpreter), .binding = self.binding, .exec_fn = run };
    }

    fn run(ctx: *anyopaque, io: Io, a: Allocator, command: sh.Command, options: sh.ExecOptions, progress: ?sh.Progress) !sh.ExecResult {
        if (os != .linux and os != .macos) return error.UnsupportedPlatform;
        const self: *NativeShell = @ptrCast(@alignCast(ctx));
        if (options.timeout_ms == 0 or options.max_output_bytes == 0 or options.max_output_lines == 0) return error.InvalidOptions;
        var env = if (options.inherit_env) try self.base.clone(a) else std.process.Environ.Map.init(a);
        defer env.deinit();
        if (options.inherit_env) {
            try env.put("TERM", "dumb");
            try env.put("NO_COLOR", "1");
            try env.put("PAGER", "cat");
            try env.put("GIT_PAGER", "cat");
            try env.put("GIT_TERMINAL_PROMPT", "0");
            try env.put("GIT_EDITOR", "false");
            try env.put("GIT_SEQUENCE_EDITOR", "false");
        }
        for (options.env) |entry| {
            if (!std.process.Environ.Map.validateKeyForPut(entry.name)) return error.InvalidEnvironment;
            if (entry.value) |v| {
                if (std.mem.findScalar(u8, v, 0) != null) return error.InvalidEnvironment;
                try env.put(entry.name, v);
            } else _ = env.swapRemove(entry.name);
        }
        const argv: []const []const u8 = switch (command) {
            .shell => |text| if (text.len == 0) return error.InvalidCommand else &.{ self.interpreter, "-c", text },
            .argv => |args| args,
        };
        if (argv.len == 0 or argv[0].len == 0) return error.InvalidCommand;
        for (argv) |arg| if (std.mem.findScalar(u8, arg, 0) != null) return error.InvalidCommand;
        var capture = try Capture.init(a, io, self.log_dir, options.max_file_bytes);
        defer capture.deinit(a, io);
        capture.keep_inline = false;
        capture.byte_limit = @min(options.max_output_bytes, 50 * 1024);
        capture.line_limit = @min(options.max_output_lines, 2000);
        var bytes_pending: [8192]u8 = undefined;
        var updates = Io.Queue(u8).init(&bytes_pending);
        var stop_updates: Io.Event = .unset;
        var reporter = if (progress) |sink| io.concurrent(forward, .{ &updates, &stop_updates, io, sink }) catch null else null;
        defer if (reporter) |*future| {
            stop_updates.set(io);
            updates.close(io);
            future.cancel(io);
        };
        const start = Io.Clock.Timestamp.now(io, .awake);
        var child = try std.process.spawn(io, .{ .argv = argv, .environ_map = &env, .cwd = .{ .path = options.cwd }, .pgid = 0, .stdin = .ignore, .stdout = .pipe, .stderr = .pipe });
        const pid = child.id.?;
        defer child.kill(io);
        var buffers: Io.File.MultiReader.Buffer(2) = undefined;
        var reader: Io.File.MultiReader = undefined;
        reader.init(a, io, buffers.toStreams(), &.{ child.stdout.?, child.stderr.? });
        defer reader.deinit();
        errdefer if (child.id != null) {
            _ = std.c.kill(-pid, .KILL);
        };
        var timed_out = false;
        var cancelled = false;
        var stopping: ?u64 = null;
        var drain: ?u64 = null;
        var eof = false;
        var protection: ?Io.CancelProtection = null;
        defer if (protection) |p| {
            _ = io.swapCancelProtection(p);
        };
        while (true) {
            const elapsed = elapsedMs(io, start);
            const exited = @import("process_c").octoii_process_exited(pid);
            if (exited < 0) return error.ProcessStatus;
            if (exited == 1 and drain == null) drain = elapsed;
            if (drain) |since| {
                if (eof) break;
                if (elapsed - since >= 500) {
                    capture.failure = error.IncompleteDrain;
                    break;
                }
            } else if (stopping) |since| {
                if (elapsed - since >= 3000) _ = std.c.kill(-pid, .KILL);
            } else if (cancelled or elapsed >= options.timeout_ms orelse std.math.maxInt(u64)) {
                timed_out = !cancelled;
                stopping = elapsed;
                _ = std.c.kill(-pid, .TERM);
            }
            if (eof) {
                io.sleep(.{ .nanoseconds = 2 * std.time.ns_per_ms }, .awake) catch {
                    cancelled = true;
                    protection = io.swapCancelProtection(.blocked);
                };
                continue;
            }
            reader.fill(4096, .{ .duration = .{ .clock = .awake, .raw = .fromMilliseconds(10) } }) catch |err| switch (err) {
                error.Timeout => continue,
                error.Canceled => {
                    cancelled = true;
                    protection = io.swapCancelProtection(.blocked);
                    continue;
                },
                error.EndOfStream => {
                    eof = true;
                    reader.checkAnyError() catch |e| {
                        capture.failure = e;
                    };
                    continue;
                },
                else => return err,
            };
            for (0..2) |i| {
                const pipe = reader.reader(i);
                const bytes = pipe.buffered();
                try capture.push(io, bytes);
                if (reporter != null and bytes.len > 0) {
                    _ = updates.putUncancelable(io, bytes, 0) catch 0;
                }
                pipe.tossBuffered();
            }
        }
        // The unreaped leader keeps its process group ID reserved.
        _ = std.c.kill(-pid, .KILL);
        const term = try child.wait(io);
        const code = if (term == .exited) term.exited else null;
        const saved = try capture.finish(a, io, code);
        return .{
            .termination = if (timed_out) .timed_out else if (cancelled and stopping != null) .cancelled else if (code != null) .exited else .signaled,
            .signal = if (term == .signal) try std.fmt.allocPrint(a, "{t}", .{term.signal}) else null,
            .exit_code = if (code) |n| n else null,
            .output = saved.text,
            .truncated = saved.truncated,
            .saved = if (saved.truncated and saved.path != null) .{ .id = saved.id, .digest = saved.digest } else null,
            .full_output_path = if (saved.truncated) saved.path else null,
            .output_error = if (saved.save_error) |e| @errorName(e) else null,
            .total_bytes = saved.total_bytes,
            .total_lines = saved.total_lines,
            .duration_ms = elapsedMs(io, start),
        };
    }

    fn elapsedMs(io: Io, start: Io.Clock.Timestamp) u64 {
        return @intCast(@max(0, start.durationTo(Io.Clock.Timestamp.now(io, .awake)).raw.toMilliseconds()));
    }
};

test "cancelling during pipe drain preserves the exited leader's status" {
    const t = std.testing;
    if (os != .macos and os != .linux) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const cwd = try tmp.dir.realPathFileAlloc(t.io, ".", a);
    const base = std.process.Environ.Map.init(a);
    var host = try NativeShell.init(t.io, &base, tmp.dir, "test", "/bin/sh");
    // The descendant holds the output pipe open while waitid(WNOWAIT)
    // proves the leader already exited. Never infer exit from elapsed time.
    for (0..4) |_| {
        var worker = try t.io.concurrent(sh.Shell.exec, .{ host.interface(), t.io, a, sh.Command{
            .shell = "echo $$ > leader; /bin/sleep 2 & printf done; exit 7",
        }, sh.ExecOptions{ .cwd = cwd }, null });
        defer _ = worker.cancel(t.io) catch {};
        var buf: [32]u8 = undefined;
        for (0..1000) |_| {
            try t.io.sleep(.{ .nanoseconds = std.time.ns_per_ms }, .awake);
            const bytes = tmp.dir.readFile(t.io, "leader", &buf) catch |err| switch (err) {
                error.FileNotFound => continue,
                else => return err,
            };
            if (!std.mem.endsWith(u8, bytes, "\n")) continue;
            const pid = try std.fmt.parseInt(c_int, bytes[0 .. bytes.len - 1], 10);
            if (@import("process_c").octoii_process_exited(pid) == 1) break;
        } else return error.ExitNotObserved;
        const result = try worker.cancel(t.io);
        try t.expectEqual(.exited, result.termination);
        try t.expectEqual(7, result.exit_code.?);
        try t.expectEqualStrings("done", result.output);
        try tmp.dir.deleteFile(t.io, "leader");
    }
}

test "the deadline covers continuous output and a live process after both pipes close" {
    if (os != .macos and os != .linux) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const dir = try tmp.dir.realPathFileAlloc(t.io, ".", a);
    const base = std.process.Environ.Map.init(a);
    var host = try NativeShell.init(t.io, &base, tmp.dir, "local", "/bin/sh");
    for ([_][]const u8{
        \\echo $$ > leader; printf start; i=0
        \\while [ "$i" -lt 500 ]; do printf x; /bin/sleep 0.02; i=$((i+1)); done
        ,
        \\echo $$ > leader; printf start; exec 1>&- 2>&-; exec /bin/sleep 10
        ,
    }, 0..) |command, i| {
        const result = try host.interface().exec(t.io, a, .{ .shell = command }, .{ .cwd = dir, .timeout_ms = 350 }, null);
        try t.expectEqual(.timed_out, result.termination);
        try t.expect(result.duration_ms >= 350 and result.duration_ms < 6000);
        try t.expect(std.mem.startsWith(u8, result.output, "start"));
        if (i == 0) try t.expect(result.output.len > 6) else try t.expectEqualStrings("start", result.output);
        const raw = try tmp.dir.readFileAlloc(t.io, "leader", a, .limited(64));
        const pid = try std.fmt.parseInt(c_int, std.mem.trim(u8, raw, "\n"), 10);
        try t.expect(pid > 0);
        // Signal zero only checks liveness. A zombie would still be visible.
        try t.expectError(error.ProcessNotFound, std.posix.kill(pid, @fromBackingInt(@intCast(0))));
        try tmp.dir.deleteFile(t.io, "leader");
    }
}

test "environment overrides, deletion and empty values are scoped to one invocation" {
    if (os != .macos and os != .linux) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const cwd = try tmp.dir.realPathFileAlloc(t.io, ".", a);
    var base = std.process.Environ.Map.init(a);
    defer base.deinit();
    try base.put("BASE_ONLY", "host");
    try base.put("REPLACED", "base");
    try base.put("REMOVED", "base");
    try base.put("EMPTY", "base");
    try base.put("TERM", "interactive");
    var host = try NativeShell.init(t.io, &base, tmp.dir, "local", "/bin/sh");
    const command = sh.Command{ .argv = &.{"/usr/bin/env"} };
    const overrides = [_]sh.EnvEntry{
        .{ .name = "REPLACED", .value = "new" },
        .{ .name = "REMOVED", .value = null },
        .{ .name = "EMPTY", .value = "" },
        .{ .name = "TERM", .value = "custom" },
        .{ .name = "GIT_EDITOR", .value = null },
    };
    for ([_]bool{ true, false }) |inherit| {
        const result = try host.interface().exec(t.io, a, command, .{ .cwd = cwd, .inherit_env = inherit, .env = &overrides }, null);
        try t.expectEqual(0, result.exit_code.?);
        const lines = try std.mem.concat(a, u8, &.{ "\n", result.output });
        for ([_][]const u8{ "\nREPLACED=new\n", "\nEMPTY=\n", "\nTERM=custom\n" }) |field|
            try t.expect(std.mem.find(u8, lines, field) != null);
        for ([_][]const u8{ "\nREMOVED=", "\nGIT_EDITOR=", "\nCI=" }) |field|
            try t.expect(std.mem.find(u8, lines, field) == null);
        for ([_][]const u8{ "\nBASE_ONLY=host\n", "\nNO_COLOR=1\n", "\nPAGER=cat\n", "\nGIT_PAGER=cat\n", "\nGIT_TERMINAL_PROMPT=0\n", "\nGIT_SEQUENCE_EDITOR=false\n" }) |field|
            try t.expectEqual(inherit, std.mem.find(u8, lines, field) != null);
    }
    const fresh = try host.interface().exec(t.io, a, command, .{ .cwd = cwd }, null);
    for ([_][]const u8{ "EMPTY=base\n", "REMOVED=base\n", "REPLACED=base\n", "TERM=dumb\n", "GIT_EDITOR=false\n" }) |field|
        try t.expect(std.mem.find(u8, fresh.output, field) != null);
    try t.expectEqualStrings("interactive", base.get("TERM").?);
}

test "full log storage and inherited pipes never hide the exit code or a partial tail" {
    if (os != .macos and os != .linux) return error.SkipZigTest;
    const t = std.testing;
    const Full = struct {
        fn operate(ctx: ?*anyopaque, op: Io.Operation) Io.Cancelable!Io.Operation.Result {
            if (op == .file_write_streaming) return .{ .file_write_streaming = error.NoSpaceLeft };
            return t.io.vtable.operate(ctx, op);
        }
    };
    var table = t.io.vtable.*;
    table.operate = Full.operate;
    const full: Io = .{ .vtable = &table, .userdata = t.io.userdata };
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const cwd = try tmp.dir.realPathFileAlloc(t.io, ".", a);
    const base = std.process.Environ.Map.init(a);
    var host = try NativeShell.init(t.io, &base, tmp.dir, "local", "/bin/sh");
    for ([_]bool{ true, false }) |disk_full| {
        const cmd = if (disk_full)
            "/usr/bin/yes abc | /usr/bin/head -n 60000; printf 'tail\\n'; exit 7"
        else
            "/bin/sleep 10 & printf 'start\\ntail\\n'; exit 7";
        const result = try host.interface().exec(if (disk_full) full else t.io, a, .{ .shell = cmd }, .{ .cwd = cwd, .max_output_lines = 1 }, null);
        try t.expectEqual(.exited, result.termination);
        try t.expectEqual(7, result.exit_code.?);
        try t.expect(result.duration_ms < 5000);
        try t.expectEqualStrings("tail\n", result.output);
        try t.expect(result.truncated and result.saved == null and result.full_output_path == null);
        try t.expectEqualStrings(if (disk_full) "NoSpaceLeft" else "IncompleteDrain", result.output_error.?);
        if (disk_full) try t.expectEqual(240005, result.total_bytes);
        const logs = try tmp.dir.openDir(t.io, ".", .{ .iterate = true });
        defer logs.close(t.io);
        var it = logs.iterate();
        try t.expectEqual(null, try it.next(t.io));
    }
}

test "explicit interpreters must be executable files and never fall back to SHELL" {
    if (os != .macos and os != .linux) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const dir = try tmp.dir.realPathFileAlloc(t.io, ".", a);
    var base = std.process.Environ.Map.init(a);
    defer base.deinit();
    try base.put("SHELL", "/bin/sh");
    const absent = try std.fs.path.join(a, &.{ dir, "missing" });
    try t.expectError(error.FileNotFound, NativeShell.init(t.io, &base, tmp.dir, "local", absent));
    try t.expectError(error.ShellUnavailable, NativeShell.init(t.io, &base, tmp.dir, "local", dir));
    const fallback = try NativeShell.init(t.io, &base, tmp.dir, "local", null);
    try t.expectEqualStrings("/bin/sh", fallback.interpreter);
}
