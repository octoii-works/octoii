//! POSIX process-group host. Isolation is selected explicitly by the caller.
const std = @import("std");
const core = @import("thread.zig");
const Allocator = std.mem.Allocator;
const output_log = @import("shell_output.zig");
pub const Output = output_log.Output;

/// A trusted host chooses the launcher. Its prefix must establish isolation
/// before invoking /bin/sh and must fail closed if that is impossible.
pub const Policy = union(enum) {
    deny,
    trusted,
    launcher: []const []const u8,
};

pub fn run(gpa: Allocator, io: std.Io, cwd: std.Io.Dir, env: *const std.process.Environ.Map, args: core.Shell) !Output {
    return runWithPolicy(gpa, io, cwd, env, args, .trusted);
}

/// Run in an std.Io concurrent task. Cancelling its future or hitting the
/// absolute deadline kills the entire process group before reaping its leader.
pub fn runWithPolicy(gpa: Allocator, io: std.Io, cwd: std.Io.Dir, env: *const std.process.Environ.Map, args: core.Shell, policy: Policy) !Output {
    if (policy == .deny) return error.PolicyDenied;
    try args.validate();
    const dir = try cwd.createDirPathOpen(io, ".octoii/shell", .{ .permissions = .fromMode(0o700) });
    defer dir.close(io);
    return runLogged(gpa, io, cwd, env, args, policy, dir);
}

pub fn runLogged(gpa: Allocator, io: std.Io, cwd: std.Io.Dir, env: *const std.process.Environ.Map, args: core.Shell, policy: Policy, dir: std.Io.Dir) !Output {
    switch (@import("builtin").os.tag) {
        .linux, .macos => {},
        else => return error.UnsupportedPlatform,
    }
    try args.validate();
    const prefix = switch (policy) {
        .deny => return error.PolicyDenied,
        .trusted => &[_][]const u8{},
        .launcher => |argv| blk: {
            if (argv.len == 0 or argv.len > 64 or !std.fs.path.isAbsolute(argv[0])) return error.InvalidLauncher;
            for (argv) |arg| if (std.mem.findScalar(u8, arg, 0) != null) return error.InvalidLauncher;
            break :blk argv;
        },
    };
    const argv = try std.mem.concat(gpa, []const u8, &.{ prefix, &.{ "/bin/sh", "-c", args.command } });
    defer gpa.free(argv);
    const deadline = std.Io.Clock.Timestamp.fromNow(io, .{ .clock = .awake, .raw = .fromMilliseconds(args.timeoutMs) });
    var capture = try output_log.Capture.init(gpa, io, dir, output_log.default_file_limit);
    defer capture.deinit(gpa, io);
    var child = try std.process.spawn(io, .{
        .argv = argv,
        .cwd = if (cwd.handle == std.posix.AT.FDCWD) .inherit else .{ .dir = cwd },
        .environ_map = env,
        .pgid = 0,
        .stdin = .ignore,
        .stdout = .pipe,
        .stderr = .pipe,
    });
    const pid = child.id.?;
    defer child.kill(io);
    var buffer: std.Io.File.MultiReader.Buffer(2) = undefined;
    var reader: std.Io.File.MultiReader = undefined;
    reader.init(gpa, io, buffer.toStreams(), &.{ child.stdout.?, child.stderr.? });
    defer reader.deinit();
    // The unreaped leader prevents the group id being reused.
    errdefer if (child.id != null) {
        _ = std.c.kill(-pid, .KILL);
    };
    while (true) {
        try io.checkCancel();
        if (deadline.durationFromNow(io).raw.nanoseconds <= 0) return error.Timeout;
        reader.fill(4096, .{ .deadline = deadline }) catch |err| switch (err) {
            error.EndOfStream => break,
            else => return err,
        };
        for (0..2) |index| {
            const stream = reader.reader(index);
            try capture.push(io, stream.buffered(), index == 1);
            stream.tossBuffered();
        }
    }
    try reader.checkAnyError();
    while (true) {
        try io.checkCancel();
        const left = deadline.durationFromNow(io).raw.nanoseconds;
        if (left <= 0) return error.Timeout;
        switch (@import("process_c").octoii_process_exited(pid)) {
            1 => break,
            0 => try io.sleep(.{ .nanoseconds = @min(left, 2 * std.time.ns_per_ms) }, .awake),
            else => return error.ProcessStatus,
        }
    }
    _ = std.c.kill(-pid, .KILL);
    const code = switch (try child.wait(io)) {
        .exited => |value| value,
        else => null,
    };
    return capture.finish(gpa, io, code);
}

