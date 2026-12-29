//! A separate executor owns the pipes and files. Its consumer only has the
//! target filesystem, a bounded preview and a best-effort progress sink.
const std = @import("std");
const t = std.testing;
const Io = std.Io;
const A = std.mem.Allocator;
const Text = []const u8;
const env = @import("../env.zig");
const shell = @import("../env/shell.zig");
const NativeShell = @import("../native/shell.zig").NativeShell;
const MemoryFS = @import("../env/memory.zig").MemoryFS;
const tools = @import("../tools.zig");

const Remote = struct {
    executor: NativeShell,
    directory: Text,
    fs: MemoryFS = .{ .gpa = t.allocator },
    path: Text = "",
    last: ?shell.ExecResult = null,

    fn exec(ctx: *anyopaque, io: Io, a: A, cmd: shell.Command, options: shell.ExecOptions, progress: ?shell.Progress) !shell.ExecResult {
        const self: *Remote = @ptrCast(@alignCast(ctx));
        try t.expectEqualStrings("/target", options.cwd);
        try t.expectEqualStrings("build", cmd.shell);
        if (self.last) |value| return value;
        var result = try self.executor.interface().exec(io, a, .{ .shell =
            \\printf 'begin\n'; /bin/sleep 0.15; /usr/bin/yes abc | /usr/bin/head -n 60000; printf 'last\n'
        }, .{ .cwd = self.directory, .max_output_lines = 2, .timeout_ms = 4000 }, progress);
        try t.expectEqual(.exited, result.termination);
        const local = result.full_output_path.?;
        self.path = try std.mem.concat(a, u8, &.{ "/target/", std.fs.path.basename(local) });
        const raw = try Io.Dir.cwd().readFileAlloc(io, local, a, .limited(300000));
        try t.expectEqual(240011, raw.len);
        const view = self.fs.interface("remote");
        try view.write.?(view.context, io, self.path, raw);
        result.full_output_path = self.path;
        self.last = result;
        return result;
    }

    fn denied(_: *anyopaque, _: Io, _: A, _: Text) !env.FileReader {
        return error.AccessDenied;
    }
};

const Slow = struct {
    seen: bool = false,
    stalled: bool = false,
    gate: Io.Event = .unset,

    fn emit(ctx: *anyopaque, _: Text) void {
        const self: *Slow = @ptrCast(@alignCast(ctx));
        self.seen = true;
        self.gate.waitTimeout(t.io, .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(6) } }) catch |err| {
            if (err != error.Canceled) self.stalled = true;
        };
    }
};

fn invoke(a: A, e: env.ExecutionEnv, name: Text, args: anytype, sink: ?shell.Progress) !tools.ToolResult {
    const raw = try std.json.Stringify.valueAlloc(a, args, .{});
    return tools.executeWithProgress(e, t.io, a, .{
        .name = name,
        .ticket = .{ .id = @fromBackingInt(9) },
        .arguments = try std.json.parseFromSliceLeaky(std.json.Value, a, raw, .{}),
    }, 9, sink);
}

test "a stalled progress receiver cannot block remote capture or expose unavailable files" {
    const os = @import("builtin").os.tag;
    if (os != .linux and os != .macos) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const base = std.process.Environ.Map.init(a);
    var remote = Remote{
        .executor = try NativeShell.init(t.io, &base, tmp.dir, "remote", "/bin/sh"),
        .directory = try tmp.dir.realPathFileAlloc(t.io, ".", a),
    };
    defer remote.fs.deinit();
    const e = env.ExecutionEnv{
        .fs = remote.fs.interface("remote"),
        .shell = .{ .name = "sh", .binding = "remote", .context = &remote, .exec_fn = Remote.exec },
        .cwd = "/target",
    };
    var slow: Slow = .{};
    const ok = try invoke(a, e, "shell", .{ .command = "build" }, .{ .context = &slow, .emit = Slow.emit });
    try t.expect(slow.seen and !slow.stalled);
    try t.expectEqual(.completed, ok.status);
    const value = ok.structured_output.?.object;
    try t.expectEqualStrings("abc\nlast\n", value.get("output").?.string);
    try t.expect(value.get("truncated").?.bool);
    try t.expect(std.mem.find(u8, ok.output[0].text.text, "lines 60001-60002") != null);
    try t.expectEqualStrings(remote.path, value.get("fullOutputPath").?.string);
    try t.expectEqualStrings(remote.path, ok.details.?.object.get("fullOutputPath").?.string);
    try t.expect(std.mem.find(u8, ok.output[0].text.text, remote.directory) == null);
    const first = try invoke(a, e, "read", .{ .path = remote.path, .limit = 1 }, null);
    try t.expectEqualStrings("begin\n", first.structured_output.?.object.get("text").?.string);
    const last = try invoke(a, e, "grep", .{ .path = remote.path, .pattern = "^last$" }, null);
    const hits = last.structured_output.?.object.get("matches").?.array.items;
    try t.expectEqual(1, hits.len);
    try t.expectEqual(60002, hits[0].object.get("line").?.integer);

    const Fault = enum { missing, unreadable, short, changed, failed_save };
    const good = remote.last.?;
    for (std.enums.values(Fault)) |fault| {
        remote.last = good;
        errdefer std.debug.print("remote file case {t}\n", .{fault});
        var view = e;
        switch (fault) {
            .missing => remote.last.?.full_output_path = "/target/missing",
            .unreadable => view.fs.open_file = Remote.denied,
            .short => remote.last.?.total_bytes += 1,
            .changed => {
                const changed = try a.dupe(u8, remote.fs.files.get(remote.path).?);
                changed[changed.len - 2] = 'X';
                try e.fs.write.?(e.fs.context, t.io, remote.path, changed);
            },
            .failed_save => remote.last.?.output_error = "DiskQuota",
        }
        const failed = try invoke(a, view, "shell", .{ .command = "build" }, null);
        try t.expectEqual(.completed, failed.status);
        const data = failed.structured_output.?.object;
        try t.expectEqual(0, data.get("exitCode").?.integer);
        try t.expectEqualStrings("abc\nlast\n", data.get("output").?.string);
        try t.expect(!data.contains("fullOutputPath"));
        try t.expect(!failed.details.?.object.contains("fullOutputPath"));
        try t.expect(!failed.details.?.object.contains("blob"));
        try t.expect(std.mem.find(u8, failed.output[0].text.text, "/target/") == null);
        try t.expectEqualStrings("output_unavailable", failed.diagnostics[0].code.?);
    }
}
