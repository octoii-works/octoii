//! The projection index follows physical order, including out-of-order steering IDs.
const std = @import("std");
const store = @import("../storage.zig");
const msg = @import("../message.zig");
const ids = @import("../ids.zig");
const ctx = @import("../context.zig");
const Allocator = std.mem.Allocator;

pub const Receipt = struct {
    key: [32]u8,
    content: [32]u8,
    entry: ids.EntryId,
    turn: ids.EntryId,

    pub fn hash(bytes: []const u8) [32]u8 {
        var digest: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(bytes, &digest, .{});
        return digest;
    }
};

pub fn receipts(a: Allocator, gpa: Allocator, rows: []const store.Entry, from: store.Location) ![]const Receipt {
    var out: std.ArrayList(Receipt) = .empty;
    for (rows) |row| {
        if (!row.location.before(from)) break;
        const key = row.request_id orelse continue;
        const bytes = try row.data.message.encode(gpa);
        defer gpa.free(bytes);
        try out.append(a, .{ .entry = row.id, .turn = row.turn.?, .key = Receipt.hash(key), .content = Receipt.hash(bytes) });
    }
    return out.items;
}

pub fn visible(rows: []const store.Entry, i: usize) bool {
    const row = rows[i];
    if (row.data != .message or row.data.message == .system) return false;
    if (row.data.message != .user) return true;
    for (rows[i + 1 ..][0..@min(128, rows.len - i - 1)]) |next| {
        if (next.data == .turn_end) {
            for (next.data.turn_end.unprocessed) |id| if (id == row.id) return false;
            break;
        }
        if (next.data != .message or next.data.message != .user) break;
    }
    return true;
}

pub fn validCut(th: anytype, job: store.SummaryJob) !bool {
    const items = th.context.items;
    for ([_]usize{ job.start, job.end }) |boundary| {
        if (boundary == 0) continue;
        if (items[boundary - 1] != .assistant and items[boundary - 1] != .tool_result) return false;
        if (boundary < items.len and items[boundary] == .tool_result) return false;
    }
    const last = th.context.items[job.count - 1];
    if (last != .assistant and last != .tool_result) return false;
    if (job.count < th.context.items.len and th.context.items[job.count] == .tool_result) return false;
    const actual = try start(th, job.count);
    if (std.meta.eql(job.from, actual)) return true;
    if ((job.ticket.attempt > 1 or job.first_id != null) and job.from.before(actual)) {
        var matched = false;
        for (th.history()) |row| {
            if (row.location.before(job.from)) continue;
            if (!row.location.before(actual)) break;
            if (row.data != .usage or !row.data.usage.summary) return false;
            matched = true;
        }
        if (matched) return true;
    }
    // A user entry may roll the segment after the old end was frozen.
    if (actual.offset != 0 or actual.segment - 1 != job.from.segment or job.count == th.context.items.len) return false;
    for (th.history()) |row| {
        if (row.location.segment == job.from.segment and row.location.offset + try row.lineSize() == job.from.offset) return true;
    }
    return false;
}

pub fn start(th: anytype, count: usize) !store.Location {
    if (count == th.context.items.len) return .{ .segment = th.position.segment, .offset = th.position.offset };
    var index: usize = @intFromBool(th.compaction != null);
    for (th.entries.items, 0..) |row, i| {
        if (!visible(th.entries.items, i)) continue;
        if (index == count) return row.location;
        index += 1;
    }
    return error.Corrupt;
}

pub fn clone(a: Allocator, row: store.Entry) !store.Entry {
    const bytes = store.codec.historyBytes(a, &.{row}) catch |err| switch (err) {
        error.WriteFailed => return error.OutOfMemory,
        else => return err,
    };
    var copied = try store.codec.decodeLine(a, bytes[0 .. bytes.len - 1]);
    copied.location = row.location;
    return copied;
}

pub fn retained(th: anytype, a: Allocator, from: store.Location) ![]const store.Entry {
    var rows: std.ArrayList(store.Entry) = .empty;
    for (th.entries.items) |row| {
        if (row.location.before(from)) continue;
        try rows.append(a, try clone(a, row));
    }
    return rows.items;
}

pub fn project(a: Allocator, rows: []const store.Entry, summary: ?[]const u8) ![]const msg.Message {
    var items: std.ArrayList(msg.Message) = .empty;
    if (summary) |body| try items.append(a, try ctx.wrap(a, body));
    for (rows, 0..) |row, i| if (visible(rows, i)) {
        try items.append(a, row.data.message);
    };
    return items.items;
}

pub fn text(a: Allocator, content: []const msg.AssistantContent) ![]const u8 {
    var output: std.ArrayList(u8) = .empty;
    for (content) |block| switch (block) {
        .text => |part| {
            if (part.text.len > 256 * 1024 - output.items.len) return error.InvalidStream;
            try output.appendSlice(a, part.text);
        },
        .reasoning => {},
        .tool_call => return error.InvalidStream,
    };
    const trimmed = std.mem.trim(u8, output.items, " \r\n\t");
    if (trimmed.len == 0 or (try std.json.Stringify.valueAlloc(a, trimmed, .{})).len > 1024 * 1024) return error.InvalidStream;
    return trimmed;
}

pub fn lastSelected(th: anytype, count: usize) ids.EntryId {
    var n: usize = @intFromBool(th.compaction != null);
    for (th.history(), 0..) |row, i| {
        if (!visible(th.history(), i)) continue;
        n += 1;
        if (n == count) return row.id;
    }
    unreachable;
}

/// Only use confirmed target paths from the current filesystem. The assistant
/// arguments may describe a different path after a before-tool hook.
pub fn paths(items: []const msg.Message, fs_id: []const u8, buffer: [][]const u8) []const []const u8 {
    var n: usize = 0;
    var i = items.len;
    while (i > 0 and n < buffer.len) {
        i -= 1;
        if (items[i] != .tool_result) continue;
        const result = items[i].tool_result;
        if (result.status != .completed or (!std.mem.eql(u8, result.name, "read") and !std.mem.eql(u8, result.name, "write") and !std.mem.eql(u8, result.name, "edit"))) continue;
        const details = result.details orelse continue;
        if (details != .object) continue;
        const bound = details.object.get("fsId") orelse continue;
        if (bound != .string or !std.mem.eql(u8, bound.string, fs_id)) continue;
        const target = details.object.get("path") orelse continue;
        if (target != .string or target.string.len == 0 or target.string.len > 4096) continue;
        for (buffer[0..n]) |prior| {
            if (std.mem.eql(u8, prior, target.string)) break;
        } else {
            buffer[n] = target.string;
            n += 1;
        }
    }
    return buffer[0..n];
}
