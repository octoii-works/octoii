//! Incremental SSE framing and per-attempt model assembly. Only finish()
//! can return a response suitable for tool admission.
const std = @import("std");
const wire = @import("provider.zig");
const model = @import("model.zig");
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
        try self.append(a, value[self.data.items.len..], model.Builder.max_bytes);
        self.done = true;
    }
};
// Some Responses streams carry private reasoning alongside the summary.
// Verify byte agreement without retaining or publishing the private text.
const PrivateText = struct {
    hash: std.crypto.hash.Blake3 = std.crypto.hash.Blake3.init(.{}),
    len: usize = 0,
    done: bool = false,
    closed: bool = false,

    fn append(self: *PrivateText, text: []const u8) !void {
        if (self.done or self.closed) return error.ClosedPart;
        if (text.len > model.Builder.max_bytes - self.len) return error.ResponseTooLarge;
        self.hash.update(text);
        self.len += text.len;
    }

    fn verify(self: *PrivateText, text: []const u8) !void {
        if (text.len > model.Builder.max_bytes) return error.ResponseTooLarge;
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
            if (args.len > model.Builder.max_arguments) return error.ResponseTooLarge;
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
                    if (value.len > model.Builder.max_bytes) return error.ResponseTooLarge;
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
    try block.append(a, try string(part, if (block.kind == .refusal) "refusal" else "text"), model.Builder.max_bytes);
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
pub const Observer = struct {
    context: *anyopaque,
    text: *const fn (*anyopaque, []const u8) anyerror!void,
};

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
    items: [max_items]?*Item = @splat(null),
    chat: [model.Builder.max_calls]?ChatCall = @splat(null),
    message: Block = .{},
    stop: ?bool = null,
    usage_trailer: bool = false,
    usage: model.Usage = .{},
    context_tokens: ?u64 = null,
    result: ?model.Response = null,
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
            .responses => try self.responses(event),
            .completions => try self.completions(event),
        }
    }

    fn progress(self: *Decoder, text: []const u8) !void {
        if (self.observer) |observer| if (text.len != 0) try observer.text(observer.context, text);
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
            if (try wire.contextTokens(response)) |n| self.context_tokens = n;
        }
        if (eq(ty, "response.incomplete")) return error.Interrupted;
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
            self.usage.update(self.result.?.usage);
            self.result.?.usage = self.usage;
            self.result.?.context_tokens = self.context_tokens;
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
            if (is_call and (name.len == 0 or name.len > model.Builder.max_name)) return error.InvalidName;
            if (eq(kind, "message") and obj.object.contains("role") and !eq(try string(obj, "role"), "assistant")) return error.InvalidResponse;
            const it = try a.create(Item);
            it.* = .{ .kind = try a.dupe(u8, kind), .id = try identifier(a, obj, "id"), .name = try a.dupe(u8, name), .call_id = if (is_call) try identifier(a, obj, "call_id") else null };
            if (is_call) {
                it.parts[0] = .{};
                try it.parts[0].?.append(a, try string(obj, "arguments"), model.Builder.max_arguments);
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
                        if (value.len > model.Builder.max_bytes) return error.ResponseTooLarge;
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
            if (eq(ty, "response.function_call_arguments.delta")) return block.append(a, try string(event, "delta"), model.Builder.max_arguments);
            if (eq(ty, "response.function_call_arguments.done")) {
                if (block.done) return error.ClosedPart;
                const args = try string(event, "arguments");
                if (args.len > model.Builder.max_arguments) return error.ResponseTooLarge;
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
            try block.append(a, delta, model.Builder.max_bytes);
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
        if (try wire.contextTokens(event)) |n| self.context_tokens = n;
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
            try self.message.append(self.arena, refusal, model.Builder.max_bytes);
            try self.progress(refusal);
        }
        if ((delta.object.get("content") orelse V.null) != .null) {
            const text = try string(delta, "content");
            try self.message.append(self.arena, text, model.Builder.max_bytes);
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
                    if (name.len > model.Builder.max_name - slot.name.items.len) return error.InvalidName;
                    try slot.name.appendSlice(self.arena, name);
                }
                if (try wire.optionalString(f, "arguments")) |args| try slot.args.append(self.arena, args, model.Builder.max_arguments);
            }
        }
        if ((choice.object.get("finish_reason") orelse V.null) != .null) {
            const why = try string(choice, "finish_reason");
            if (!eq(why, "stop") and !eq(why, "tool_calls")) return error.Interrupted;
            self.stop = eq(why, "tool_calls");
        }
    }

    fn endChat(self: *Decoder) !void {
        const tools = self.stop orelse return error.Interrupted;
        if (tools and self.message.kind == .refusal) return error.Refused;
        var builder: model.Builder = .{};
        _ = try builder.push(self.arena, .{ .text = self.message.data.items });
        var count: usize = 0;
        for (self.chat, 0..) |slot, i| if (slot) |s| {
            if (i != count) return error.InvalidPosition;
            _ = try builder.push(self.arena, .{ .call = .{ .name = s.name.items, .arguments = s.args.data.items } });
            count += 1;
        };
        if (tools != (count != 0) or (!tools and self.message.data.items.len == 0)) return error.InvalidResponse;
        const origins = try self.arena.alloc(model.Origin, count);
        for (origins, 0..) |*origin, i| origin.* = .{ .protocol = .completions, .call_id = self.chat[i].?.id };
        self.result = (try builder.push(self.arena, .completed)).?;
        self.result.?.origins = origins;
        self.result.?.refused = self.message.kind == .refusal;
        self.result.?.usage = self.usage;
        self.result.?.context_tokens = self.context_tokens;
    }

    pub fn finish(self: *Decoder) !model.Response {
        if (self.failed) return error.Interrupted;
        self.failed = true;
        if (self.line.items.len != 0 or self.data.items.len != 0) return error.Interrupted;
        return self.result orelse error.Interrupted;
    }
};