test "explicit POSIX host captures stderr and nonzero status" {
    if (@import("builtin").os.tag != .linux and @import("builtin").os.tag != .macos) return error.SkipZigTest;
    const gpa = std.testing.allocator;
    var env = std.process.Environ.Map.init(gpa);
    defer env.deinit();
    var dir = std.testing.tmpDir(.{});
    defer dir.cleanup();
    var output = try run(gpa, std.testing.io, dir.dir, &env, .{ .command = "printf out; printf err >&2; exit 7" });
    defer output.deinit(gpa);
    try std.testing.expectEqual(.failed, output.result().outcome);
    try std.testing.expectEqual(7, output.exit_code.?);
    try std.testing.expectEqualStrings("out\n[stderr]\nerr", output.text);
}

test "output previews retain trailing diagnostics and stop capture at deadline" {
    if (@import("builtin").os.tag != .linux and @import("builtin").os.tag != .macos) return error.SkipZigTest;
    const gpa = std.testing.allocator;
    var env = std.process.Environ.Map.init(gpa);
    defer env.deinit();
    var dir = std.testing.tmpDir(.{});
    defer dir.cleanup();
    var output = try run(gpa, std.testing.io, dir.dir, &env, .{ .command = "printf '%1100000sEND' x" });
    defer output.deinit(gpa);
    try std.testing.expect(output.truncated);
    try std.testing.expect(std.mem.endsWith(u8, output.text, "END"));
    try std.testing.expect(output.text.len < 52000);
    try std.testing.expectEqual(1100003, output.total_bytes);
    const raw = try dir.dir.readFileAlloc(std.testing.io, output.path.?, gpa, .limited(1200000));
    defer gpa.free(raw);
    try std.testing.expectEqual(1100003, raw.len);
    try std.testing.expect(std.mem.endsWith(u8, raw, "xEND"));
    try std.testing.expectError(error.Timeout, run(gpa, std.testing.io, dir.dir, &env, .{ .command = "exec /bin/sleep 2", .timeoutMs = 50 }));
}

test "deadline survives closed pipes and a denied launcher never falls back" {
    if (@import("builtin").os.tag != .linux and @import("builtin").os.tag != .macos) return error.SkipZigTest;
    const gpa = std.testing.allocator;
    var env = std.process.Environ.Map.init(gpa);
    defer env.deinit();
    var dir = std.testing.tmpDir(.{});
    defer dir.cleanup();
    const io = std.testing.io;
    try std.testing.expectError(error.Timeout, run(gpa, io, dir.dir, &env, .{ .command = "exec >/dev/null 2>&1; exec /bin/sleep 2", .timeoutMs = 60 }));
    const args = core.Shell{ .command = "echo forbidden > marker" };
    try std.testing.expectError(error.PolicyDenied, runWithPolicy(gpa, io, dir.dir, &env, args, .deny));
    try std.testing.expectError(error.FileNotFound, runWithPolicy(gpa, io, dir.dir, &env, args, .{ .launcher = &.{"/nonexistent/octoii-isolator"} }));
    var refused = try runWithPolicy(gpa, io, dir.dir, &env, args, .{ .launcher = &.{ "/bin/sh", "-c", "exit 73" } });
    defer refused.deinit(gpa);
    try std.testing.expectEqual(73, refused.exit_code.?);
    try std.testing.expectError(error.FileNotFound, dir.dir.access(io, "marker", .{}));
}

test "future cancellation stops descendants before they can write" {
    if (@import("builtin").os.tag != .linux and @import("builtin").os.tag != .macos) return error.SkipZigTest;
    const io = std.testing.io;
    const gpa = std.testing.allocator;
    var env = std.process.Environ.Map.init(gpa);
    defer env.deinit();
    var dir = std.testing.tmpDir(.{});
    defer dir.cleanup();
    const args = core.Shell{ .command = "(echo ready > ready; /bin/sleep 0.4; echo late > late) & wait", .timeoutMs = 3000 };
    var future = try io.concurrent(run, .{ gpa, io, dir.dir, &env, args });
    defer if (future.cancel(io)) |value| {
        var out = value;
        out.deinit(gpa);
    } else |_| {};
    for (0..200) |_| {
        dir.dir.access(io, "ready", .{}) catch {
            try io.sleep(.fromMilliseconds(5), .awake);
            continue;
        };
        break;
    } else return error.ChildDidNotStart;
    try std.testing.expectError(error.Canceled, future.cancel(io));
    try io.sleep(.fromMilliseconds(500), .awake);
    try std.testing.expectError(error.FileNotFound, dir.dir.access(io, "late", .{}));
}

