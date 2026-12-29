//! Provider-neutral requests are projected anew on each stateless HTTP attempt.
const std = @import("std");
const model = @import("../model.zig");
const msg = @import("../message.zig");
const images = @import("images.zig");
const stream = @import("stream.zig");
const ids = @import("../ids.zig");
const json = std.json;
const Allocator = std.mem.Allocator;
const V = json.Value;
const eq = std.mem.eql;
pub const Protocol = model.Protocol;
pub const max_response = 4 * 1024 * 1024;
pub const max_arguments = 256 * 1024;
pub const max_bytes = 1024 * 1024;
pub const max_calls = 32;
pub const max_name = 128;

pub const Fragment = union(enum) {
    began: stream.Begin,
    delta: stream.Delta,
    ended: stream.End,
};

pub const Observer = struct {
    /// Providers use one delivery mode per response. The typed path carries
    /// positions and call arguments. Only public text goes to the text sink.
    fragment: ?*const fn (*anyopaque, Fragment) anyerror!void = null,

    context: *anyopaque,
    text: *const fn (*anyopaque, []const u8) anyerror!void,

    pub fn emit(self: Observer, value: Fragment) !void {
        if (self.fragment) |send| try send(self.context, value);
    }
};

/// An external implementation supplies its own one-attempt transport.
pub const Provider = struct {
    id: []const u8,
    context: *anyopaque,
    generate_fn: *const fn (*anyopaque, Allocator, stream.Request, ?Observer) anyerror!stream.Finished,

    pub fn generate(self: Provider, a: Allocator, req: stream.Request, observer: ?Observer) !stream.Finished {
        if (!eq(u8, self.id, req.model.provider)) return error.ProviderMismatch;
        return self.generate_fn(self.context, a, req, observer);
    }
};

pub fn endpoint(a: Allocator, base: []const u8, protocol: Protocol) ![]const u8 {
    if (base.len == 0 or base.len > 4096 or std.mem.findAny(u8, base, "?#@\r\n") != null) return error.InvalidEndpoint;
    const clean = std.mem.trimEnd(u8, base, "/");
    const suffix: []const u8 = switch (protocol) {
        .responses => "/responses",
        .completions => "/chat/completions",
        .messages => if (std.mem.endsWith(u8, clean, "/v1")) "/messages" else "/v1/messages",
    };
    if (std.mem.endsWith(u8, clean, suffix)) return clean;
    return std.mem.concat(a, u8, &.{ clean, suffix });
}

fn callId(a: Allocator, id: ids.CallId) ![]const u8 {
    return std.fmt.allocPrint(a, "call_{d}", .{@backingInt(id)});
}

fn render(a: Allocator, blocks: []const msg.Content, notes: []const msg.Diagnostic) ![]const u8 {
    var out: std.ArrayList(u8) = .empty;
    for (blocks) |block| switch (block) {
        .text => |t| try out.appendSlice(a, t.text),
        .image => return error.ImageUnavailable,
    };
    for (notes) |d| try out.print(a, "\n[{s}] {s}", .{ @tagName(d.severity), d.message });
    return out.items;
}

fn writeAssistant(a: Allocator, w: *json.Stringify, protocol: Protocol, m: msg.AssistantMessage) !void {
    var text: std.ArrayList(u8) = .empty;
    var calls: usize = 0;
    if (protocol == .messages) {
        try w.beginObject();
        try w.objectField("role");
        try w.write("assistant");
        try w.objectField("content");
        try w.beginArray();
    }
    for (m.content) |block| switch (block) {
        .reasoning => continue,
        .text => |t| switch (protocol) {
            .responses => try w.write(.{ .role = "assistant", .content = t.text }),
            .messages => try w.write(.{ .type = "text", .text = t.text }),
            .completions => try text.appendSlice(a, t.text),
        },
        .tool_call => |c| {
            calls += 1;
            switch (protocol) {
                .responses => try w.write(.{ .type = "function_call", .call_id = try callId(a, c.id), .name = c.name, .arguments = try json.Stringify.valueAlloc(a, c.arguments, .{}) }),
                .messages => try w.write(.{ .type = "tool_use", .id = try callId(a, c.id), .name = c.name, .input = c.arguments }),
                .completions => {},
            }
        },
    };
    if (protocol == .messages) {
        try w.endArray();
        try w.endObject();
    } else if (protocol == .completions) {
        try w.beginObject();
        try w.objectField("role");
        try w.write("assistant");
        try w.objectField("content");
        try w.write(text.items);
        if (calls != 0) {
            try w.objectField("tool_calls");
            try w.beginArray();
            for (m.content) |block| if (block == .tool_call) {
                const c = block.tool_call;
                try w.write(.{ .id = try callId(a, c.id), .type = "function", .function = .{ .name = c.name, .arguments = try json.Stringify.valueAlloc(a, c.arguments, .{}) } });
            };
            try w.endArray();
        }
        try w.endObject();
    }
}