const testing = std.testing;

test "interleaved tool arguments follow output positions, usage is cumulative" {
    var state = std.heap.ArenaAllocator.init(testing.allocator);
    defer state.deinit();
    var decoder: Decoder = .{ .arena = state.allocator(), .protocol = .completions };
    const data =
        \\data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"x","function":{"name":"gl","arguments":"{"}},{"index":0,"id":"x","function":{"name":"read","arguments":"{"}}]}}],"usage":{"prompt_tokens":10}}
        \\
        \\data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":null,"type":null,"function":{"name":"ob","arguments":"}"}}]}}],"usage":{"prompt_tokens":20}}
        \\
        \\data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"}"}}]},"finish_reason":"tool_calls"}]}
        \\
        \\data: {"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":3}}
        \\
        \\data: [DONE]
        \\
        \\
    ;
    for (data) |byte| try decoder.push(testing.allocator, &.{byte});
    const result = try decoder.finish();
    try testing.expectEqualStrings("read", result.calls[0].name);
    try testing.expectEqualStrings("glob", result.calls[1].name);
    try testing.expectEqualStrings("x", result.origins[0].call_id.?);
    try testing.expectEqualStrings("x", result.origins[1].call_id.?);
    try testing.expectEqual(20, result.usage.input.?);
    try testing.expectEqual(3, result.usage.output.?);
    try testing.expect(result.usage.cached == null);
    try testing.expectError(error.Interrupted, decoder.finish());
}

test "missing supplier identifiers do not prevent independent call pairing" {
    var state = std.heap.ArenaAllocator.init(testing.allocator);
    defer state.deinit();
    const a = state.allocator();
    const raw =
        \\{"status":"completed","output":[{"type":"function_call","name":"read","arguments":"{\"path\":\"a\"}"},{"type":"function_call","name":"read","arguments":"{\"path\":\"b\"}"}]}
    ;
    const result = try wire.decode(a, .responses, raw);
    const core = @import("thread.zig");
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const ticket = (try t.prompt(1, .{ .id = @fromBackingInt(1), .text = "run" }))[1].model.ticket;
    const batch = try t.step(.{ .now_ms = 2, .data = .{ .result = .{ .model_response = .{ .ticket = ticket, .value = result } } } });
    const first = batch[0].tool.ticket;
    const second = batch[1].tool.ticket;
    for ([_]core.Ticket{ second, first }) |id| {
        _ = try t.step(.{ .now_ms = 3, .data = .{ .result = .{ .tool_result = .{ .ticket = id, .value = .{ .outcome = .ok } } } } });
    }
    const encoded = try wire.encode(a, .completions, .{ .model = "another", .messages = t.history.items });
    const messages = try list(try wire.parseObject(a, encoded), "messages");
    const id1 = try string(messages[2], "tool_call_id");
    const id2 = try string(messages[4], "tool_call_id");
    try testing.expect(!eq(id1, id2));
    try testing.expectEqualStrings(id1, try string((try list(messages[1], "tool_calls"))[0], "id"));
    try testing.expectEqualStrings(id2, try string((try list(messages[3], "tool_calls"))[0], "id"));
    try testing.expect(t.history.items[1].call.origin.?.call_id == null);
}

