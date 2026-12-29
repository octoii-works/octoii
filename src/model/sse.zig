//! Incremental SSE framing and per-attempt model assembly. Only finish()
//! can return a response suitable for tool admission.
const std = @import("std");
const wire = @import("provider.zig");
const model = @import("../model.zig");
const Allocator = std.mem.Allocator;
const V = std.json.Value;
const field = wire.field;
const string = wire.string;
const list = wire.list;
const Bytes = std.ArrayList(u8);
const max_items = 128;
const max_parts = 64;
fn eq(a: []const u8, b: []const u8) bool {
    return std.mem.eql(u8, a, b);
}
fn index(v: V, key: []const u8, limit: usize) !usize {
    const val = try field(v, key);
    if (val != .integer or val.integer < 0 or val.integer >= limit) return error.InvalidPosition;
    return @intCast(val.integer);
}

fn sameId(a: ?[]const u8, b: ?[]const u8) bool {
    if (a == null or b == null) return a == null and b == null;
    return eq(a.?, b.?);
}

fn identifier(a: Allocator, obj: V, key: []const u8) !?[]const u8 {
    const value = try wire.optionalString(obj, key) orelse return null;
    if (value.len > 1024) return error.InvalidIdentifier;
    return try a.dupe(u8, value);
}

const Block = struct {
    sent: ?usize = null,
    kind: enum { text, refusal, summary } = .text,
    part_done: bool = false,
    data: Bytes = .empty,
    done: bool = false,
    fn append(self: *Block, a: Allocator, delta: []const u8, limit: usize) !void {
        if (self.done) return error.ClosedPart;
        if (delta.len > limit - self.data.items.len) return error.ResponseTooLarge;
        try self.data.appendSlice(a, delta);
    }
    fn close(self: *Block, a: Allocator, value: []const u8) !void {
        if (!std.mem.startsWith(u8, value, self.data.items)) return error.SnapshotMismatch;
        if (self.done) {
            if (self.data.items.len != value.len) return error.SnapshotMismatch;
            return;
        }
        try self.append(a, value[self.data.items.len..], wire.max_bytes);
        self.done = true;
    }
};
// Some Responses streams carry private reasoning alongside the summary.
// Verify byte agreement without retaining or publishing the private text.
const PrivateText = struct {
    hash: std.crypto.hash.Blake3 = std.crypto.hash.Blake3.init(.{}),
    len: usize = 0,
    done: bool = false,
    anthropic: @import("messages.zig").Stream = .{},
    closed: bool = false,

    fn append(self: *PrivateText, text: []const u8) !void {
        if (self.done or self.closed) return error.ClosedPart;
        if (text.len > wire.max_bytes - self.len) return error.ResponseTooLarge;
        self.hash.update(text);
        self.len += text.len;
    }

    fn verify(self: *PrivateText, text: []const u8) !void {
        if (text.len > wire.max_bytes) return error.ResponseTooLarge;
        if (text.len < self.len or (self.done and text.len != self.len)) return error.SnapshotMismatch;
        var actual: [32]u8 = undefined;
        var expected: [32]u8 = undefined;
        self.hash.final(&actual);
        std.crypto.hash.Blake3.hash(text[0..self.len], &expected, .{});
        if (!std.mem.eql(u8, &actual, &expected)) return error.SnapshotMismatch;
        if (!self.done) try self.append(text[self.len..]);
        self.done = true;
    }

    fn partText(part: V) ![]const u8 {
        if (!eq(try string(part, "type"), "reasoning_text")) return error.InvalidEvent;
        return string(part, "text");
    }
};

