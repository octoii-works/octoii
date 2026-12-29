//! Append only new script evidence. The parent frame owns the committed byte boundary.
const std = @import("std");
const wire = @import("../message/wire.zig");
const storage = @import("../storage.zig");
const tools = @import("../tools.zig");
const cm = @import("../codemode.zig");
const ids = @import("../ids.zig");
const Allocator = std.mem.Allocator;
const Text = []const u8;
pub const limit = 64 * 1024 * 1024;
const Record = union(enum) {
    start: struct { directory: Text, parent: ids.CallId, source: Text, now: u64, seed: u32, binding: Text, baseline: Text },
    declare: struct { call: cm.Call, id: ids.CallId },
    delivery: cm.Delivery,
};

fn line(buf: *std.Io.Writer.Allocating, record: Record) !void {
    var out: std.json.Stringify = .{ .writer = &buf.writer };
    // The log is still in memory. A writer failure here means allocation
    // failed before the host received a candidate to persist.
    wire.writeTagged(&out, record, "type") catch |err| switch (err) {
        error.WriteFailed => return error.OutOfMemory,
        else => return err,
    };
    buf.writer.writeByte('\n') catch return error.OutOfMemory;
}

fn has(script: cm.Script, index: u8) bool {
    for (script.slots) |slot| if (slot.call.index == index) return true;
    return false;
}

pub fn append(a: Allocator, frame: *tools.Frame, previous: ?tools.Frame, binding: Text, baseline: ?storage.Blob) !?storage.Append {
    const script = &frame.script.?;
    const old = if (previous) |f| if (f.ticket.id == frame.ticket.id) f.script else null else null;
    var buf = std.Io.Writer.Allocating.init(a);
    const start = if (old) |prev| prev.offset else 0;
    if (old == null) {
        try line(&buf, .{ .start = .{ .directory = script.directory.?, .parent = frame.ticket.id, .source = frame.arguments.object.get("code").?.string, .now = script.now, .seed = script.seed, .binding = binding, .baseline = if (baseline) |b| &std.fmt.bytesToHex(b.digest, .lower) else "" } });
    }
    for (script.slots) |slot| {
        if (old != null and has(old.?, slot.call.index)) continue;
        try line(&buf, .{ .declare = .{ .id = slot.frame.ticket.id, .call = slot.call } });
    }
    for (script.deliveries[if (old) |prev| prev.deliveries.len else 0..]) |d| {
        if (old == null or !has(old.?, d.call.index)) try line(&buf, .{ .declare = .{ .id = d.ticket.id, .call = d.call } });
        try line(&buf, .{ .delivery = d });
    }
    if (buf.written().len == 0) return null;
    if (buf.written().len > limit - start) return error.ScriptLimit;
    script.offset = start + buf.written().len;
    return .{ .parent = frame.ticket.id, .offset = start, .bytes = buf.written() };
}

fn matches(l: cm.Call, r: cm.Call) bool {
    return l.index == r.index and std.mem.eql(u8, l.name, r.name) and std.mem.eql(u8, l.args, r.args);
}

pub fn restore(a: Allocator, state: *storage.State, bytes: ?Text) !void {
    if (state.execution == null or state.execution.?.tool == null or state.execution.?.tool.?.script == null) {
        if (bytes != null) return error.Corrupt;
        return;
    }
    const frame = &state.execution.?.tool.?;
    const script = &frame.script.?;
    const data = bytes orelse return error.Corrupt;
    if (data.len == 0 or data.len > limit or data.len != script.offset or data[data.len - 1] != '\n' or script.deliveries.len != 0) return error.Corrupt;
    var lines = std.mem.splitScalar(u8, data[0 .. data.len - 1], '\n');
    var declarations: [128]?@FieldType(Record, "declare") = @splat(null);
    var deliveries: std.ArrayList(cm.Delivery) = .empty;
    var first = true;
    while (lines.next()) |bytes_| {
        const record = try decodeLine(a, bytes_);
        if (first != (record == .start)) return error.Corrupt;
        first = false;
        switch (record) {
            .start => |start| {
                if (frame.arguments != .object or script.directory != null or start.directory.len > 1024 * 1024) return error.Corrupt;
                try wire.checkJsonBounds(a, start.directory, 1024 * 1024, 512 * 1024);
                var hash: [32]u8 = undefined;
                std.crypto.hash.Blake3.hash(start.directory, &hash, .{});
                if (!std.mem.eql(u8, &std.fmt.bytesToHex(hash, .lower), script.directory_hash)) return error.Corrupt;
                script.directory = start.directory;
                const code = frame.arguments.object.get("code") orelse return error.Corrupt;
                const baseline: Text = if (state.code_store) |b| &std.fmt.bytesToHex(b.digest, .lower) else "";
                if (code != .string or !std.mem.eql(u8, start.source, code.string) or start.parent != frame.ticket.id or start.now != script.now or start.seed != script.seed or
                    !std.mem.eql(u8, start.binding, state.execution.?.binding orelse return error.Corrupt) or !std.mem.eql(u8, start.baseline, baseline)) return error.Corrupt;
            },
            .declare => |d| {
                if (d.call.index >= 128 or declarations[d.call.index] != null) return error.Corrupt;
                declarations[d.call.index] = d;
            },
            .delivery => |d| {
                if (d.call.index >= 128 or deliveries.items.len >= 128) return error.Corrupt;
                const original = declarations[d.call.index] orelse return error.Corrupt;
                if (original.id != d.ticket.id or !matches(original.call, d.call)) return error.Corrupt;
                declarations[d.call.index] = null;
                try deliveries.append(a, d);
            },
        }
    }
    for (script.slots) |slot| {
        if (slot.call.index >= 128) return error.Corrupt;
        const original = declarations[slot.call.index] orelse return error.Corrupt;
        if (original.id != slot.frame.ticket.id or !matches(original.call, slot.call)) return error.Corrupt;
        declarations[slot.call.index] = null;
    }
    if (!frame.cancelling and !script.stopping) for (declarations) |d| {
        if (d != null) return error.Corrupt;
    };
    script.deliveries = deliveries.items;
}

fn decodeLine(a: Allocator, bytes: Text) !Record {
    try wire.checkJsonBounds(a, bytes, 4 * 1024 * 1024, 16384);
    const v = try std.json.parseFromSliceLeaky(std.json.Value, a, bytes, .{ .parse_numbers = false, .allocate = .alloc_always });
    return wire.tagged(Record, a, v, "type");
}

test "execution log declaration golden vector" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const data =
        \\{"type":"declare","call":{"index":0,"name":"fixture.lookup","args":"{}"},"id":"42"}
    ;
    var buf = std.Io.Writer.Allocating.init(a);
    try line(&buf, try decodeLine(a, data));
    try t.expectEqualStrings(data ++ "\n", buf.written());
}

test "fuzz bounded script log decoder" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            var buf: [1024]u8 = undefined;
            _ = decodeLine(arena.allocator(), buf[0..smith.slice(&buf)]) catch {};
        }
    }.check, .{});
}