pub fn encode(a: Allocator, def: model.ModelDefinition, protocol: Protocol, req: stream.Request, streaming: bool) ![]const u8 {
    return encodeWithImages(a, def, protocol, req, streaming, null);
}

pub fn encodeWithImages(a: Allocator, def: model.ModelDefinition, protocol: Protocol, req: stream.Request, streaming: bool, resolver: ?images.Resolver) ![]const u8 {
    var media = images.Projection{ .source = if (def.image_input) resolver else null };
    if (!eq(u8, def.id, req.model.id)) return error.UnknownModel;
    if (def.context_window == 0 or def.max_output_tokens == 0 or req.options.max_output_tokens == 0) return error.InvalidLimits;
    if (!def.tools and req.tools.len != 0) return error.UnsupportedTools;
    var buf = std.Io.Writer.Allocating.init(a);
    defer buf.deinit();
    var w: json.Stringify = .{ .writer = &buf.writer };
    try w.beginObject();
    try w.objectField("model");
    try w.write(req.model.id);
    try w.objectField("stream");
    try w.write(streaming);
    switch (protocol) {
        .responses => {
            try w.objectField("store");
            try w.write(false);
            try w.objectField("instructions");
            try w.write(req.instructions);
        },
        .messages => {
            try w.objectField("system");
            try w.write(req.instructions);
        },
        .completions => if (streaming) {
            try w.objectField("stream_options");
            try w.write(.{ .include_usage = true });
        },
    }
    if (req.options.reasoning) |effort| {
        if (!def.reasoning or protocol == .messages) return error.UnsupportedReasoning;
        const name: []const u8 = if (effort == .off) "none" else @tagName(effort);
        if (protocol == .responses) {
            try w.objectField("reasoning");
            try w.write(.{ .effort = name });
        } else {
            try w.objectField("reasoning_effort");
            try w.write(name);
        }
    }
    if (req.tools.len > 0) {
        try w.objectField("tools");
        try w.beginArray();
        for (req.tools) |tool| switch (protocol) {
            .responses => try w.write(.{ .type = "function", .name = tool.name, .description = tool.description, .parameters = tool.input_schema, .strict = false }),
            .completions => try w.write(.{ .type = "function", .function = .{ .name = tool.name, .description = tool.description, .parameters = tool.input_schema } }),
            .messages => try w.write(.{ .name = tool.name, .description = tool.description, .input_schema = tool.input_schema }),
        };
        try w.endArray();
    }
    try w.objectField(if (protocol == .responses) "input" else "messages");
    try w.beginArray();
    if (protocol == .completions) try w.write(.{ .role = "system", .content = req.instructions });
    var expected: std.ArrayList(ids.CallId) = .empty;
    var cursor: usize = 0;
    var anthropic_group = false;
    const context = @import("../context.zig");
    var base_tokens: u64 = 0;
    var base_bytes: usize = 0;
    var base_media: usize = 0;
    for (req.items, 0..) |item, i| {
        if (req.measured_after == i and i > 0 and req.items[i - 1] == .assistant) {
            if (context.measured(req.items[i - 1].assistant.usage orelse .{})) |measured| {
                base_tokens = measured;
                base_bytes = buf.written().len - media.bytes;
                base_media = media.tokens;
            }
        }
        if (buf.written().len > 16 * 1024 * 1024) return error.RequestTooLarge;
        if (item != .tool_result and cursor != expected.items.len) return error.UnpairedCall;
        if (item == .assistant and anthropic_group) {
            try w.endArray();
            try w.endObject();
            anthropic_group = false;
        }
        if (protocol == .messages and (item == .tool_result or item == .user) and !anthropic_group) {
            try w.beginObject();
            try w.objectField("role");
            try w.write("user");
            try w.objectField("content");
            try w.beginArray();
            anthropic_group = true;
        }
        switch (item) {
            .system => return error.InvalidRequest,
            .user => |u| {
                if (images.contains(u.content)) {
                    if (protocol != .messages) {
                        try w.beginObject();
                        try w.objectField("role");
                        try w.write("user");
                        try w.objectField("content");
                        try w.beginArray();
                    }
                    try media.write(a, &w, protocol, u.content);
                    if (protocol != .messages) {
                        try w.endArray();
                        try w.endObject();
                    }
                } else if (protocol == .messages) try w.write(.{ .type = "text", .text = try render(a, u.content, &.{}) }) else try w.write(.{ .role = "user", .content = try render(a, u.content, &.{}) });
            },
            .assistant => |m| {
                for (m.content) |block| if (block == .tool_call) try expected.append(a, block.tool_call.id);
                try writeAssistant(a, &w, protocol, m);
            },
            .tool_result => |r| {
                if (cursor >= expected.items.len or r.call_id != expected.items[cursor]) return error.UnpairedCall;
                cursor += 1;
                const link = try callId(a, r.call_id);
                if (images.contains(r.content)) {
                    if (protocol == .completions) return error.UnsupportedToolImage;
                    try w.beginObject();
                    try w.objectField("type");
                    try w.write(if (protocol == .messages) "tool_result" else "function_call_output");
                    try w.objectField(if (protocol == .messages) "tool_use_id" else "call_id");
                    try w.write(link);
                    if (protocol == .messages) {
                        try w.objectField("is_error");
                        try w.write(r.status != .completed);
                    }
                    try w.objectField(if (protocol == .messages) "content" else "output");
                    try w.beginArray();
                    try media.write(a, &w, protocol, r.content);
                    if (r.status != .completed or r.diagnostics.len != 0) try w.write(.{
                        .type = if (protocol == .messages) @as([]const u8, "text") else "input_text",
                        .text = try std.fmt.allocPrint(a, "[{s}] {s}", .{ @tagName(r.status), try render(a, &.{}, r.diagnostics) }),
                    });
                    try w.endArray();
                    try w.endObject();
                    continue;
                }
                const raw = try render(a, r.content, r.diagnostics);
                const output = if (r.status == .completed) raw else try std.fmt.allocPrint(a, "[{s}] {s}", .{ @tagName(r.status), raw });
                switch (protocol) {
                    .responses => try w.write(.{ .type = "function_call_output", .call_id = link, .output = output }),
                    .completions => try w.write(.{ .role = "tool", .tool_call_id = link, .content = output }),
                    .messages => try w.write(.{ .type = "tool_result", .tool_use_id = link, .content = output, .is_error = r.status != .completed }),
                }
            },
        }
    }
    if (req.purpose == .summary) {
        // A transcript ending in an assistant reply can be treated as a prefill.
        // This instruction exists only on the wire and never enters history.
        if (req.tools.len != 0) return error.InvalidRequest;
        const task = "Summarize the preceding history now. Return only the Markdown handoff.";
        if (anthropic_group) try w.write(.{ .type = "text", .text = task }) else try w.write(.{ .role = "user", .content = task });
    }
    if (anthropic_group) {
        try w.endArray();
        try w.endObject();
    }
    if (cursor != expected.items.len) return error.UnpairedCall;
    try w.endArray();
    const estimated = base_tokens +| ((buf.written().len - media.bytes - base_bytes + 3) / 4 + (media.tokens - base_media));
    const budget: context.Budget = .{ .window = def.context_window, .maximum = def.max_output_tokens, .explicit = req.options.max_output_tokens };
    const cap = try budget.output(estimated, protocol);
    if (cap != 0) {
        try w.objectField(switch (protocol) {
            .responses => "max_output_tokens",
            .completions => "max_completion_tokens",
            .messages => "max_tokens",
        });
        try w.write(cap);
    }
    try w.endObject();
    if (buf.written().len > 16 * 1024 * 1024) return error.RequestTooLarge;
    return buf.toOwnedSlice();
}
pub fn field(obj: V, key: []const u8) !V {
    if (obj != .object) return error.InvalidResponse;
    return obj.object.get(key) orelse error.InvalidResponse;
}
pub fn string(obj: V, key: []const u8) ![]const u8 {
    const value = try field(obj, key);
    if (value != .string) return error.InvalidResponse;
    return value.string;
}
pub fn list(obj: V, key: []const u8) ![]const V {
    const value = try field(obj, key);
    if (value != .array) return error.InvalidResponse;
    return value.array.items;
}
pub fn parseEnvelope(a: Allocator, bytes: []const u8) !V {
    if (bytes.len > max_response) return error.ResponseTooLarge;
    var scan = json.Scanner.initCompleteInput(a, bytes);
    defer scan.deinit();
    var tokens: usize = 0;
    while (try scan.next() != .end_of_document) {
        tokens += 1;
        if (scan.stackHeight() > 32 or tokens > 65536) return error.ResponseTooLarge;
    }
    const root = try json.parseFromSliceLeaky(V, a, bytes, .{});
    if (root != .object) return error.InvalidResponse;
    return root;
}