const Item = struct {
    kind: []const u8,
    id: ?[]const u8,
    call_id: ?[]const u8,
    name: []const u8,
    parts: [max_parts]?Block = @splat(null),
    private: [max_parts]?*PrivateText = @splat(null),
    ended: bool = false,
    encrypted: ?[]const u8 = null,

    fn beginPrivate(self: *Item, a: Allocator, n: usize, part: V) !void {
        if (self.private[n] != null) return error.DuplicatePart;
        const block = try a.create(PrivateText);
        block.* = .{};
        try block.append(try PrivateText.partText(part));
        self.private[n] = block;
    }

    fn privateEvent(self: *Item, a: Allocator, event: V, ty: []const u8) !void {
        const n = try index(event, "content_index", max_parts);
        if (eq(ty, "response.content_part.added")) return self.beginPrivate(a, n, try field(event, "part"));
        const block = self.private[n] orelse return error.UnknownPart;
        if (block.closed) return error.ClosedPart;
        if (eq(ty, "response.reasoning_text.delta")) return block.append(try string(event, "delta"));
        if (eq(ty, "response.reasoning_text.done")) {
            if (block.done) return error.ClosedPart;
            return block.verify(try string(event, "text"));
        }
        if (!eq(ty, "response.content_part.done")) return error.InvalidEvent;
        try block.verify(try PrivateText.partText(try field(event, "part")));
        block.closed = true;
    }

    fn verify(self: *Item, a: Allocator, v: V) !void {
        if (!eq(self.kind, try string(v, "type")) or !sameId(self.id, try wire.optionalString(v, "id"))) return error.SnapshotMismatch;
        if (v.object.contains("status") and !eq(try string(v, "status"), "completed")) return error.Interrupted;
        if (eq(self.kind, "function_call")) {
            if (!eq(self.name, try string(v, "name")) or !sameId(self.call_id, try wire.optionalString(v, "call_id"))) return error.SnapshotMismatch;
            const args = try string(v, "arguments");
            if (args.len > wire.max_arguments) return error.ResponseTooLarge;
            try self.parts[0].?.close(a, args);
        } else {
            const reasoning = eq(self.kind, "reasoning");
            if (reasoning) {
                const private: []const V = if (v.object.contains("content")) try list(v, "content") else &.{};
                if (private.len > max_parts) return error.InvalidPosition;
                for (self.private, 0..) |slot, i| {
                    if ((slot != null) != (i < private.len)) return error.SnapshotMismatch;
                    if (slot) |block| try block.verify(try PrivateText.partText(private[i]));
                }
                const token = try wire.optionalString(v, "encrypted_content");
                if (self.ended or self.encrypted != null) {
                    if (!sameId(self.encrypted, token)) return error.SnapshotMismatch;
                } else if (token) |value| {
                    if (value.len > wire.max_bytes) return error.ResponseTooLarge;
                    self.encrypted = try a.dupe(u8, value);
                }
            } else if (v.object.contains("role") and !eq(try string(v, "role"), "assistant")) return error.InvalidResponse;
            const content: []const V = if (reasoning and !v.object.contains("summary")) &.{} else try list(v, if (reasoning) "summary" else "content");
            if (content.len > max_parts) return error.InvalidPosition;
            for (&self.parts, 0..) |*slot, i| {
                if ((slot.* != null) != (i < content.len)) return error.SnapshotMismatch;
                if (slot.*) |*block| try verifyPart(a, block, content[i]);
            }
        }
    }
};
fn beginPart(a: Allocator, part: V, reasoning: bool) !Block {
    const part_type = try string(part, "type");
    var block: Block = .{};
    if (reasoning and eq(part_type, "summary_text")) {
        block.kind = .summary;
    } else if (!reasoning and eq(part_type, "refusal")) {
        block.kind = .refusal;
    } else if (reasoning or !eq(part_type, "output_text")) return error.InvalidEvent;
    try block.append(a, try string(part, if (block.kind == .refusal) "refusal" else "text"), wire.max_bytes);
    return block;
}

fn verifyPart(a: Allocator, block: *Block, part: V) !void {
    const expected = switch (block.kind) {
        .text => "output_text",
        .refusal => "refusal",
        .summary => "summary_text",
    };
    if (!eq(try string(part, "type"), expected)) return error.SnapshotMismatch;
    try block.close(a, try string(part, if (block.kind == .refusal) "refusal" else "text"));
}