test "fuzz arbitrary chunks of model SSE" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var state = std.heap.ArenaAllocator.init(testing.allocator);
            defer state.deinit();
            var buf: [4096]u8 = undefined;
            const data = buf[0..smith.slice(&buf)];
            for ([_]wire.Protocol{ .responses, .completions }) |proto| {
                var decoder: Decoder = .{ .protocol = proto, .arena = state.allocator() };
                try decoder.push(testing.allocator, "data: ");
                decoder.push(testing.allocator, data) catch continue;
                decoder.push(testing.allocator, "\n\n") catch continue;
                _ = decoder.finish() catch {};
            }
        }
    }.check, .{});
}

const mixed = [_][]const u8{
    \\{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","name":"read","call_id":"dup","arguments":""}}
    ,
    \\{"type":"response.output_item.added","output_index":1,"item":{"type":"message","role":"assistant","content":[]}}
    ,
    \\{"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","name":"read","call_id":"dup","arguments":""}}
    ,
    \\{"type":"response.content_part.added","output_index":1,"content_index":1,"part":{"type":"output_text","text":""}}
    ,
    \\{"type":"response.content_part.added","output_index":1,"content_index":0,"part":{"type":"output_text","text":""}}
    ,
    \\{"type":"response.output_text.delta","output_index":1,"content_index":1,"delta":"界"}
    ,
    \\{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"path\":"}
    ,
    \\{"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"世"}
    ,
    \\{"type":"response.output_item.done","output_index":2,"item":{"type":"function_call","name":"read","call_id":"dup","arguments":"{\"path\":\"b\"}"}}
    ,
    \\{"type":"response.output_item.done","output_index":1,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"世"},{"type":"output_text","text":"界!"}]}}
    ,
    \\{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","name":"read","call_id":"dup","arguments":"{\"path\":\"a\"}"}}
    ,
    \\{"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","name":"read","call_id":"dup","arguments":"{\"path\":\"a\"}"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"世"},{"type":"output_text","text":"界!"}]},{"type":"function_call","name":"read","call_id":"dup","arguments":"{\"path\":\"b\"}"}],"usage":{"input_tokens":20,"input_tokens_details":{"cached_tokens":7}}}}
    ,
};

test "one-byte SSE, snapshot and registered events preserve mixed positions through Thread" {
    var scratch = std.heap.ArenaAllocator.init(testing.allocator);
    defer scratch.deinit();
    const a = scratch.allocator();
    var decoder: Decoder = .{ .arena = a, .protocol = .responses };
    for (mixed) |event| {
        try decoder.push(testing.allocator, "data: ");
        for (event) |byte| try decoder.push(testing.allocator, &.{byte});
        try decoder.push(testing.allocator, "\r\r");
    }
    const Fake = struct {
        fn events(_: ?*anyopaque, _: Allocator, _: wire.Request) ![]const []const u8 {
            return &mixed;
        }
    };
    const binding: wire.Binding = .{ .name = "memory", .version = 1, .events = .{ .protocol = .responses, .generate = Fake.events } };
    const external = try wire.external(a, &.{binding}, "memory", 1, .{ .model = "fixture", .messages = &.{} });
    const snapshot = try wire.decodeValue(a, .responses, try field(try wire.parseObject(a, mixed[mixed.len - 1]), "response"));
    const response = try decoder.finish();
    for ([_]model.Response{ response, external, snapshot }) |result| {
        try testing.expectEqualStrings("世界!", result.text);
        try testing.expectEqual(1, result.items[0].index);
        try testing.expectEqualStrings("界!", result.items[0].parts[1].text);
        try testing.expectEqualStrings("dup", result.origins[0].call_id.?);
        try testing.expectEqualStrings("dup", result.origins[1].call_id.?);
        try testing.expectEqualStrings("{\"path\":\"a\"}", result.calls[0].arguments);
        try testing.expectEqualStrings("{\"path\":\"b\"}", result.calls[1].arguments);
        try testing.expectEqual(20, result.usage.input.?);
        try testing.expectEqual(7, result.usage.cached.?);
    }
    try testing.expectEqual(.external, external.origins[0].protocol);
    const core = @import("thread.zig");
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(10));
    defer t.deinit();
    const ticket = (try t.prompt(1, .{ .id = @fromBackingInt(1), .text = "check" }))[1].model.ticket;
    const effects = try t.step(.{ .now_ms = 2, .data = .{ .result = .{ .model_response = .{ .ticket = ticket, .value = response } } } });
    for ([_]core.Ticket{ effects[1].tool.ticket, effects[0].tool.ticket }) |key| {
        _ = try t.step(.{ .now_ms = 3, .data = .{ .result = .{ .tool_result = .{ .ticket = key, .value = .{ .outcome = .ok } } } } });
    }
    const encoded = try wire.encode(a, .responses, .{ .model = "fixture", .binding = t.active_model.bindingIdentity(), .messages = t.history.items });
    const input = try list(try wire.parseObject(a, encoded), "input");
    try testing.expectEqualStrings("function_call", try string(input[1], "type"));
    try testing.expectEqualStrings("assistant", try string(input[2], "role"));
    try testing.expectEqualStrings("function_call", try string(input[3], "type"));
    try testing.expectEqualStrings(try string(input[1], "call_id"), try string(input[4], "call_id"));
    try testing.expectEqualStrings(try string(input[3], "call_id"), try string(input[5], "call_id"));
    try testing.expect(!eq(try string(input[1], "call_id"), try string(input[3], "call_id")));
}

