//! Normalized in-memory model boundary. No provider or transport callbacks.
const std = @import("std");
const ids = @import("../ids.zig");
const msg = @import("../message.zig");
const model = @import("../model.zig");
const Allocator = std.mem.Allocator;

pub const Request = struct {
    purpose: enum { conversation, summary } = .conversation,
    measured_after: ?usize = null,
    ticket: ids.Ticket,
    model: model.ModelRef,
    instructions: []const u8,
    items: []const msg.Message,
    cutoff: ids.EntryId,
    options: model.ModelOptions = .{},
    source: ?[]const u8 = null,
    tools: []const @import("../tools.zig").ToolDefinition = &.{},
};

pub const Part = enum { text, reasoning };
pub const Begin = struct { index: u32, part: Part };
pub const Delta = struct { index: u32, part: Part, text: []const u8 };
pub const End = struct { index: u32, part: Part, snapshot: ?[]const u8 = null };

pub const Finished = struct {
    refused: bool = false,
    status: enum { completed, failed, incomplete } = .completed,
    /// A snapshot-only provider can omit all stream events.
    content: ?[]const msg.AssistantContent = null,
    usage: ?model.Usage = null,
    failure: ?model.ModelError = null,
};

pub const ModelEvent = struct {
    ticket: ids.Ticket,
    timestamp: u64,
    data: union(enum) {
        began: Begin,
        delta: Delta,
        ended: End,
        finished: Finished,
    },
};

const max_items = 128;
const max_bytes = 1024 * 1024;
const Item = struct {
    part: Part,
    bytes: std.ArrayList(u8) = .empty,
    ended: bool = false,
};

/// Mutable buffers are scoped to one attempt. Only successful terminal
/// snapshots are copied to conversation history.
pub const Stream = struct {
    items: std.ArrayList(?Item) = .empty,
    size: usize = 0,

    pub fn deinit(self: *Stream, gpa: Allocator) void {
        for (self.items.items) |*slot| if (slot.*) |*v| v.bytes.deinit(gpa);
        self.items.deinit(gpa);
        self.* = .{};
    }

    pub fn begin(self: *Stream, gpa: Allocator, event: Begin) !void {
        if (event.index >= max_items) return error.InvalidStream;
        const old_len = self.items.items.len;
        if (event.index >= old_len) {
            try self.items.resize(gpa, event.index + 1);
            @memset(self.items.items[old_len..], null);
        }
        const slot = &self.items.items[event.index];
        if (slot.* != null) return error.InvalidStream;
        slot.* = .{ .part = event.part };
    }

    pub fn append(self: *Stream, gpa: Allocator, index: u32, part: Part, bytes: ?[]const u8, end: bool) ![]const u8 {
        if (index >= self.items.items.len) return error.InvalidStream;
        const item = if (self.items.items[index]) |*v| v else return error.InvalidStream;
        if (item.ended or item.part != part) return error.InvalidStream;
        const old_len = item.bytes.items.len;
        const added = if (bytes) |text| blk: {
            if (text.len > max_bytes) return error.InvalidStream;
            if (!end) break :blk text;
            if (!std.mem.startsWith(u8, text, item.bytes.items)) return error.InvalidStream;
            break :blk text[old_len..];
        } else "";
        if (added.len > max_bytes - self.size or !std.unicode.utf8ValidateSlice(added)) return error.InvalidStream;
        try item.bytes.appendSlice(gpa, added);
        self.size += added.len;
        item.ended = end;
        return item.bytes.items[old_len..];
    }

    /// Calls are accepted only from a complete, normalized snapshot.
    pub fn finish(self: *const Stream, arena: Allocator, snapshot: ?[]const msg.AssistantContent, sequence: *ids.IdSequence, allow_tools: bool) ![]const msg.AssistantContent {
        const n = if (snapshot) |s| s.len else self.items.items.len;
        if (n == 0 or n > max_items) return error.InvalidStream;
        const streamed = self.items.items.len != 0;
        if (streamed and n != self.items.items.len) return error.InvalidStream;
        const result = try arena.alloc(msg.AssistantContent, n);
        var total: usize = 0;
        var call_count: usize = 0;
        for (result, 0..) |*dest, i| {
            const item = if (streamed) self.items.items[i] orelse return error.InvalidStream else null;
            if (item) |v| if (!v.ended) return error.InvalidStream;
            if (snapshot) |s| if (s[i] == .tool_call) {
                const call = s[i].tool_call;
                if (streamed or !allow_tools or call.name.len == 0 or call.name.len > 128 or !std.unicode.utf8ValidateSlice(call.name)) return error.InvalidStream;
                call_count += 1;
                if (call_count > 32) return error.InvalidStream;
                const size = try @import("../tools.zig").jsonSize(call.arguments);
                if (size > max_bytes - total) return error.InvalidStream;
                total += size;
                const arguments = try @import("../tools.zig").cloneJson(arena, call.arguments);
                dest.* = .{ .tool_call = .{ .id = try sequence.take(ids.CallId), .name = try arena.dupe(u8, call.name), .arguments = arguments } };
                continue;
            };
            const part: Part = if (snapshot) |s| switch (s[i]) {
                .text => .text,
                .reasoning => .reasoning,
                .tool_call => return error.InvalidStream,
            } else item.?.part;
            const text = if (snapshot) |s| switch (s[i]) {
                .text => |v| v.text,
                .reasoning => |v| v.text,
                .tool_call => unreachable,
            } else item.?.bytes.items;
            if (text.len > max_bytes - total or !std.unicode.utf8ValidateSlice(text)) return error.InvalidStream;
            if (item) |v| if (v.part != part or !std.mem.eql(u8, v.bytes.items, text)) return error.InvalidStream;
            total += text.len;
            const copy = try arena.dupe(u8, text);
            dest.* = switch (part) {
                .text => .{ .text = .{ .text = copy } },
                .reasoning => .{ .reasoning = .{ .text = copy } },
            };
        }
        return result;
    }
};
