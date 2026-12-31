//! Host-only MCP state. Neither workspace replies nor log payloads are
//! appended to tool output, conversation history or script continuations.
const std = @import("std");
const tools = @import("octoii_core").tools;
const A = std.mem.Allocator;
const V = std.json.Value;
const Text = []const u8;
const Io = std.Io;

pub fn rootUri(a: A, path: Text) !Text {
    if (path.len == 0 or path.len > 4096 or path[0] != '/' or std.mem.findScalar(u8, path, 0) != null) return error.InvalidMcpRoot;
    var out = Io.Writer.Allocating.init(a);
    defer out.deinit();
    try out.writer.writeAll("file://");
    const component: std.Uri.Component = .{ .raw = path };
    try component.formatPath(&out.writer);
    return out.toOwnedSlice();
}

pub fn validRootParams(params: ?V) bool {
    const v = params orelse return true;
    if (v != .object) return false;
    if (v.object.count() == 0) return true;
    const meta = v.object.get("_meta") orelse return false;
    return v.object.count() == 1 and meta == .object;
}

pub fn roots(a: A, uri: Text) !V {
    var item: V = .{ .object = .empty };
    try item.object.put(a, "uri", .{ .string = uri });
    var list: V = .{ .array = std.json.Array.init(a) };
    try list.array.append(item);
    var result: V = .{ .object = .empty };
    try result.object.put(a, "roots", list);
    return result;
}

pub const Level = enum(u8) { debug, info, notice, warning, @"error", critical, alert, emergency };

pub const Message = struct {
    server: Text,
    level: Level,
    logger: ?Text,
    data: V,
};

/// Callbacks run on transport workers and can overlap. All fields are
/// borrowed for the duration of emit. Treat data and logger as untrusted.
pub const Sink = struct {
    context: *anyopaque,
    emit: *const fn (*anyopaque, Io, Message) void,
};

pub const Summary = struct {
    count: u64 = 0,
    highest: Level = .debug,
    dropped: u64 = 0,
};

pub const Logs = struct {
    mutex: Io.Mutex = .init,
    stats: Summary = .{},
    second: i64 = 0,
    delivered: usize = 0,

    pub fn summary(self: *Logs, io: Io) Summary {
        self.mutex.lockUncancelable(io);
        defer self.mutex.unlock(io);
        return self.stats;
    }

    fn admit(self: *Logs, io: Io, level: Level, second: i64) bool {
        self.mutex.lockUncancelable(io);
        defer self.mutex.unlock(io);
        self.stats.count +|= 1;
        if (@backingInt(level) > @backingInt(self.stats.highest)) self.stats.highest = level;
        if (second != self.second) {
            self.second = second;
            self.delivered = 0;
        }
        if (self.delivered >= 32) {
            self.stats.dropped +|= 1;
            return false;
        }
        self.delivered += 1;
        return true;
    }

    pub fn receive(self: *Logs, io: Io, server: Text, min: Level, sink: ?Sink, params: V) void {
        if (params != .object) return;
        const raw = params.object.get("level") orelse return;
        if (raw != .string) return;
        const level = std.meta.stringToEnum(Level, raw.string) orelse return;
        if (@backingInt(level) < @backingInt(min)) return;
        const logger = params.object.get("logger");
        if (logger) |name| if (name != .string or name.string.len > 256) return;
        const data = params.object.get("data") orelse return;
        if (params.object.get("_meta")) |meta| {
            if (meta != .object or meta.object.contains("io.modelcontextprotocol/subscriptionId")) return;
        }
        if ((tools.jsonSize(data) catch return) > 16384) return;
        if (!self.admit(io, level, Io.Clock.awake.now(io).toSeconds())) return;
        if (sink) |target| target.emit(target.context, io, .{
            .server = server,
            .level = level,
            .logger = if (logger) |name| name.string else null,
            .data = data,
        });
    }
};

test "a root is one absolute file URI, with URI delimiters escaped" {
    const t = std.testing;
    const uri = try rootUri(t.allocator, "/src/a b#c?d%/项目");
    defer t.allocator.free(uri);
    try t.expectEqualStrings("file:///src/a%20b%23c%3Fd%25/%E9%A1%B9%E7%9B%AE", uri);
    try t.expectError(error.InvalidMcpRoot, rootUri(t.allocator, "relative"));
    try t.expectError(error.InvalidMcpRoot, rootUri(t.allocator, "/a\x00b"));
}

test "log thresholds, per-server rate limit and bounded payloads" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var logs: Logs = .{};
    for (0..32) |_| try t.expect(logs.admit(t.io, .notice, 1));
    try t.expect(!logs.admit(t.io, .alert, 1));
    try t.expect(logs.admit(t.io, .debug, 2));
    var row = try std.json.parseFromSliceLeaky(V, a,
        \\{"level":"warning","logger":"test","data":{"a":1}}
    , .{});
    const Receiver = struct {
        fn emit(ctx: *anyopaque, _: Io, message: Message) void {
            const count: *u32 = @ptrCast(@alignCast(ctx));
            if (message.level == .warning and std.mem.eql(u8, message.server, "fixture") and std.mem.eql(u8, message.logger.?, "test") and message.data.object.get("a").?.integer == 1) count.* += 1;
        }
    };
    var count: u32 = 0;
    const sink: Sink = .{ .context = &count, .emit = Receiver.emit };
    logs.receive(t.io, "fixture", .critical, sink, row);
    logs.receive(t.io, "fixture", .warning, sink, row);
    try row.object.put(a, "data", .{ .string = &@as([16385]u8, @splat('x')) });
    logs.receive(t.io, "fixture", .warning, sink, row);
    const summary_ = logs.summary(t.io);
    try t.expectEqual(1, count);
    try t.expectEqual(35, summary_.count);
    try t.expectEqual(1, summary_.dropped);
    try t.expectEqual(.alert, summary_.highest);
}
