//! Normalized in-memory model boundary. No provider or transport callbacks.
const std = @import("std");
const ids = @import("../ids.zig");
const msg = @import("../message.zig");
const model = @import("../model.zig");
const Allocator = std.mem.Allocator;

pub const Request = struct {
    config_revision: u64 = 0,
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

pub const Part = enum { text, refusal, reasoning, summary, arguments };
pub const Begin = struct { index: u32, part: Part, name: ?[]const u8 = null };
pub const Delta = struct { index: u32, block: u32 = 0, part: Part, text: []const u8 };
pub const End = struct { index: u32, block: u32 = 0, part: Part, snapshot: ?[]const u8 = null };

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
const max_parts = 64;
const max_arguments = @import("provider.zig").max_arguments;
const Block = struct {
    part: Part,
    bytes: std.ArrayList(u8) = .empty,
};
const Item = struct {
    blocks: std.ArrayList(?Block) = .empty,
    ended: bool = false,
    call: ?struct { id: ids.CallId, name: []const u8 } = null,

    fn deinit(self: *Item, gpa: Allocator) void {
        if (self.call) |call| gpa.free(call.name);
        for (self.blocks.items) |*slot| if (slot.*) |*block| block.bytes.deinit(gpa);
        self.blocks.deinit(gpa);
    }
};

fn reasoning(part: Part) bool {
    return part == .reasoning or part == .summary;
}

fn parseArguments(a: Allocator, bytes: []const u8) !std.json.Value {
    try @import("../message/wire.zig").checkJsonBounds(a, bytes, max_bytes, 16384);
    const args = try std.json.parseFromSliceLeaky(std.json.Value, a, bytes, .{ .parse_numbers = false, .allocate = .alloc_always });
    if (args != .object) return error.InvalidStream;
    return args;
}

// Both trees were bounded and decoded with parse_numbers=false.
fn equalJson(l: std.json.Value, r: std.json.Value) bool {
    if (std.meta.activeTag(l) != std.meta.activeTag(r)) return false;
    switch (l) {
        .object => |obj| {
            if (obj.count() != r.object.count()) return false;
            for (obj.keys(), obj.values()) |key, value| {
                if (!equalJson(value, r.object.get(key) orelse return false)) return false;
            }
        },
        .array => |arr| {
            if (arr.items.len != r.array.items.len) return false;
            for (arr.items, r.array.items) |x, y| if (!equalJson(x, y)) return false;
        },
        inline .number_string, .string => |x, tag| return std.mem.eql(u8, x, @field(r, @tagName(tag))),
        inline else => |x, tag| return x == @field(r, @tagName(tag)),
    }
    return true;
}

pub const Stream = struct {
    items: std.ArrayList(?Item) = .empty,
    size: usize = 0,
    count: usize = 0,
    calls: usize = 0,
    refused: bool = false,

    pub fn deinit(self: *Stream, gpa: Allocator) void {
        for (self.items.items) |*slot| if (slot.*) |*v| v.deinit(gpa);
        self.items.deinit(gpa);
        self.* = .{};
    }

    pub fn begin(self: *Stream, gpa: Allocator, event: Begin, call_id: ?ids.CallId) !void {
        if (event.index >= max_items or self.count == max_items) return error.InvalidStream;
        if ((event.part == .arguments) != (event.name != null) or (event.name != null) != (call_id != null)) return error.InvalidStream;
        const old_len = self.items.items.len;
        if (event.index < old_len and self.items.items[event.index] != null) return error.InvalidStream;
        var item: Item = .{};
        errdefer item.deinit(gpa);
        if (event.name) |name| {
            if (self.calls == 32 or name.len == 0 or name.len > 128 or !std.unicode.utf8ValidateSlice(name)) return error.InvalidStream;
            item.call = .{ .id = call_id.?, .name = try gpa.dupe(u8, name) };
        }
        try item.blocks.append(gpa, .{ .part = event.part });
        if (event.index >= old_len) {
            try self.items.resize(gpa, event.index + 1);
            @memset(self.items.items[old_len..], null);
        }
        self.items.items[event.index] = item;
        self.count += 1;
        if (item.call != null) self.calls += 1;
        if (event.part == .refusal) self.refused = true;
    }

    pub fn append(self: *Stream, gpa: Allocator, index: u32, block: u32, part: Part, bytes: ?[]const u8, end: bool) ![]const u8 {
        if (index >= self.items.items.len or block >= max_parts) return error.InvalidStream;
        const item = if (self.items.items[index]) |*v| v else return error.InvalidStream;
        if (item.ended or (item.call != null and block != 0) or (part == .arguments) != (item.call != null) or
            reasoning(item.blocks.items[0].?.part) != reasoning(part)) return error.InvalidStream;
        const slots = &item.blocks;
        if (block >= slots.items.len or slots.items[block] == null) {
            if (self.count == max_items) return error.InvalidStream;
            if (block >= slots.items.len) {
                const old = slots.items.len;
                try slots.resize(gpa, block + 1);
                @memset(slots.items[old..], null);
            }
            slots.items[block] = .{ .part = part };
            self.count += 1;
        }
        const value = &slots.items[block].?;
        if (value.part != part) return error.InvalidStream;
        const old_len = value.bytes.items.len;
        const added = if (bytes) |text| blk: {
            if (text.len > max_bytes) return error.InvalidStream;
            if (!end) break :blk text;
            if (!std.mem.startsWith(u8, text, value.bytes.items)) return error.InvalidStream;
            break :blk text[old_len..];
        } else "";
        if (added.len > max_bytes - self.size or !std.unicode.utf8ValidateSlice(added)) return error.InvalidStream;
        if (part == .arguments and added.len > max_arguments - old_len) return error.InvalidStream;
        try value.bytes.appendSlice(gpa, added);
        self.size += added.len;
        if (part == .refusal) self.refused = true;
        item.ended = end;
        return value.bytes.items[old_len..];
    }

    pub fn finish(self: *const Stream, arena: Allocator, snapshot: ?[]const msg.AssistantContent, sequence: *ids.IdSequence, allow_tools: bool) ![]const msg.AssistantContent {
        const n = if (snapshot) |s| s.len else self.count;
        if (n == 0 or n > max_items or (self.count != 0 and self.count != n)) return error.InvalidStream;
        const result = try arena.alloc(msg.AssistantContent, n);
        var i: usize = 0;
        var snapshot_bytes: usize = 0;
        for (self.items.items) |slot| {
            const item = slot orelse return error.InvalidStream;
            if (!item.ended) return error.InvalidStream;
            for (item.blocks.items) |maybe| {
                const block = maybe orelse return error.InvalidStream;
                const bytes = block.bytes.items;
                if (item.call) |call| {
                    if (!allow_tools or self.refused) return error.InvalidStream;
                    const args = parseArguments(arena, bytes) catch |err| switch (err) {
                        error.OutOfMemory => return err,
                        else => return error.InvalidStream,
                    };
                    if (snapshot) |s| {
                        if (s[i] != .tool_call or !std.mem.eql(u8, s[i].tool_call.name, call.name)) return error.InvalidStream;
                        const length = try @import("../tools.zig").jsonSize(s[i].tool_call.arguments);
                        if (length > max_arguments or length > max_bytes - snapshot_bytes) return error.InvalidStream;
                        snapshot_bytes += length;
                        const final = try @import("../tools.zig").cloneJson(arena, s[i].tool_call.arguments);
                        if (!equalJson(args, final)) return error.InvalidStream;
                    }
                    result[i] = .{ .tool_call = .{ .id = call.id, .name = try arena.dupe(u8, call.name), .arguments = args } };
                } else {
                    const public_reasoning = reasoning(block.part);
                    if (snapshot) |s| {
                        const final = switch (s[i]) {
                            .text => |v| if (!public_reasoning) v.text else return error.InvalidStream,
                            .reasoning => |v| if (public_reasoning) v.text else return error.InvalidStream,
                            else => return error.InvalidStream,
                        };
                        if (!std.mem.eql(u8, bytes, final)) return error.InvalidStream;
                    }
                    const copy = try arena.dupe(u8, bytes);
                    result[i] = if (public_reasoning) .{ .reasoning = .{ .text = copy } } else .{ .text = .{ .text = copy } };
                }
                i += 1;
            }
        }
        if (self.count != 0) return result;
        var total: usize = 0;
        var calls: usize = 0;
        for (snapshot.?, result) |source, *dest| {
            if (source == .tool_call) {
                const call = source.tool_call;
                calls += 1;
                if (!allow_tools or calls > 32 or call.name.len == 0 or call.name.len > 128 or !std.unicode.utf8ValidateSlice(call.name)) return error.InvalidStream;
                const size = try @import("../tools.zig").jsonSize(call.arguments);
                if (size > max_arguments or size > max_bytes - total) return error.InvalidStream;
                total += size;
                const arguments = try @import("../tools.zig").cloneJson(arena, call.arguments);
                dest.* = .{ .tool_call = .{ .id = try sequence.take(ids.CallId), .name = try arena.dupe(u8, call.name), .arguments = arguments } };
                continue;
            }
            const text = if (source == .text) source.text.text else source.reasoning.text;
            if (text.len > max_bytes - total or !std.unicode.utf8ValidateSlice(text)) return error.InvalidStream;
            total += text.len;
            const copy = try arena.dupe(u8, text);
            dest.* = if (source == .text) .{ .text = .{ .text = copy } } else .{ .reasoning = .{ .text = copy } };
        }
        return result;
    }
};
