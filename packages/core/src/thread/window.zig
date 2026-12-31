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
    const items = th.store.context.items;
    for ([_]usize{ job.start, job.end }) |boundary| {
        if (boundary == 0) continue;
        if (items[boundary - 1] != .assistant and items[boundary - 1] != .tool_result) return false;
        if (boundary < items.len and items[boundary] == .tool_result) return false;
    }
    const last = items[job.count - 1];
    if (last != .assistant and last != .tool_result) return false;
    if (job.count < items.len and items[job.count] == .tool_result) return false;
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
    if (actual.offset != 0 or actual.segment - 1 != job.from.segment or job.count == items.len) return false;
    for (th.history()) |row| {
        if (row.location.segment == job.from.segment and row.location.offset + try row.lineSize() == job.from.offset) return true;
    }
    return false;
}

pub fn start(th: anytype, count: usize) !store.Location {
    if (count == th.store.context.items.len) return .{ .segment = th.store.position.segment, .offset = th.store.position.offset };
    var index: usize = @intFromBool(th.store.compaction != null);
    for (th.store.entries.items, 0..) |row, i| {
        if (!visible(th.store.entries.items, i)) continue;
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
    for (th.store.entries.items) |row| {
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
    var n: usize = @intFromBool(th.store.compaction != null);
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

pub fn measuredFor(th: anytype, target: @import("../model.zig").ModelRef) ?usize {
    var n = th.store.entries.items.len;
    var index = th.store.context.items.len;
    while (n > 0) {
        n -= 1;
        const row = th.store.entries.items[n];
        if (row.data == .compaction or (row.data == .message and row.data.message == .system)) return null;
        if (!visible(th.store.entries.items, n)) continue;
        if (row.data.message == .assistant) {
            const ref = row.data.message.assistant.model;
            if (!std.mem.eql(u8, ref.id, target.id) or !std.mem.eql(u8, ref.provider, target.provider)) return null;
            return index;
        }
        index -= 1;
    }
    return null;
}

pub fn forkChange(a: Allocator, self: anytype, parent: anytype, seq: *ids.IdSequence, timestamp: u64) !@import("commit.zig").Change {
    var imports: store.outputs.Imports = .empty;
    var config = parent.settings.config;
    config.revision = @intFromBool(!config.empty());
    if (config.model) |ref| config.model = try ref.clone(a);
    var rows: std.ArrayList(store.Entry) = .empty;
    var summary_text: ?[]const u8 = null;
    for (parent.history(), 0..) |row, i| {
        if (row.data == .compaction) summary_text = row.data.compaction.summary;
        if (!visible(parent.history(), i)) continue;
        var item = try clone(a, row);
        item.request_id = null;
        try store.outputs.inherit(a, &imports, &item.data.message, parent.settings.output_directory, self.settings.output_directory, timestamp);
        try rows.append(a, item);
    }
    if (summary_text) |summary| {
        summary_text = try a.dupe(u8, summary);
        try rows.append(a, .{ .timestamp = timestamp, .id = try seq.take(ids.EntryId), .turn = null, .data = .{ .compaction = .{ .summary = summary_text.?, .from = .{} } } });
    }
    if (rows.items.len == 0) return error.EmptyContext;
    return .{ .timestamp = timestamp, .entries = rows.items, .items = try project(a, rows.items, summary_text), .fork = true, .imports = imports.keys(), .config = config, .code_store = try a.dupe(u8, parent.store.code_store) };
}
