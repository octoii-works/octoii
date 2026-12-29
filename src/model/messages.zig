//! Anthropic Messages. Accept tool use only after a complete message_stop.
const std = @import("std");
const wire = @import("provider.zig");
const model = @import("../model.zig");
const Content = @import("../message.zig").AssistantContent;
const Finished = @import("stream.zig").Finished;
const A = std.mem.Allocator;
const V = std.json.Value;
const str = wire.string;
const field = wire.field;
fn eq(a: []const u8, b: []const u8) bool {
    return std.mem.eql(u8, a, b);
}
fn complete(stop: []const u8, calls: usize, n: usize) !void {
    if (!eq(stop, "tool_use") and !eq(stop, "end_turn") and !eq(stop, "stop_sequence")) return error.Truncated;
    if (eq(stop, "tool_use") != (calls != 0) or calls > 32 or n == 0 or n > 128) return error.InvalidResponse;
}

pub fn decode(a: A, v: V) !Finished {
    if (!eq(try str(v, "role"), "assistant")) return error.InvalidResponse;
    var blocks: std.ArrayList(Content) = .empty;
    var calls: usize = 0;
    const content = try wire.list(v, "content");
    if (content.len > 128) return error.InvalidPosition;
    for (content) |part| {
        const kind = try str(part, "type");
        if (eq(kind, "text")) try blocks.append(a, .{ .text = .{ .text = try a.dupe(u8, try str(part, "text")) } }) else if (eq(kind, "tool_use")) {
            try wire.appendCall(a, &blocks, try str(part, "name"), try std.json.Stringify.valueAlloc(a, try field(part, "input"), .{}));
            calls += 1;
        } else if (!eq(kind, "thinking") and !eq(kind, "redacted_thinking")) return error.UnsupportedItem;
    }
    try complete(try str(v, "stop_reason"), calls, blocks.items.len);
    return .{ .content = blocks.items, .usage = try wire.usage(v, .messages) };
}

pub const Stream = struct {
    started: bool = false,
    open: bool = false,
    index: usize = 0,
    blocks: std.ArrayList(Content) = .empty,
    calls: usize = 0,
    stop: ?[]const u8 = null,
    kind: enum { text, tool, private } = .text,
    name: []const u8 = "",
    bytes: std.ArrayList(u8) = .empty,

    pub fn event(self: *Stream, a: A, v: V, observer: ?wire.Observer, usage: *model.Usage) !?Finished {
        const ty = try str(v, "type");
        if (eq(ty, "ping")) return null;
        if (eq(ty, "message_start")) {
            if (self.started) return error.DuplicateItem;
            const m = try field(v, "message");
            if (!eq(try str(m, "role"), "assistant")) return error.InvalidResponse;
            self.started = true;
            usage.update(try wire.usage(m, .messages));
        } else if (!self.started) return error.InvalidEvent else if (eq(ty, "message_stop")) {
            if (self.open) return error.IncompleteItem;
            try complete(self.stop orelse return error.IncompleteItem, self.calls, self.blocks.items.len);
            return .{ .content = self.blocks.items, .usage = usage.* };
        } else if (self.stop != null) return error.StreamClosed else if (eq(ty, "message_delta")) {
            if (self.open) return error.IncompleteItem;
            self.stop = try a.dupe(u8, try str(try field(v, "delta"), "stop_reason"));
            usage.update(try wire.usage(v, .messages));
        } else {
            const index = try field(v, "index");
            if (index != .integer or index.integer != self.index or self.index >= 128) return error.InvalidPosition;
            if (eq(ty, "content_block_start")) {
                if (self.open) return error.DuplicatePart;
                self.open = true;
                self.bytes.clearRetainingCapacity();
                const block = try field(v, "content_block");
                const kind = try str(block, "type");
                if (eq(kind, "tool_use")) {
                    self.kind = .tool;
                    self.name = try a.dupe(u8, try str(block, "name"));
                    const input = try field(block, "input");
                    if (input != .object or input.object.count() != 0) return error.InvalidCall;
                } else if (eq(kind, "text")) {
                    self.kind = .text;
                    try self.bytes.appendSlice(a, try str(block, "text"));
                } else if (eq(kind, "thinking") or eq(kind, "redacted_thinking")) self.kind = .private else return error.UnsupportedItem;
                if (observer) |o| if (o.fragment != null and self.kind != .private) {
                    const pos: u32 = @intCast(self.blocks.items.len);
                    const call = self.kind == .tool;
                    try o.emit(.{ .began = .{ .index = pos, .part = if (call) .arguments else .text, .name = if (call) self.name else null } });
                    if (self.bytes.items.len != 0) try o.emit(.{ .delta = .{ .index = pos, .part = .text, .text = self.bytes.items } });
                };
            } else if (!self.open) return error.UnknownPart else if (eq(ty, "content_block_delta")) {
                const delta = try field(v, "delta");
                const kind = try str(delta, "type");
                if (self.kind == .private) {
                    if (!eq(kind, "thinking_delta") and !eq(kind, "signature_delta")) return error.InvalidEvent;
                    return null;
                }
                if (!eq(kind, if (self.kind == .tool) "input_json_delta" else "text_delta")) return error.InvalidEvent;
                const text = try str(delta, if (self.kind == .tool) "partial_json" else "text");
                if (self.bytes.items.len + text.len > wire.max_bytes) return error.ResponseTooLarge;
                try self.bytes.appendSlice(a, text);
                if (observer) |o| {
                    if (o.fragment != null) {
                        try o.emit(.{ .delta = .{ .index = @intCast(self.blocks.items.len), .part = if (self.kind == .text) .text else .arguments, .text = text } });
                    } else if (self.kind == .text) try o.text(o.context, text);
                }
            } else if (eq(ty, "content_block_stop")) {
                switch (self.kind) {
                    .text => try self.blocks.append(a, .{ .text = .{ .text = try a.dupe(u8, self.bytes.items) } }),
                    .tool => {
                        try wire.appendCall(a, &self.blocks, self.name, if (self.bytes.items.len == 0) "{}" else self.bytes.items);
                        self.calls += 1;
                    },
                    .private => {},
                }
                if (observer) |o| if (o.fragment != null and self.kind != .private) {
                    try o.emit(.{ .ended = .{ .index = @intCast(self.blocks.items.len - 1), .part = if (self.kind == .text) .text else .arguments, .snapshot = if (self.kind == .tool and self.bytes.items.len == 0) "{}" else null } });
                };
                self.index += 1;
                self.open = false;
            } else return error.InvalidEvent;
        }
        return null;
    }
};