test "EOF and duplicate terminals invalidate the attempt including fully assembled calls" {
    var scratch = std.heap.ArenaAllocator.init(testing.allocator);
    defer scratch.deinit();
    var d: Decoder = .{ .arena = scratch.allocator(), .protocol = .responses };
    const terminal = mixed[mixed.len - 1];
    for (mixed[0 .. mixed.len - 1]) |frame| try d.pushEvent(testing.allocator, frame);
    try testing.expectError(error.Interrupted, d.finish());
    try testing.expectError(error.StreamClosed, d.pushEvent(testing.allocator, terminal));
    d = .{ .arena = scratch.allocator(), .protocol = .responses };
    for (mixed) |frame| try d.pushEvent(testing.allocator, frame);
    try testing.expectError(error.StreamClosed, d.pushEvent(testing.allocator, terminal));
    try testing.expectError(error.Interrupted, d.finish());
}

test "conflicting initial block, changed attempt ID and invalid positions fail closed" {
    var state = std.heap.ArenaAllocator.init(testing.allocator);
    defer state.deinit();
    const a = state.allocator();
    var d: Decoder = .{ .protocol = .responses, .arena = a };
    try d.pushEvent(testing.allocator,
        \\{"type":"response.output_item.added","output_index":0,"item":{"type":"message","content":[{"type":"output_text","text":"prefix"}]}}
    );
    try testing.expectError(error.SnapshotMismatch, d.pushEvent(testing.allocator,
        \\{"type":"response.output_item.done","output_index":0,"item":{"type":"message","content":[{"type":"output_text","text":"changed"}]}}
    ));
    d = .{ .protocol = .responses, .arena = a };
    try d.pushEvent(testing.allocator,
        \\{"type":"response.in_progress","response":{"id":"new","usage":{"input_tokens":10}}}
    );
    try testing.expectError(error.SnapshotMismatch, d.pushEvent(testing.allocator,
        \\{"type":"response.completed","response":{"id":"old","usage":{"input_tokens":20},"output":[]}}
    ));
    try testing.expectEqual(10, d.usage.input.?);
    d = .{ .protocol = .responses, .arena = a };
    try testing.expectError(error.UnknownItem, d.pushEvent(testing.allocator, mixed[5]));
    d = .{ .protocol = .responses, .arena = a };
    try testing.expectError(error.InvalidPosition, d.pushEvent(testing.allocator,
        \\{"type":"response.output_item.added","output_index":128}
    ));
}

