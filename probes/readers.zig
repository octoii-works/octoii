//! Independent host checks for short reads, shared views and cancellation.
const std = @import("std");
const oct = @import("octoii_core");
const ext_pkg = @import("octoii_extensions");
const host_pkg = @import("octoii_host");
const mcp = @import("octoii_mcp");
const t = std.testing;
const Io = std.Io;
const A = std.mem.Allocator;
const Text = []const u8;
const timeout: Io.Timeout = .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(5) } };

const Trace = struct {
    chunk: usize = 1,
    opened: usize = 0,
    closed: usize = 0,
    calls: usize = 0,
    fail_at: ?usize = null,
    blocked: Io.Event = .unset,
    release: Io.Event = .unset,

    fn progress(self: *Trace, io: Io) !void {
        self.calls += 1;
        if (self.fail_at == self.calls) return error.InputOutput;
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

pub const Host = struct {
    fs: oct.MemoryFS = .{ .gpa = t.allocator },
    file: Trace = .{},
    dir: Trace = .{},

    pub fn view(self: *Host, cwd: Text) oct.ExecutionEnv {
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
            const n = try self.reader.read_fn(self.reader.context, io, offset, buf[0..@min(buf.len, self.trace.chunk)]);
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

    pub fn write(self: *Host, path: Text, data: Text) !void {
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
        var other = try t.io.concurrent(task, .{ survivor.caps.env.?, !cancel_file });
        defer other.cancel(t.io) catch {};
        {
            var stopped = try oct.Thread.init(t.allocator, .{ .id = .init(1, 2), .model = model, .env = host.view(if (cancel_file) "/read" else "/list") });
            defer stopped.deinit();
            var worker = try t.io.concurrent(task, .{ stopped.caps.env.?, cancel_file });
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
    // Default core discovery skips skill directories completely.
    const default_reply = try oct.discover(th.caps.env.?, t.io, arena.allocator(), out[0].effect.discover, 2);
    try t.expectEqual(0, default_reply.result.found.skills.len);
    try t.expectEqual(0, host.dir.opened);
    host.file = .{};
    var worker = try t.io.concurrent(ext_pkg.skills.discover, .{ th.caps.env.?, t.io, arena.allocator(), out[0].effect.discover, 2 });
    defer _ = worker.cancel(t.io) catch {};
    try host.file.blocked.waitTimeout(t.io, timeout);
    try t.expectError(error.Canceled, worker.cancel(t.io));
    try host.file.check(2);
    try host.dir.check(2);
    try t.expectEqual(0, th.history().len);
}

fn invoke(a: A, env: oct.ExecutionEnv, name: Text, args: anytype) !oct.ToolResult {
    const bytes = try std.json.Stringify.valueAlloc(a, args, .{});
    return oct.executeTool(env, t.io, a, .{
        .name = name,
        .ticket = .{ .id = @fromBackingInt(1) },
        .arguments = try std.json.parseFromSliceLeaky(std.json.Value, a, bytes, .{}),
    }, 1);
}

test "native file identity, symlink traversal and full replacement under missing parents" {
    if (@import("builtin").os.tag == .wasi or @import("builtin").os.tag == .windows) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const io = t.io;
    const root = try tmp.dir.realPathFileAlloc(io, ".", a);
    var native: host_pkg.NativeFS = .{};
    const fs = native.interface("native");
    var env: oct.ExecutionEnv = .{ .fs = fs, .cwd = root };
    try t.expectError(error.MissingHome, env.resolve(a, "~/x"));
    env.home = try env.resolve(a, "nested");
    try t.expectEqualStrings(try env.resolve(a, "nested/file"), try env.resolve(a, "~/file"));
    try t.expectEqualStrings(try std.fs.path.join(a, &.{ root, "$HOME" }), try env.resolve(a, "$HOME"));
    const path = "nested/deep/data";
    for ([_]Text{ "prior", "x" }) |bytes| {
        const result = try invoke(a, env, "write", .{ .path = path, .content = bytes });
        try t.expectEqual(.completed, result.status);
        try t.expectEqualStrings(bytes, try fs.readAll(io, a, try env.resolve(a, path), 32));
    }
    const file = try fs.openFile(io, a, try env.resolve(a, path));
    defer file.close(io);
    try tmp.dir.rename(path, tmp.dir, "saved", io);
    try tmp.dir.writeFile(io, .{ .sub_path = path, .data = "new" });
    var buffer: [8]u8 = undefined;
    try t.expectEqualStrings("x", buffer[0..try file.read(io, 0, &buffer)]);
    try t.expectEqual(0, try file.read(io, 3, &buffer));
    try t.expectError(error.Overflow, file.read(io, std.math.maxInt(u64), &buffer));
    try t.expectEqualStrings("new", try fs.readAll(io, a, try env.resolve(a, path), 32));
    try tmp.dir.symLink(io, path, "file", .{});
    try tmp.dir.symLink(io, "nested/deep", "dir", .{ .is_directory = true });
    try tmp.dir.symLink(io, "missing", "dangling", .{});
    const dir = try fs.openDir(io, a, root);
    defer dir.close(io);
    var links: usize = 0;
    while (try dir.next(io)) |entry| {
        if (entry.kind != .symlink) continue;
        try t.expectEqual(.symlink, (try fs.stat(fs.context, io, try env.resolve(a, entry.name))).kind);
        links += 1;
    }
    try t.expectEqual(3, links);
    try t.expectError(error.FileNotFound, fs.openFile(io, a, try env.resolve(a, "dangling")));
    try t.expectEqualStrings("new", try fs.readAll(io, a, try env.resolve(a, "file"), 32));
    const linked = try fs.openDir(io, a, try env.resolve(a, "dir"));
    defer linked.close(io);
    try t.expectEqualStrings("data", (try linked.next(io)).?.name);
    try tmp.dir.writeFile(io, .{ .sub_path = "nested/sibling", .data = "resolved" });
    try t.expectEqualStrings("resolved", try fs.readAll(io, a, try env.resolve(a, "dir/../sibling"), 32));
}

test "glob and grep paginate every matching path exactly once at the byte limit" {
    var memory: oct.MemoryFS = .{ .gpa = t.allocator };
    defer memory.deinit();
    const fs = memory.interface("pages");
    const env: oct.ExecutionEnv = .{ .fs = fs, .cwd = "/pages" };
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const prefix: [450]u8 = @splat('a');
    var line: [1053]u8 = undefined;
    for (0..350) |i| @memcpy(line[i * 3 ..][0..3], "界");
    @memcpy(line[1050..], "hit");
    var expected: [140]Text = undefined;
    for (&expected, 0..) |*path, i| {
        path.* = try std.fmt.allocPrint(a, "/pages/{s}{d:0>3}", .{ &prefix, i });
        try fs.write.?(fs.context, t.io, path.*, &line);
    }
    for ([_]Text{ "glob", "grep" }) |name| {
        const grep = std.mem.eql(u8, name, "grep");
        var index: usize = 0;
        var pages: usize = 0;
        while (true) {
            const result = try invoke(a, env, name, .{ .pattern = if (grep) "hit" else "*", .limit = 200, .offset = index });
            try t.expectEqual(.completed, result.status);
            const obj = result.structured_output.?.object;
            const items = obj.get(if (grep) "matches" else "paths").?.array.items;
            try t.expect(items.len > 0 and index + items.len <= expected.len);
            for (items) |item| {
                try t.expectEqualStrings(expected[index], if (grep) item.object.get("path").?.string else item.string);
                if (grep) {
                    const preview = item.object.get("text").?.string;
                    try t.expect(preview.len <= 512 and std.unicode.utf8ValidateSlice(preview));
                    try t.expect(item.object.get("truncated").?.bool);
                }
                index += 1;
            }
            pages += 1;
            const next = obj.get("nextOffset") orelse break;
            try t.expectEqual(@as(i64, @intCast(index)), next.integer);
        }
        try t.expectEqual(expected.len, index);
        try t.expect(pages > 1);
    }
}

// Emulate a case-insensitive remote backend even on case-sensitive hosts.
const AliasFS = struct {
    memory: oct.MemoryFS = .{ .gpa = t.allocator },
    entered: Io.Event = .unset,
    release: Io.Event = .unset,
    active: std.atomic.Value(u32) = .init(0),

    fn env(self: *AliasFS) oct.ExecutionEnv {
        var fs = self.memory.interface("shared");
        fs.write = write;
        fs.open_file = open;
        return .{ .fs = fs, .cwd = "/work" };
    }

    fn enter(ctx: *anyopaque) !*AliasFS {
        const memory: *oct.MemoryFS = @ptrCast(@alignCast(ctx));
        const self: *AliasFS = @fieldParentPtr("memory", memory);
        if (memory.mutex.tryLock()) {
            memory.mutex.unlock(t.io);
            return error.MissingWriteLock;
        }
        if (self.active.fetchAdd(1, .seq_cst) != 0) return error.ConcurrentMutation;
        return self;
    }

    fn open(ctx: *anyopaque, io: Io, a: A, path: Text) !oct.FileReader {
        const self = try enter(ctx);
        defer _ = self.active.fetchSub(1, .seq_cst);
        return self.memory.interface("shared").openFile(io, a, path);
    }

    fn write(ctx: *anyopaque, io: Io, path: Text, bytes: Text) !void {
        const self = try enter(ctx);
        defer _ = self.active.fetchSub(1, .seq_cst);
        if (std.mem.eql(u8, path, "/work/New")) {
            self.entered.set(io);
            try self.release.waitTimeout(io, timeout);
        }
        const fs = self.memory.interface("shared");
        try fs.write.?(ctx, io, if (std.ascii.eqlIgnoreCase(path, "/work/new")) "/work/new" else path, bytes);
    }

    fn invoke(self: *AliasFS, ready: ?*Io.Event, name: Text, json: Text) !void {
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        const args = try std.json.parseFromSliceLeaky(std.json.Value, a, json, .{});
        if (ready) |event| event.set(t.io);
        const result = try oct.executeTool(self.env(), t.io, a, .{ .ticket = .{ .id = @fromBackingInt(1) }, .name = name, .arguments = args }, 0);
        try t.expectEqual(.completed, result.status);
    }
};

test "case aliases and an edit on an existing path share one write lock" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var host: AliasFS = .{};
    defer host.memory.deinit();
    const fs = host.memory.interface("shared");
    try fs.write.?(fs.context, t.io, "/work/existing", "old");
    var first = try t.io.concurrent(AliasFS.invoke, .{
        &host, null, "write",
        \\{"path":"New","content":"first"}
    });
    defer first.cancel(t.io) catch {};
    try host.entered.waitTimeout(t.io, timeout);
    var ready: [2]Io.Event = @splat(.unset);
    var alias = try t.io.concurrent(AliasFS.invoke, .{
        &host, &ready[0], "write",
        \\{"path":"new","content":"second"}
    });
    defer alias.cancel(t.io) catch {};
    var edit = try t.io.concurrent(AliasFS.invoke, .{
        &host, &ready[1], "edit",
        \\{"path":"existing","edits":[{"old":"old","new":"updated"}]}
    });
    defer edit.cancel(t.io) catch {};
    for (&ready) |*event| try event.waitTimeout(t.io, timeout);
    try t.expectEqual(1, host.active.load(.seq_cst));
    host.release.set(t.io);
    try first.await(t.io);
    try alias.await(t.io);
    try edit.await(t.io);
    try t.expectEqual(2, host.memory.files.count());
    try t.expectEqualStrings("second", host.memory.files.get("/work/new").?);
    try t.expectEqualStrings("updated", host.memory.files.get("/work/existing").?);
}

const first_prompt: oct.Input = .{ .prompt = .{ .timestamp = 1, .content = &.{.{ .text = .{ .text = "begin" } }} } };

test "missing home, empty working directory and a host without an execution environment" {
    var host: Host = .{};
    defer host.fs.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    for ([_]?oct.ExecutionEnv{ null, host.view("/") }) |env| {
        var th = try oct.Thread.init(t.allocator, .{ .id = .init(1, 1), .model = try oct.ModelRef.parse("demo/one"), .env = env });
        defer th.deinit();
        var out = try th.step(first_prompt);
        if (env) |e| {
            const query = out[0].effect.discover;
            try t.expect(query.query == .initial);
            const reply = try oct.discover(e, t.io, arena.allocator(), query, 2);
            const found = reply.result.found;
            try t.expectEqual(0, found.diagnostics.len);
            try t.expectEqual(0, found.skills.len);
            try t.expectEqual(1, found.instructions.len);
            try t.expectEqualStrings("/AGENTS.md", found.instructions[0].path);
            try t.expectEqual(null, found.instructions[0].content);
            out = try th.step(.{ .discovered = reply });
        }
        for (out) |row| if (row == .effect) try t.expect(row.effect == .model);
        try t.expectEqual(.conversation, out[out.len - 1].effect.model.purpose);
    }
}

test "cancelling skill discovery releases readers and keeps the previously installed index" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var host: Host = .{};
    defer host.fs.deinit();
    const path = "/root/.octoii/skills/demo/SKILL.md";
    try host.write(path, "---\nname: demo\ndescription: Original skill\n---\n");
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const env: oct.ExecutionEnv = .{ .fs = host.fs.interface("shared"), .cwd = "/root" };
    var th = try oct.Thread.init(t.allocator, .{ .id = .init(1, 1), .model = try oct.ModelRef.parse("demo/one"), .env = env });
    defer th.deinit();
    const initial = (try th.step(first_prompt))[0].effect.discover;
    const ready = try th.step(.{ .discovered = try ext_pkg.skills.discover(env, t.io, a, initial, 2) });
    const model = ready[ready.len - 1].effect.model;
    try t.expect(std.mem.find(u8, model.instructions, "Original skill") != null);
    _ = try th.step(.{ .model_event = .{ .ticket = model.ticket, .timestamp = 3, .data = .{ .finished = .{
        .content = &.{.{ .text = .{ .text = "done" } }},
    } } } });
    try host.write(path, "---\nname: demo\ndescription: Replacement skill\n---\n");
    host.dir.release.set(t.io);
    const next = host.view("/root");
    const query: oct.DiscoverRequest = .{ .ticket = .{ .id = @fromBackingInt(99) }, .binding = th.caps.catalog.binding.?, .query = .initial };
    var worker = try t.io.concurrent(ext_pkg.skills.discover, .{ next, t.io, a, query, 4 });
    defer _ = worker.cancel(t.io) catch {};
    try host.file.blocked.waitTimeout(t.io, timeout);
    try t.expectError(error.Canceled, worker.cancel(t.io));
    try host.file.check(2);
    try host.dir.check(2);
    const out = try th.step(.{ .prompt = .{ .timestamp = 5, .content = &.{.{ .text = .{ .text = "again" } }} } });
    const continued = out[out.len - 1].effect.model;
    try t.expect(std.mem.find(u8, continued.instructions, "Original skill") != null);
    try t.expect(std.mem.find(u8, continued.instructions, "Replacement skill") == null);
}

test "search hits do not discover scopes and paths only refresh content versions" {
    var host: Host = .{};
    defer host.fs.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const env: oct.ExecutionEnv = .{ .fs = host.fs.interface("shared"), .cwd = "/root" };
    try host.write("/root/.octoii/skills/demo/SKILL.md", "---\nname: demo\ndescription: Known skill\n---\n");
    for (0..96) |i| {
        try host.write(try std.fmt.allocPrint(a, "/root/d{d}/data.txt", .{i}), "needle");
        try host.write(try std.fmt.allocPrint(a, "/root/d{d}/AGENTS.md", .{i}), "Rule A");
    }
    var th = try oct.Thread.init(t.allocator, .{ .id = .init(1, 1), .model = try oct.ModelRef.parse("demo/one"), .env = env });
    defer th.deinit();
    const initial = (try th.step(first_prompt))[0].effect.discover;
    const ready = try th.step(.{ .discovered = try ext_pkg.skills.discover(env, t.io, a, initial, 2) });
    var req = ready[ready.len - 1].effect.model;
    for ([_]Text{ "grep", "glob" }, 0..) |name, i| {
        const args = try std.json.Stringify.valueAlloc(a, .{ .pattern = if (i == 0) "needle" else "**/*.txt", .limit = 100 }, .{});
        const part: oct.AssistantContent = .{ .tool_call = .{
            .id = try oct.CallId.parse("101"),
            .name = name,
            .arguments = try std.json.parseFromSliceLeaky(std.json.Value, a, args, .{}),
        } };
        const run = try th.step(.{ .model_event = .{ .ticket = req.ticket, .timestamp = 3 + i * 2, .data = .{ .finished = .{ .content = &.{part} } } } });
        const result = try oct.executeTool(env, t.io, a, run[run.len - 1].effect.tool, 4 + i * 2);
        try t.expectEqual(.completed, result.status);
        try t.expectEqual(96, result.structured_output.?.object.get(if (i == 0) "matches" else "paths").?.array.items.len);
        const next = try th.step(.{ .tool_result = result });
        for (next) |row| if (row == .effect) try t.expect(row.effect != .discover);
        req = next[next.len - 1].effect.model;
        try t.expect(std.mem.find(u8, req.instructions, "Rule A") == null);
        try t.expect(std.mem.find(u8, req.instructions, "Known skill") != null);
    }
    host.file.release.set(t.io);
    host.dir.release.set(t.io);
    var versions: [2][32]u8 = undefined;
    for ([_]Text{ "Rule A", "Rule B" }, &versions) |body, *version| {
        try host.write("/root/d0/AGENTS.md", body);
        const response = try oct.discover(host.view("/root"), t.io, a, .{
            .binding = "shared",
            .ticket = .{ .id = @fromBackingInt(2) },
            .query = .{ .paths = &.{"d0/data.txt"} },
        }, 8);
        const found = response.result.found;
        try t.expectEqual(0, found.skills.len);
        try t.expectEqual(0, host.dir.opened);
        const rule = found.instructions[found.instructions.len - 1];
        try t.expectEqualStrings(body, rule.content.?);
        version.* = rule.version().?;
    }
    try t.expect(!std.mem.eql(u8, &versions[0], &versions[1]));
}

test "oversized lines advance once and a final omission has no continuation" {
    var memory = oct.MemoryFS{ .gpa = t.allocator };
    defer memory.deinit();
    const env: oct.ExecutionEnv = .{ .fs = memory.interface("pages"), .cwd = "/root" };
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const line = try a.alloc(u8, 64 * 1024);
    @memset(line, 'x');
    for ([_]Text{ "", "\n", "\r\n", "\nnext\n" }) |ending| {
        const bytes = try std.mem.concat(a, u8, &.{ "kept\n", line, ending });
        try env.fs.write.?(env.fs.context, t.io, "/root/page", bytes);
        const first = try invoke(a, env, "read", .{ .path = "page" });
        try t.expectEqual(.completed, first.status);
        try t.expectEqual(0, first.diagnostics.len);
        const page = first.structured_output.?.object;
        try t.expectEqualStrings("kept\n", page.get("text").?.string);
        try t.expectEqual(2, page.get("nextOffset").?.integer);
        const second = try invoke(a, env, "read", .{ .path = "page", .offset = 2 });
        try t.expectEqual(.completed, second.status);
        try t.expectEqual(1, second.diagnostics.len);
        const more = std.mem.endsWith(u8, ending, "next\n");
        const size = line.len + (if (more) @as(usize, 1) else ending.len);
        try t.expectEqualStrings(try std.fmt.allocPrint(a, "Line 2 omitted ({d} bytes).", .{size}), second.diagnostics[0].message);
        const omitted = second.structured_output.?.object;
        try t.expectEqualStrings("", omitted.get("text").?.string);
        try t.expectEqual(more, omitted.contains("nextOffset"));
        try t.expectEqual(more, std.mem.find(u8, second.output[0].text.text, "nextOffset") != null);
        if (more) {
            try t.expectEqual(3, omitted.get("nextOffset").?.integer);
            const third = try invoke(a, env, "read", .{ .path = "page", .offset = 3 });
            try t.expectEqualStrings("next\n", third.output[0].text.text);
            try t.expect(!third.structured_output.?.object.contains("nextOffset"));
        }
    }
}

test "joined paths account for the inserted separator in the target byte limit" {
    var memory = oct.MemoryFS{ .gpa = t.allocator };
    defer memory.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const leaf: [4096]u8 = @splat('x');
    for ([_]Text{ "/root", "/root/", "C:\\root", "C:\\root\\", "\\\\host\\share" }) |base| {
        var fs = memory.interface("target");
        if (base[0] != '/') fs.path_style = .windows;
        const env: oct.ExecutionEnv = .{ .fs = fs, .cwd = base };
        const max = 4096 - base.len - @as(usize, @intFromBool(!std.mem.endsWith(u8, base, "/") and !std.mem.endsWith(u8, base, "\\")));
        try t.expectEqual(4096, (try env.resolve(a, leaf[0..max])).len);
        try t.expectError(error.InvalidPath, env.resolve(a, leaf[0 .. max + 1]));
    }
}

const Listing = struct {
    memory: oct.MemoryFS = .{ .gpa = t.allocator },
    count: usize,
    trace: Trace = .{},

    fn env(self: *Listing) oct.ExecutionEnv {
        var fs = self.memory.interface("generated");
        fs.open_dir = open;
        return .{ .fs = fs, .cwd = "/" };
    }

    fn open(ctx: *anyopaque, _: Io, a: A, path: Text) !oct.DirReader {
        const memory: *oct.MemoryFS = @ptrCast(@alignCast(ctx));
        const self: *Listing = @fieldParentPtr("memory", memory);
        if (!std.mem.eql(u8, path, "/")) return error.FileNotFound;
        const cursor = try a.create(Cursor);
        cursor.* = .{ .listing = self };
        self.trace.opened += 1;
        return .{ .context = cursor, .next_fn = Cursor.next, .close_fn = Cursor.close };
    }

    const Cursor = struct {
        listing: *Listing,
        index: usize = 0,
        buffer: [32]u8 = undefined,

        fn next(ctx: *anyopaque, io: Io) !?oct.DirEntry {
            const self: *Cursor = @ptrCast(@alignCast(ctx));
            try self.listing.trace.progress(io);
            @memset(&self.buffer, '!');
            if (self.index == self.listing.count) return null;
            self.index += 1;
            const name = try std.fmt.bufPrint(&self.buffer, "item-{d:0>5}", .{self.listing.count - self.index});
            return .{ .kind = .file, .name = name };
        }

        fn close(ctx: *anyopaque, _: Io) void {
            const self: *Cursor = @ptrCast(@alignCast(ctx));
            @memset(&self.buffer, '?');
            self.listing.trace.closed += 1;
        }
    };
};

test "empty and large listings paginate in sorted order despite a reused name buffer" {
    for ([_]usize{ 0, 1025 }) |count| {
        var listing: Listing = .{ .count = count };
        defer listing.memory.deinit();
        listing.trace.release.set(t.io);
        var offset: usize = 0;
        var pages: usize = 0;
        while (true) {
            var arena = std.heap.ArenaAllocator.init(t.allocator);
            defer arena.deinit();
            const result = try invoke(arena.allocator(), listing.env(), "glob", .{ .pattern = "*", .limit = 200, .offset = offset });
            try t.expectEqual(.completed, result.status);
            pages += 1;
            try t.expectEqual(pages, listing.trace.opened);
            try t.expectEqual(pages, listing.trace.closed);
            try t.expectEqual(pages * (count + 1), listing.trace.calls);
            const data = result.structured_output.?.object;
            const paths = data.get("paths").?.array.items;
            try t.expectEqual(@min(200, count - offset), paths.len);
            for (paths) |path| {
                var buf: [32]u8 = undefined;
                try t.expectEqualStrings(try std.fmt.bufPrint(&buf, "/item-{d:0>5}", .{offset}), path.string);
                offset += 1;
            }
            if (offset == count) {
                try t.expect(!data.contains("nextOffset"));
                break;
            }
            try t.expectEqual(@as(i64, @intCast(offset)), data.get("nextOffset").?.integer);
        }
    }
}

test "file and directory errors and early limits close each reader exactly once" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    for ([_]bool{ true, false }) |fail| {
        var host: Host = .{};
        defer host.fs.deinit();
        const body: [18000]u8 = @splat('x');
        try host.write("/root/data", "first\n" ++ body);
        host.file.release.set(t.io);
        var listing: Listing = .{ .count = 16390 };
        defer listing.memory.deinit();
        listing.trace.release.set(t.io);
        if (fail) {
            host.file.fail_at = 2;
            listing.trace.fail_at = 2;
        }
        const file = try invoke(a, host.view("/root"), "read", .{ .path = "data", .limit = 1 });
        if (fail) {
            try t.expectEqual(.failed, file.status);
            try t.expectEqualStrings("InputOutput", file.diagnostics[0].message);
        } else {
            try t.expectEqual(.completed, file.status);
            try t.expectEqualStrings("first\n", file.structured_output.?.object.get("text").?.string);
            try t.expectEqual(2, file.structured_output.?.object.get("nextOffset").?.integer);
        }
        try host.file.check(if (fail) 2 else 16384);
        const dir = try invoke(a, listing.env(), "glob", .{ .pattern = "absent" });
        try t.expectEqual(.failed, dir.status);
        try t.expectEqualStrings(if (fail) "InputOutput" else "SearchBudgetExceeded", dir.diagnostics[0].message);
        try t.expect(dir.structured_output == null);
        try listing.trace.check(if (fail) 2 else 16385);
    }
}

fn editAt(env: oct.ExecutionEnv, path: Text, old: Text, new: Text, ready: ?*Io.Event, done: ?*Io.Event) !void {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    if (ready) |event| event.set(t.io);
    const result = try invoke(arena.allocator(), env, "edit", .{ .path = path, .edits = &.{.{ .old = old, .new = new }} });
    try t.expectEqual(.completed, result.status);
    if (done) |event| event.set(t.io);
}

test "edits through cwd aliases serialize but an independent namespace can finish first" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var shared: Host = .{};
    defer shared.fs.deinit();
    var separate: Host = .{};
    defer separate.fs.deinit();
    try shared.write("/work/target", "left right");
    try shared.write("/work/sub/file", "local");
    try separate.write("/work/target", "left right");
    const first_env = shared.view("/work");
    const second_env = shared.view("/work/sub");
    var other_env = separate.view("/work");
    other_env.fs.id = "independent";
    separate.file.release.set(t.io);
    var first = try t.io.concurrent(editAt, .{ first_env, "target", "left", "first", null, null });
    defer first.cancel(t.io) catch {};
    try shared.file.blocked.waitTimeout(t.io, timeout);
    defer shared.file.release.set(t.io);
    try t.expect(!first_env.fs.mutex.tryLock());
    var ready: Io.Event = .unset;
    var finished: Io.Event = .unset;
    var alias = try t.io.concurrent(editAt, .{ second_env, "../target", "right", "second", &ready, &finished });
    defer alias.cancel(t.io) catch {};
    try ready.waitTimeout(t.io, timeout);
    var independent_done: Io.Event = .unset;
    var other = try t.io.concurrent(editAt, .{ other_env, "target", "left", "independent", null, &independent_done });
    defer other.cancel(t.io) catch {};
    try independent_done.waitTimeout(t.io, timeout);
    try other.await(t.io);
    try t.expect(!finished.isSet());
    try t.expectEqualStrings("independent right", separate.fs.files.get("/work/target").?);
    shared.file.release.set(t.io);
    try first.await(t.io);
    try alias.await(t.io);
    try t.expectEqualStrings("first second", shared.fs.files.get("/work/target").?);
    try t.expectEqual(2, shared.file.opened);
    try t.expectEqual(2, shared.file.closed);
}

test "releasing one Thread leaves its sibling's open reader, command and shared RPC intact" {
    const os = @import("builtin").os.tag;
    if (os != .linux and os != .macos) return error.SkipZigTest;
    const io = t.io;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const root = try tmp.dir.realPathFileAlloc(io, ".", a);
    const base = std.process.Environ.Map.init(a);
    var fs: host_pkg.NativeFS = .{};
    var shell = try host_pkg.NativeShell.init(io, &base, tmp.dir, "shared", "/bin/sh");
    var env = oct.ExecutionEnv{ .fs = fs.interface("shared"), .shell = shell.interface(), .cwd = root, .root = root };
    for ([_]Text{ "left", "right" }) |name| {
        try tmp.dir.createDir(io, name, .default_dir);
        try tmp.dir.writeFile(io, .{ .sub_path = try std.fs.path.join(a, &.{ name, "data" }), .data = name });
    }
    const script =
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}'
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":2,"result":{"resultType":"complete","tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}'
        \\read -r line || exit
        \\: > rpc
        \\while [ ! -f release ]; do /bin/sleep 0.02; done
        \\echo '{"jsonrpc":"2.0","id":3,"result":{"resultType":"complete","content":[{"type":"text","text":"delivered"}]}}'
        \\read -r line
    ;
    const config = try std.json.Stringify.valueAlloc(a, .{ .mcpServers = .{ .demo = .{
        .command = "/bin/sh",
        .args = &[_]Text{ "-c", script },
        .cwd = root,
    } } }, .{});
    var client = try mcp.Client.init(a, t.allocator, io, config);
    defer client.deinit();
    client.workspace_root = root;
    var shared = try mcp.Client.Shared.init(&client, io, &base);
    const model = try oct.ModelRef.parse("demo/one");
    env.cwd = try tmp.dir.realPathFileAlloc(io, "right", a);
    var survivor = try oct.Thread.init(t.allocator, .{ .id = .init(9, 1), .model = model, .env = env, .code_mode = true });
    defer survivor.deinit();
    var right = shared.bind(&survivor);
    defer right.deinit();
    try right.connect();
    const target = survivor.caps.env.?;
    const reader = try target.fs.openFile(io, a, try target.resolve(a, "data"));
    defer reader.close(io);
    const Job = struct {
        fn command(e: oct.ExecutionEnv) !void {
            var scratch = std.heap.ArenaAllocator.init(t.allocator);
            defer scratch.deinit();
            const result = try invoke(scratch.allocator(), e, "shell", .{
                .command = ": > running; while [ ! -f ../release ]; do /bin/sleep 0.02; done; /bin/cat data",
                .timeout = 5000,
            });
            try t.expectEqual(.completed, result.status);
            try t.expectEqualStrings("right", result.structured_output.?.object.get("output").?.string);
        }
        fn rpc(binding: *mcp.Client.Shared.Binding) anyerror!void {
            var scratch = std.heap.ArenaAllocator.init(t.allocator);
            defer scratch.deinit();
            const ext = binding.external();
            const result = try ext.call(ext.context, t.io, scratch.allocator(), .{
                .name = "demo.echo",
                .ticket = .{ .id = @fromBackingInt(1) },
                .arguments = .{ .object = .empty },
            }, 1);
            try t.expectEqual(.completed, result.status);
            try t.expectEqualStrings("delivered", result.output[0].text.text);
        }
    };
    var command = try io.concurrent(Job.command, .{target});
    defer command.cancel(io) catch {};
    var rpc: ?Io.Future(anyerror!void) = null;
    defer if (rpc) |*worker| worker.cancel(io) catch {};
    {
        env.cwd = try tmp.dir.realPathFileAlloc(io, "left", a);
        var retiring = try oct.Thread.init(t.allocator, .{ .id = .init(9, 2), .model = model, .env = env, .code_mode = true });
        defer retiring.deinit();
        var left = shared.bind(&retiring);
        defer left.deinit();
        try left.connect();
        const local = try invoke(a, retiring.caps.env.?, "read", .{ .path = "data" });
        try t.expectEqualStrings("left", local.output[0].text.text);
        rpc = try io.concurrent(Job.rpc, .{&right});
        for ([_]Text{ "right/running", "rpc" }) |marker| {
            for (0..200) |_| {
                if (tmp.dir.access(io, marker, .{})) |_| break else |err| switch (err) {
                    error.FileNotFound => try io.sleep(.fromMilliseconds(10), .awake),
                    else => return err,
                }
            } else return error.MissingWorker;
        }
    }
    try tmp.dir.writeFile(io, .{ .sub_path = "release", .data = "" });
    var buf: [8]u8 = undefined;
    try t.expectEqualStrings("right", buf[0..try reader.read(io, 0, &buf)]);
    try command.await(io);
    try rpc.?.await(io);
}