pub fn optionalString(obj: V, key: []const u8) !?[]const u8 {
    if (obj != .object) return error.InvalidResponse;
    if ((obj.object.get(key) orelse V.null) == .null) return null;
    return try string(obj, key);
}

fn amount(obj: V, key: []const u8) !?u64 {
    if (obj == .null) return null;
    if (obj != .object) return error.InvalidUsage;
    const n = obj.object.get(key) orelse return null;
    if (n == .null) return null;
    if (n != .integer or n.integer < 0) return error.InvalidUsage;
    return @intCast(n.integer);
}

pub fn usage(root: V, proto: Protocol) !model.Usage {
    const u = root.object.get("usage") orelse return .{};
    if (u == .null) return .{};
    if (u != .object) return error.InvalidUsage;
    const chat = proto == .completions;
    const input = u.object.get(if (chat) "prompt_tokens_details" else "input_tokens_details") orelse V.null;
    const output = u.object.get(if (chat) "completion_tokens_details" else "output_tokens_details") orelse V.null;
    var out: model.Usage = .{
        .input = try amount(u, if (chat) "prompt_tokens" else "input_tokens"),
        .output = try amount(u, if (chat) "completion_tokens" else "output_tokens"),
        .cache_read = if (proto == .messages) try amount(u, "cache_read_input_tokens") else try amount(input, "cached_tokens"),
        .cache_write = if (proto == .messages) try amount(u, "cache_creation_input_tokens") else try amount(input, "cache_write_tokens"),
        .reasoning = try amount(output, "reasoning_tokens"),
        .total = try amount(u, "total_tokens"),
    };
    if (proto != .messages) if (out.input) |full| {
        const cached = try std.math.add(u64, out.cache_read orelse 0, out.cache_write orelse 0);
        if (cached > full) return error.InvalidUsage;
        out.input = full - cached;
    };
    if (out.reasoning != null and out.output != null and out.reasoning.? > out.output.?) return error.InvalidUsage;
    if (u.object.get("cost")) |c| if (c != .null) {
        const price: f64 = switch (c) {
            .float => c.float,
            .integer => @floatFromInt(c.integer),
            else => return error.InvalidUsage,
        };
        if (price < 0 or !std.math.isFinite(price)) return error.InvalidUsage;
        out.cost = .{ .source = .provider, .total = price };
    };
    return out;
}