const ChatCall = struct { name: Bytes = .empty, args: Block = .{}, id: ?[]const u8 = null };
pub const Observer = wire.Observer;
pub const Decoder = struct {
    arena: Allocator,
    protocol: wire.Protocol,
    observer: ?Observer = null,
    line: Bytes = .empty,
    data: Bytes = .empty,
    received: usize = 0,
    skip_lf: bool = false,
    frames: usize = 0,
    last_seq: ?usize = null,
    response_id: ?[]const u8 = null,
    next_item: usize = 0,
    public_index: u32 = 0,
    items: [max_items]?*Item = @splat(null),
    chat: [wire.max_calls]?ChatCall = @splat(null),
    message: Block = .{},
    stop: ?bool = null,
    usage_trailer: bool = false,
    usage: model.Usage = .{},
    result: ?@import("stream.zig").Finished = null,
    anthropic: @import("messages.zig").Stream = .{},
    closed: bool = false,
    failed: bool = false,

    pub fn push(self: *Decoder, gpa: Allocator, bytes: []const u8) !void {
        if (self.failed) return error.StreamClosed;
        errdefer self.failed = true;
        if (bytes.len > 8 * 1024 * 1024 - self.received) return error.ResponseTooLarge;
        self.received += bytes.len;
        var rest = bytes;
        while (rest.len != 0) {
            if (self.skip_lf) {
                self.skip_lf = false;
                if (rest[0] == '\n') {
                    rest = rest[1..];
                    continue;
                }
            }
            const n = std.mem.findAny(u8, rest, "\r\n") orelse rest.len;
            if (n > wire.max_response - self.line.items.len) return error.ResponseTooLarge;
            try self.line.appendSlice(self.arena, rest[0..n]);
            if (n == rest.len) break;
            self.skip_lf = rest[n] == '\r';
            rest = rest[n + 1 ..];
            const line = self.line.items;
            defer self.line.clearRetainingCapacity();
            if (line.len == 0) {
                if (self.data.items.len == 0) continue;
                try self.frame(gpa, self.data.items);
                self.data.clearRetainingCapacity();
            } else if (std.mem.startsWith(u8, line, "data:")) {
                const payload = line[if (line.len > 5 and line[5] == ' ') @as(usize, 6) else 5..];
                const separator = self.data.items.len != 0;
                if (payload.len + @as(usize, @intFromBool(separator)) > wire.max_response - self.data.items.len) return error.ResponseTooLarge;
                if (separator) try self.data.append(self.arena, '\n');
                try self.data.appendSlice(self.arena, payload);
            }
        }
    }

    /// One already-framed event from a registered provider, without HTTP/SSE.
    pub fn pushEvent(self: *Decoder, gpa: Allocator, bytes: []const u8) !void {
        if (self.failed) return error.StreamClosed;
        errdefer self.failed = true;
        if (self.line.items.len != 0 or self.data.items.len != 0) return error.InvalidEvent;
        if (bytes.len > wire.max_response or bytes.len > 8 * 1024 * 1024 - self.received) return error.ResponseTooLarge;
        self.received += bytes.len;
        try self.frame(gpa, bytes);
    }

    fn frame(self: *Decoder, gpa: Allocator, bytes: []const u8) !void {
        self.frames += 1;
        if (self.frames > 65536) return error.ResponseTooLarge;
        if (self.closed) return error.StreamClosed;
        if (eq(bytes, "[DONE]")) {
            if (self.protocol == .completions) try self.endChat();
            if (self.result == null) return error.Interrupted;
            self.closed = true;
            return;
        }
        if (self.result != null) return error.StreamClosed;
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        const event = try wire.parseEnvelope(scratch.allocator(), bytes);
        if ((event.object.get("error") orelse V.null) != .null) {
            self.usage.update(try wire.usage(event, self.protocol));
            return error.ProviderFailed;
        }
        switch (self.protocol) {
            .responses => {
                try self.responses(event);
                if (self.observer) |o| if (o.fragment != null) try self.flushResponses(o);
            },
            .completions => try self.completions(event),
            .messages => try self.messages(event),
        }
    }

    // Private-only items have no public position. Hold later output until
    // earlier items close so indices remain dense and agree with Finished.
    fn flushResponses(self: *Decoder, o: Observer) !void {
        while (self.next_item < self.items.len) {
            const item = self.items[self.next_item] orelse return;
            const call = eq(item.kind, "function_call");
            const pos = self.public_index;
            for (&item.parts, 0..) |*slot, i| {
                const block = if (slot.*) |*v| v else break;
                const part: @import("stream.zig").Part = if (call) .arguments else switch (block.kind) {
                    .text => .text,
                    .refusal => .refusal,
                    .summary => .summary,
                };
                const data = block.data.items;
                if (i == 0 and block.sent == null) {
                    try o.emit(.{ .began = .{ .index = pos, .part = part, .name = if (call) item.name else null } });
                }
                if (block.sent == null or block.sent.? < data.len) {
                    try o.emit(.{ .delta = .{ .index = pos, .block = @intCast(i), .part = part, .text = data[block.sent orelse 0 ..] } });
                    block.sent = data.len;
                }
            }
            if (!item.ended) return;
            if (item.parts[0]) |first| {
                try o.emit(.{ .ended = .{ .index = pos, .part = if (call) .arguments else switch (first.kind) {
                    .text => .text,
                    .refusal => .refusal,
                    .summary => .summary,
                } } });
                self.public_index += 1;
            }
            self.next_item += 1;
        }
    }

    fn messages(self: *Decoder, event: V) !void {
        if (try self.anthropic.event(self.arena, event, self.observer, &self.usage)) |response| self.result = response;
    }

    fn progress(self: *Decoder, text: []const u8) !void {
        const observer = self.observer orelse return;
        if (text.len == 0) return;
        if (observer.fragment == null) return observer.text(observer.context, text);
        if (self.protocol != .completions) return;
        if (self.message.sent == null) {
            try observer.emit(.{ .began = .{ .index = 0, .part = .text } });
            self.message.sent = 0;
        }
        try observer.emit(.{ .delta = .{ .index = 0, .part = .text, .text = text } });
    }

    fn checkResponse(self: *Decoder, envelope: V) !void {
        if (try wire.optionalString(envelope, "id")) |id| {
            if (self.response_id) |prior| {
                if (!eq(prior, id)) return error.SnapshotMismatch;
            } else self.response_id = try identifier(self.arena, envelope, "id");
        }
    }

    fn responses(self: *Decoder, event: V) !void {
        const a = self.arena;
        const ty = try string(event, "type");
        if (event.object.contains("sequence_number")) {
            const seq = try index(event, "sequence_number", std.math.maxInt(u32));
            if (self.last_seq) |prior| if (seq != prior + 1) return error.SequenceMismatch;
            self.last_seq = seq;
        }
        if (event.object.contains("response")) {
            const response = try field(event, "response");
            try self.checkResponse(response);
            self.usage.update(try wire.usage(response, .responses));
        }
        if (eq(ty, "response.incomplete")) return error.Truncated;
        if (eq(ty, "response.failed") or eq(ty, "error")) return error.ProviderFailed;
        if (eq(ty, "response.completed")) {
            const response = try field(event, "response");
            const output = try list(response, "output");
            if (output.len > max_items) return error.InvalidPosition;
            for (self.items, 0..) |item, i| {
                if ((item != null) != (i < output.len)) return error.SnapshotMismatch;
                if (item) |it| {
                    if (!it.ended) return error.IncompleteItem;
                    try it.verify(a, output[i]);
                }
            }
            self.result = try wire.decodeValue(a, .responses, response);
            if (self.result.?.usage) |u| self.usage.update(u);
            self.result.?.usage = self.usage;
            return;
        }
        if (eq(ty, "response.created") or eq(ty, "response.in_progress") or eq(ty, "response.queued")) return;
        const i = try index(event, "output_index", max_items);
        if (eq(ty, "response.output_item.added")) {
            if (self.items[i] != null) return error.DuplicateItem;
            const obj = try field(event, "item");
            const kind = try string(obj, "type");
            const is_call = eq(kind, "function_call");
            if (!is_call and !eq(kind, "message") and !eq(kind, "reasoning")) return error.UnsupportedItem;
            const name = if (is_call) try string(obj, "name") else "";
            if (is_call and (name.len == 0 or name.len > wire.max_name)) return error.InvalidName;
            if (eq(kind, "message") and obj.object.contains("role") and !eq(try string(obj, "role"), "assistant")) return error.InvalidResponse;
            const it = try a.create(Item);
            it.* = .{ .kind = try a.dupe(u8, kind), .id = try identifier(a, obj, "id"), .name = try a.dupe(u8, name), .call_id = if (is_call) try identifier(a, obj, "call_id") else null };
            if (is_call) {
                it.parts[0] = .{};
                try it.parts[0].?.append(a, try string(obj, "arguments"), wire.max_arguments);
            } else {
                const reasoning = eq(kind, "reasoning");
                const key = if (reasoning) "summary" else "content";
                if (obj.object.contains(key)) {
                    const initial = try list(obj, key);
                    if (initial.len > max_parts) return error.InvalidPosition;
                    for (initial, 0..) |part, n| it.parts[n] = try beginPart(a, part, reasoning);
                }
                if (reasoning) {
                    if (obj.object.contains("content")) {
                        const private = try list(obj, "content");
                        if (private.len > max_parts) return error.InvalidPosition;
                        for (private, 0..) |part, n| try it.beginPrivate(a, n, part);
                    }
                    if (try wire.optionalString(obj, "encrypted_content")) |value| {
                        if (value.len > wire.max_bytes) return error.ResponseTooLarge;
                        it.encrypted = try a.dupe(u8, value);
                    }
                }
            }
            self.items[i] = it;
            return;
        }
        const it = self.items[i] orelse return error.UnknownItem;
        if (it.ended) return error.ClosedItem;
        if (event.object.contains("item_id") and !sameId(try wire.optionalString(event, "item_id"), it.id)) return error.SnapshotMismatch;
        if (eq(ty, "response.output_item.done")) {
            try it.verify(a, try field(event, "item"));
            it.ended = true;
            return;
        }

        if (eq(it.kind, "function_call")) {
            const block = &it.parts[0].?;
            if (eq(ty, "response.function_call_arguments.delta")) return block.append(a, try string(event, "delta"), wire.max_arguments);
            if (eq(ty, "response.function_call_arguments.done")) {
                if (block.done) return error.ClosedPart;
                const args = try string(event, "arguments");
                if (args.len > wire.max_arguments) return error.ResponseTooLarge;
                if (try wire.optionalString(event, "name")) |value| if (!eq(it.name, value)) return error.SnapshotMismatch;
                return block.close(a, args);
            }
            return error.InvalidEvent;
        }
        const reasoning = eq(it.kind, "reasoning");
        if (reasoning and event.object.contains("content_index")) return it.privateEvent(a, event, ty);
        const n = try index(event, if (reasoning) "summary_index" else "content_index", max_parts);
        if (eq(ty, if (reasoning) "response.reasoning_summary_part.added" else "response.content_part.added")) {
            if (it.parts[n] != null) return error.DuplicatePart;
            const part = try field(event, "part");
            it.parts[n] = try beginPart(a, part, reasoning);
            return;
        }
        if (it.parts[n] == null) return error.UnknownPart;
        const block = &it.parts[n].?;
        if (block.part_done) return error.ClosedPart;
        const delta_type = switch (block.kind) {
            .text => "response.output_text.delta",
            .refusal => "response.refusal.delta",
            .summary => "response.reasoning_summary_text.delta",
        };
        const done_type = switch (block.kind) {
            .text => "response.output_text.done",
            .refusal => "response.refusal.done",
            .summary => "response.reasoning_summary_text.done",
        };
        if (eq(ty, delta_type)) {
            const delta = try string(event, "delta");
            try block.append(a, delta, wire.max_bytes);
            if (!reasoning) try self.progress(delta);
            return;
        }
        if (eq(ty, done_type)) {
            if (block.done) return error.ClosedPart;
            return block.close(a, try string(event, if (block.kind == .refusal) "refusal" else "text"));
        }
        if (eq(ty, if (reasoning) "response.reasoning_summary_part.done" else "response.content_part.done")) {
            try verifyPart(a, block, try field(event, "part"));
            block.part_done = true;
            return;
        }
        return error.InvalidEvent;
    }

    fn completions(self: *Decoder, event: V) !void {
        try self.checkResponse(event);
        self.usage.update(try wire.usage(event, .completions));
        const choices = try list(event, "choices");
        if (choices.len == 0 and event.object.contains("usage")) return;
        if (choices.len != 1) return error.InvalidResponse;
        const choice = choices[0];
        _ = try index(choice, "index", 1);
        const delta = try field(choice, "delta");
        if (delta != .object) return error.InvalidResponse;
        if (try wire.optionalString(delta, "role")) |role| if (!eq(role, "assistant")) return error.InvalidResponse;
        if (self.stop) |tools| {
            // OpenRouter may repeat the terminal choice on the usage frame.
            // Accept only an empty delta with the same reason, once.
            const usage = event.object.get("usage") orelse return error.InvalidResponse;
            if (self.usage_trailer or usage != .object or usage.object.count() == 0 or
                !eq(try string(choice, "finish_reason"), if (tools) "tool_calls" else "stop")) return error.InvalidResponse;
            for (delta.object.keys(), delta.object.values()) |key, value| {
                if (eq(key, "role") or value == .null) continue;
                if (!eq(key, "content") or value != .string or value.string.len != 0) return error.InvalidResponse;
            }
            self.usage_trailer = true;
            return;
        }
        if (try wire.optionalString(delta, "refusal")) |refusal| {
            self.message.kind = .refusal;
            try self.message.append(self.arena, refusal, wire.max_bytes);
            try self.progress(refusal);
        }
        if ((delta.object.get("content") orelse V.null) != .null) {
            const text = try string(delta, "content");
            try self.message.append(self.arena, text, wire.max_bytes);
            try self.progress(text);
        }
        if ((delta.object.get("tool_calls") orelse V.null) != .null) {
            for (try list(delta, "tool_calls")) |part| {
                const pos = try index(part, "index", self.chat.len);
                if (self.chat[pos] == null) self.chat[pos] = .{};
                const slot = &self.chat[pos].?;
                if (try wire.optionalString(part, "id") != null) {
                    if (slot.id != null) return error.DuplicateItem;
                    slot.id = try identifier(self.arena, part, "id");
                }
                if (try wire.optionalString(part, "type")) |kind| if (!eq(kind, "function")) return error.UnsupportedItem;
                const f = try field(part, "function");
                if (f != .object) return error.InvalidResponse;
                if (try wire.optionalString(f, "name")) |name| {
                    if (name.len > wire.max_name - slot.name.items.len) return error.InvalidName;
                    try slot.name.appendSlice(self.arena, name);
                }
                if (try wire.optionalString(f, "arguments")) |args| try slot.args.append(self.arena, args, wire.max_arguments);
            }
        }
        if ((choice.object.get("finish_reason") orelse V.null) != .null) {
            const why = try string(choice, "finish_reason");
            if (!eq(why, "stop") and !eq(why, "tool_calls")) return error.Truncated;
            self.stop = eq(why, "tool_calls");
        }
    }

    fn endChat(self: *Decoder) !void {
        const tools = self.stop orelse return error.Interrupted;
        if (tools and self.message.kind == .refusal) return error.Refused;
        var blocks: std.ArrayList(@import("../message.zig").AssistantContent) = .empty;
        if (self.message.data.items.len != 0) try blocks.append(self.arena, .{ .text = .{ .text = self.message.data.items } });
        var count: usize = 0;
        for (self.chat, 0..) |slot, i| if (slot) |c| {
            if (i != count) return error.InvalidPosition;
            try wire.appendCall(self.arena, &blocks, c.name.items, c.args.data.items);
            count += 1;
        };
        if (tools != (count > 0) or blocks.items.len == 0) return error.InvalidResponse;
        if (self.observer) |o| if (o.fragment != null) {
            if (self.message.sent != null) try o.emit(.{ .ended = .{ .index = 0, .part = .text } });
            for (blocks.items, 0..) |block, pos| {
                if (block != .tool_call) continue;
                const call = block.tool_call;
                try o.emit(.{ .began = .{ .index = @intCast(pos), .part = .arguments, .name = call.name } });
                try o.emit(.{ .ended = .{ .index = @intCast(pos), .part = .arguments, .snapshot = self.chat[pos - @as(usize, @intFromBool(self.message.sent != null))].?.args.data.items } });
            }
        };
        self.result = .{ .content = blocks.items, .refused = self.message.kind == .refusal, .usage = self.usage };
    }

    pub fn finish(self: *Decoder) !@import("stream.zig").Finished {
        if (self.failed) return error.Interrupted;
        self.failed = true;
        if (self.line.items.len != 0 or self.data.items.len != 0) return error.Interrupted;
        return self.result orelse error.Interrupted;
    }
};
