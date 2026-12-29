//! Independent host checks for short reads, shared views and cancellation.
const std = @import("std");
const oct = @import("octoii");
const t = std.testing;
const Io = std.Io;
const A = std.mem.Allocator;
const Text = []const u8;
const timeout: Io.Timeout = .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(5) } };

const Trace = struct {
    opened: usize = 0,
    closed: usize = 0,
    calls: usize = 0,
    blocked: Io.Event = .unset,
    release: Io.Event = .unset,

    fn progress(self: *Trace, io: Io) !void {
        self.calls += 1;
        if (self.calls != 2) return;
        self.blocked.set(io);
        // A remote reader may finish a partial transfer before returning
        // cancellation to the caller. It must not receive another request.
        self.release.waitTimeout(io, timeout) catch |err| switch (err) {
            error.Canceled => io.recancel(),
            else => return err,
        };
    }

    fn check(self: *const Trace, expected: usize) !void {
        try t.expectEqual(1, self.opened);
        try t.expectEqual(1, self.closed);
        try t.expectEqual(expected, self.calls);
    }
};

const Host = struct {
    fs: oct.MemoryFS = .{ .gpa = t.allocator },
    file: Trace = .{},
    dir: Trace = .{},

    fn view(self: *Host, cwd: Text) oct.ExecutionEnv {
        var fs = self.fs.interface("shared");
        fs.open_file = openFile;
        fs.open_dir = openDir;
        return .{ .fs = fs, .cwd = cwd };
    }
    fn owner(ctx: *anyopaque) *Host {
        const mem: *oct.MemoryFS = @ptrCast(@alignCast(ctx));
        return @fieldParentPtr("fs", mem);
    }

    const File = struct {
        reader: oct.FileReader,
        trace: *Trace,

        fn read(ctx: *anyopaque, io: Io, offset: u64, buf: []u8) !usize {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            const n = try self.reader.read_fn(self.reader.context, io, offset, buf[0..1]);
            try self.trace.progress(io);
            return n;
        }
        fn close(ctx: *anyopaque, io: Io) void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            self.trace.closed += 1;
            self.reader.close(io);
        }
    };
    fn openFile(ctx: *anyopaque, io: Io, a: A, path: Text) !oct.FileReader {
        const self = owner(ctx);
        const file = try a.create(File);
        file.* = .{ .reader = try self.fs.interface("shared").openFile(io, a, path), .trace = &self.file };
        self.file.opened += 1;
        return .{ .context = file, .read_fn = File.read, .close_fn = File.close };
    }

    const Dir = struct {
        reader: oct.DirReader,
        trace: *Trace,

        fn next(ctx: *anyopaque, io: Io) !?oct.DirEntry {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            const item = try self.reader.next(io);
            try self.trace.progress(io);
            return item;
        }
        fn close(ctx: *anyopaque, io: Io) void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            self.trace.closed += 1;
            self.reader.close(io);
        }
    };
    fn openDir(ctx: *anyopaque, io: Io, a: A, path: Text) !oct.DirReader {
        const self = owner(ctx);
        const dir = try a.create(Dir);
        dir.* = .{ .reader = try self.fs.interface("shared").openDir(io, a, path), .trace = &self.dir };
        self.dir.opened += 1;
        return .{ .context = dir, .next_fn = Dir.next, .close_fn = Dir.close };
    }

    fn write(self: *Host, path: Text, data: Text) !void {
        const fs = self.fs.interface("shared");
        try fs.write.?(fs.context, t.io, path, data);
    }
};

fn task(env: oct.ExecutionEnv, file: bool) !void {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const args = if (file)
        \\{"path":"data"}
    else
        \\{"pattern":"*"}
    ;
    const result = try oct.executeTool(env, t.io, a, .{
        .ticket = .{ .id = @fromBackingInt(1) },
        .name = if (file) "read" else "glob",
        .arguments = try std.json.parseFromSliceLeaky(std.json.Value, a, args, .{}),
    }, 1);
    try t.expectEqual(.completed, result.status);
    if (file) {
        try t.expectEqualStrings("abc", result.output[0].text.text);
    } else {
        const paths = result.structured_output.?.object.get("paths").?.array.items;
        try t.expectEqual(2, paths.len);
        try t.expectEqualStrings("/list/a", paths[0].string);
        try t.expectEqualStrings("/list/b", paths[1].string);
    }
}

test "cancel one reader and destroy its Thread while a sibling uses the same filesystem" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    for ([_]bool{ true, false }) |cancel_file| for ([_]bool{ true, false }) |at_eof| {
        var host: Host = .{};
        defer host.fs.deinit();
        try host.write("/read/data", if (at_eof and cancel_file) "a" else "abc");
        try host.write("/list/a", "");
        if (!at_eof or cancel_file) try host.write("/list/b", "");
        const model = try oct.ModelRef.parse("demo/one");
        var survivor = try oct.Thread.init(t.allocator, .{ .id = .init(1, 1), .model = model, .env = host.view(if (cancel_file) "/list" else "/read") });
        defer survivor.deinit();
        var other = try t.io.concurrent(task, .{ survivor.env.?, !cancel_file });
        defer other.cancel(t.io) catch {};
        {
            var stopped = try oct.Thread.init(t.allocator, .{ .id = .init(1, 2), .model = model, .env = host.view(if (cancel_file) "/read" else "/list") });
            defer stopped.deinit();
            var worker = try t.io.concurrent(task, .{ stopped.env.?, cancel_file });
            defer worker.cancel(t.io) catch {};
            try host.file.blocked.waitTimeout(t.io, timeout);
            try host.dir.blocked.waitTimeout(t.io, timeout);
            try t.expectError(error.Canceled, worker.cancel(t.io));
        }
        host.file.release.set(t.io);
        host.dir.release.set(t.io);
        try other.await(t.io);
        try host.file.check(if (cancel_file) 2 else 4);
        try host.dir.check(if (cancel_file) 3 else 2);
    };
}

test "cancelling skill metadata discovery closes both readers without publishing partial materials" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var host: Host = .{};
    defer host.fs.deinit();
    try host.write("/root/.octoii/skills/demo/SKILL.md", "---\nname: demo\ndescription: Read this.\n---");
    host.dir.release.set(t.io);
    var th = try oct.Thread.init(t.allocator, .{ .id = .init(1, 1), .model = try oct.ModelRef.parse("demo/one"), .env = host.view("/root") });
    defer th.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const out = try th.step(.{ .prompt = .{ .timestamp = 1, .content = &.{.{ .text = .{ .text = "start" } }} } });
    var worker = try t.io.concurrent(oct.discover, .{ th.env.?, t.io, arena.allocator(), out[0].effect.discover, 2 });
    defer _ = worker.cancel(t.io) catch {};
    try host.file.blocked.waitTimeout(t.io, timeout);
    try t.expectError(error.Canceled, worker.cancel(t.io));
    try host.file.check(2);
    try host.dir.check(2);
    try t.expectEqual(0, th.history().len);
}
