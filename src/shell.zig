//! POSIX process-group host. Isolation is selected explicitly by the caller.
const std = @import("std");
const core = @import("thread.zig");
const Allocator = std.mem.Allocator;
const capture_limit = 1024 * 1024;
const preview_limit = 16 * 1024;

pub const Output = struct {
    text: []u8,
    exit_code: ?u8,
    truncated: bool,

    pub fn deinit(self: *Output, gpa: Allocator) void {
        gpa.free(self.text);
        self.* = undefined;
    }

    /// Borrowed until deinit. Thread.step copies the text.
    pub fn result(self: Output) core.Result {
        return .{
            .outcome = if (self.exit_code == 0) .ok else .failed,
            .exit_code = self.exit_code,
            .text = self.text,
            .truncated = self.truncated,
        };
    }
};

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
    var child = try std.process.spawn(io, .{
        .argv = argv,
        .cwd = .{ .dir = cwd },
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
        for (0..2) |index| if (reader.reader(index).bufferedLen() > capture_limit) return error.StreamTooLong;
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
    var buf: std.ArrayList(u8) = .empty;
    defer buf.deinit(gpa);
    var truncated = false;
    for ([_][]const u8{ reader.reader(0).buffered(), reader.reader(1).buffered() }, 0..) |stream, i| {
        if (stream.len == 0) continue;
        if (i == 1) try buf.appendSlice(gpa, "\n[stderr]\n");
        if (!std.unicode.utf8ValidateSlice(stream) or std.mem.findScalar(u8, stream, 0) != null) {
            truncated = true;
            try buf.appendSlice(gpa, "[binary output omitted]");
            continue;
        }
        if (stream.len > preview_limit) {
            truncated = true;
            var start = stream.len - preview_limit;
            while (stream[start] & 0xc0 == 0x80) start += 1;
            try buf.appendSlice(gpa, "[earlier output omitted]\n");
            try buf.appendSlice(gpa, stream[start..]);
        } else try buf.appendSlice(gpa, stream);
    }
    return .{
        .text = try buf.toOwnedSlice(gpa),
        .exit_code = code,
        .truncated = truncated,
    };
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
    var output = try run(gpa, std.testing.io, dir.dir, &env, .{ .command = "printf '%20000sEND' x" });
    defer output.deinit(gpa);
    try std.testing.expect(output.truncated);
    try std.testing.expect(std.mem.endsWith(u8, output.text, "END"));
    try std.testing.expect(output.text.len < 17000);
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
    var refused = try runWithPolicy(gpa, io, dir.dir, &env, args, .{ .launcher = &.{"/usr/bin/false"} });
    defer refused.deinit(gpa);
    try std.testing.expect(refused.exit_code.? != 0);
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