test "log bytes are readable before exit and incomplete logs never claim completeness" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var dir = t.tmpDir(.{});
    defer dir.cleanup();
    var capture = try output_log.Capture.init(t.allocator, t.io, dir.dir, 6);
    defer capture.deinit(t.allocator, t.io);
    try capture.push(t.io, "first", false);
    const first = try dir.dir.readFileAlloc(t.io, capture.path.?, t.allocator, .limited(10));
    defer t.allocator.free(first);
    try t.expectEqualStrings("first", first);
    try capture.push(t.io, "\nsecond\n", true);
    var out = try capture.finish(t.allocator, t.io, 9);
    defer out.deinit(t.allocator);
    try t.expectEqual(error.OutputFileLimit, out.save_error.?);
    try t.expectEqual(9, out.exit_code.?);
    try t.expectEqual(2, out.total_lines);
    try t.expect(out.result().output_path == null);
    try t.expect(std.mem.indexOf(u8, out.text, "unavailable") != null);
    try t.expect(std.mem.endsWith(u8, out.text, "second\n"));
}

test "shell tail preserves UTF-8 across chunks, blank lines and a partial last line" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var dir = t.tmpDir(.{});
    defer dir.cleanup();
    var capture = try output_log.Capture.init(t.allocator, t.io, dir.dir, 100000);
    defer capture.deinit(t.allocator, t.io);
    const word = "测";
    const long = try t.allocator.alloc(u8, 60000);
    defer t.allocator.free(long);
    for (0..20000) |i| @memcpy(long[3 * i ..][0..3], word);
    try capture.push(t.io, long[0..51201], false);
    try capture.push(t.io, long[51201..], false);
    var out = try capture.finish(t.allocator, t.io, 0);
    defer out.deinit(t.allocator);
    try t.expect(out.truncated and out.result().output_path != null);
    try t.expect(std.unicode.utf8ValidateSlice(out.text));
    try t.expect(std.mem.endsWith(u8, out.text, word));
    try t.expectEqual(1, out.total_lines);
    var lines = try output_log.Capture.init(t.allocator, t.io, dir.dir, 100000);
    defer lines.deinit(t.allocator, t.io);
    try lines.push(t.io, "skip\n" ++ @as([1999]u8, @splat(10)) ++ "END", false);
    var tail = try lines.finish(t.allocator, t.io, 0);
    defer tail.deinit(t.allocator);
    try t.expectEqual(2001, tail.total_lines);
    try t.expect(std.mem.startsWith(u8, tail.text, "[Lines 2-2001 of 2001"));
    try t.expect(std.mem.endsWith(u8, tail.text, "END"));
}

test "non-text output stays intact in the saved file" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var dir = t.tmpDir(.{});
    defer dir.cleanup();
    var capture = try output_log.Capture.init(t.allocator, t.io, dir.dir, 100000);
    defer capture.deinit(t.allocator, t.io);
    try capture.push(t.io, "bin\x00\xff", false);
    var output = try capture.finish(t.allocator, t.io, 0);
    defer output.deinit(t.allocator);
    try t.expect(std.mem.indexOf(u8, output.text, "Binary") != null);
    const bytes = try dir.dir.readFileAlloc(t.io, output.result().output_path.?, t.allocator, .limited(10));
    defer t.allocator.free(bytes);
    try t.expectEqualSlices(u8, "bin\x00\xff", bytes);
}

test "streaming tail keeps a full line exactly on the byte boundary" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var dir = t.tmpDir(.{});
    defer dir.cleanup();
    var capture = try output_log.Capture.init(t.allocator, t.io, dir.dir, 100000);
    defer capture.deinit(t.allocator, t.io);
    try capture.push(t.io, "discard\n", false);
    const data = try t.allocator.alloc(u8, output_log.max_bytes);
    defer t.allocator.free(data);
    @memset(data, 'x');
    data[1] = '\n';
    try capture.push(t.io, data, false);
    var out = try capture.finish(t.allocator, t.io, 0);
    defer out.deinit(t.allocator);
    try t.expect(std.mem.startsWith(u8, out.text, "[Lines 2-3 of 3"));
    try t.expect(std.mem.endsWith(u8, out.text, data));
}