pub fn appendCall(a: Allocator, blocks: *std.ArrayList(msg.AssistantContent), name: []const u8, raw: []const u8) !void {
    if (name.len == 0 or name.len > max_name or raw.len > max_arguments) return error.InvalidCall;
    try @import("../message/wire.zig").checkJsonBounds(a, raw, max_arguments, 16384);
    const args = try json.parseFromSliceLeaky(V, a, raw, .{ .parse_numbers = false, .allocate = .alloc_always });
    if (args != .object) return error.InvalidCall;
    // Temporary positions are replaced by the Thread's shared ID sequence.
    try blocks.append(a, .{ .tool_call = .{ .id = @fromBackingInt(blocks.items.len + 1), .name = try a.dupe(u8, name), .arguments = args } });
}

pub fn decode(a: Allocator, proto: Protocol, bytes: []const u8) !stream.Finished {
    return decodeValue(a, proto, try parseEnvelope(a, bytes));
}

pub fn decodeValue(a: Allocator, proto: Protocol, root: V) !stream.Finished {
    if (root != .object or (root.object.get("error") orelse V.null) != .null) return error.ProviderFailed;
    var blocks: std.ArrayList(msg.AssistantContent) = .empty;
    var refused = false;
    var calls: usize = 0;
    switch (proto) {
        .responses => {
            if (!eq(u8, try string(root, "status"), "completed")) return error.Truncated;
            const items = try list(root, "output");
            if (items.len > 128) return error.TooManyItems;
            for (items) |item| {
                const kind = try string(item, "type");
                if (try optionalString(item, "status")) |status| if (!eq(u8, status, "completed")) return error.Truncated;
                if (eq(u8, kind, "function_call")) {
                    try appendCall(a, &blocks, try string(item, "name"), try string(item, "arguments"));
                    calls += 1;
                } else if (eq(u8, kind, "message") or eq(u8, kind, "reasoning")) {
                    const reasoning = eq(u8, kind, "reasoning");
                    if (reasoning and !item.object.contains("summary")) continue;
                    if (!reasoning and !eq(u8, try string(item, "role"), "assistant")) return error.InvalidResponse;
                    const parts = try list(item, if (reasoning) "summary" else "content");
                    if (parts.len > 64) return error.TooManyParts;
                    for (parts) |part| {
                        const ty = try string(part, "type");
                        if (reasoning) {
                            if (!eq(u8, ty, "summary_text")) return error.InvalidResponse;
                            try blocks.append(a, .{ .reasoning = .{ .text = try a.dupe(u8, try string(part, "text")) } });
                        } else {
                            const refusal = eq(u8, ty, "refusal");
                            if (!refusal and !eq(u8, ty, "output_text")) return error.InvalidResponse;
                            refused = refused or refusal;
                            try blocks.append(a, .{ .text = .{ .text = try a.dupe(u8, try string(part, if (refusal) "refusal" else "text")) } });
                        }
                    }
                } else return error.UnsupportedItem;
            }
        },
        .completions => {
            const choices = try list(root, "choices");
            if (choices.len != 1) return error.InvalidResponse;
            const choice = choices[0];
            const reason = try string(choice, "finish_reason");
            const tools = eq(u8, reason, "tool_calls");
            if (!tools and !eq(u8, reason, "stop")) return error.Truncated;
            const message = try field(choice, "message");
            if (!eq(u8, try string(message, "role"), "assistant")) return error.InvalidResponse;
            if (try optionalString(message, "refusal")) |t| {
                refused = true;
                try blocks.append(a, .{ .text = .{ .text = try a.dupe(u8, t) } });
            }
            if (try optionalString(message, "content")) |t| if (t.len != 0) try blocks.append(a, .{ .text = .{ .text = try a.dupe(u8, t) } });
            if ((message.object.get("tool_calls") orelse V.null) != .null) {
                for (try list(message, "tool_calls")) |item| {
                    if (!eq(u8, try string(item, "type"), "function")) return error.InvalidCall;
                    const f = try field(item, "function");
                    try appendCall(a, &blocks, try string(f, "name"), try string(f, "arguments"));
                    calls += 1;
                }
            }
            if (tools != (calls != 0)) return error.InvalidResponse;
        },
        .messages => return @import("messages.zig").decode(a, root),
    }
    if (blocks.items.len == 0 or blocks.items.len > 128 or calls > max_calls or (refused and calls != 0)) return error.InvalidResponse;
    return .{ .content = blocks.items, .refused = refused, .usage = try usage(root, proto) };
}