test "failed attempts retain the latest usage without double counting" {
    var state = std.heap.ArenaAllocator.init(testing.allocator);
    defer state.deinit();
    var d: Decoder = .{ .protocol = .responses, .arena = state.allocator() };
    try d.pushEvent(testing.allocator,
        \\{"type":"response.in_progress","response":{"usage":{"input_tokens":10,"output_tokens":3}}}
    );
    try d.pushEvent(testing.allocator,
        \\{"type":"response.in_progress","response":{"usage":{"input_tokens":20}}}
    );
    try testing.expectError(error.Interrupted, d.pushEvent(testing.allocator,
        \\{"type":"response.incomplete","response":{"usage":{"input_tokens":20,"output_tokens_details":{"reasoning_tokens":2}}}}
    ));
    try testing.expectEqual(20, d.usage.input.?);
    try testing.expectEqual(3, d.usage.output.?);
    try testing.expectEqual(2, d.usage.reasoning.?);
    try testing.expect(d.usage.total == null);
    try testing.expectError(error.Interrupted, d.finish());
}

test "a terminal usage frame may repeat the finish reason but cannot add output" {
    const initial =
        \\data: {"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]}
        \\
        \\
    ;
    const tail =
        \\data: {"choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":3}}
        \\
        \\
    ;
    var state = std.heap.ArenaAllocator.init(testing.allocator);
    defer state.deinit();
    var decoder: Decoder = .{ .arena = state.allocator(), .protocol = .completions };
    try decoder.push(testing.allocator, initial ++ tail ++ "data: [DONE]\n\n");
    const result = try decoder.finish();
    try testing.expectEqualStrings("done", result.text);
    try testing.expectEqual(11, result.usage.input.?);
    try testing.expectEqual(3, result.usage.output.?);
    for ([_][]const u8{
        tail ++ tail,
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"late\"},\"finish_reason\":\"stop\"}],\"usage\":{\"total_tokens\":4}}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"total_tokens\":4}}\n\n",
    }) |invalid| {
        var bad: Decoder = .{ .arena = state.allocator(), .protocol = .completions };
        try bad.push(testing.allocator, initial);
        try testing.expectError(error.InvalidResponse, bad.push(testing.allocator, invalid));
    }
}

test "private reasoning is checked separately from summaries and never emitted" {
    const events = [_][]const u8{
        \\{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","summary":[]}}
        ,
        \\{"type":"response.content_part.added","output_index":0,"content_index":0,"part":{"type":"reasoning_text","text":""}}
        ,
        \\{"type":"response.reasoning_text.delta","output_index":0,"content_index":0,"delta":"private-fixture"}
        ,
        \\{"type":"response.reasoning_summary_part.added","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":"visible"}}
        ,
        \\{"type":"response.reasoning_text.done","output_index":0,"content_index":0,"text":"private-fixture"}
        ,
        \\{"type":"response.content_part.done","output_index":0,"content_index":0,"part":{"type":"reasoning_text","text":"private-fixture"}}
        ,
        \\{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","content":[{"type":"reasoning_text","text":"private-fixture"}],"summary":[{"type":"summary_text","text":"visible"}]}}
        ,
        \\{"type":"response.output_item.added","output_index":1,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}}
        ,
        \\{"type":"response.output_item.done","output_index":1,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}}
        ,
        \\{"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning","content":[{"type":"reasoning_text","text":"private-fixture"}],"summary":[{"type":"summary_text","text":"visible"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]}}
        ,
    };
    var state = std.heap.ArenaAllocator.init(testing.allocator);
    defer state.deinit();
    const a = state.allocator();
    const Sink = struct {
        fn observe(_: *anyopaque, _: []const u8) !void {
            return error.UnexpectedProgress;
        }
    };
    var decoder: Decoder = .{ .arena = a, .protocol = .responses, .observer = .{ .context = &state, .text = Sink.observe } };
    for (events) |event| try decoder.pushEvent(testing.allocator, event);
    const result = try decoder.finish();
    try testing.expectEqualStrings("ok", result.text);
    try testing.expectEqualStrings("visible", result.items[0].parts[0].text);
    const serialized = try std.json.Stringify.valueAlloc(a, result, .{});
    try testing.expect(std.mem.indexOf(u8, serialized, "private-fixture") == null);
    var conflict: Decoder = .{ .arena = a, .protocol = .responses };
    for (events[0..3]) |event| try conflict.pushEvent(testing.allocator, event);
    try testing.expectError(error.SnapshotMismatch, conflict.pushEvent(testing.allocator,
        \\{"type":"response.reasoning_text.done","output_index":0,"content_index":0,"text":"conflict"}
    ));
    try testing.expectError(error.Interrupted, conflict.finish());
}
