//! Wire adapters. Request and response storage belongs to the caller's arena.
const std = @import("std");
const core = @import("thread.zig");
const model = @import("model.zig");
const Allocator = std.mem.Allocator;
const json = std.json;
const V = json.Value;
const eq = std.mem.eql;
pub const Protocol = enum { responses, completions };
pub const Request = struct {
    model: []const u8,
    messages: []const core.Message,
    instructions: []const u8 = "",
    reasoning: ?[]const u8 = null,
    tools: ?core.ToolSet = null,
    stream: bool = false,
    binding: ?[32]u8 = null,
};
pub const Binding = struct {
    name: []const u8,
    version: u32,
    context: ?*anyopaque = null,
    generate: ?*const fn (?*anyopaque, Allocator, Request) anyerror![]const model.Event = null,
    /// Unframed provider events use the same positional validator as HTTP.
    /// Chat streams include the final [DONE] marker.
    events: ?struct {
        protocol: Protocol,
        generate: *const fn (?*anyopaque, Allocator, Request) anyerror![]const []const u8,
    } = null,
};

pub fn external(arena: Allocator, bindings: []const Binding, name: []const u8, version: u32, req: Request) !model.Response {
    var attempt: model.Usage = .{};
    return externalWithUsage(arena, arena, bindings, name, version, req, &attempt);
}

/// Supply a reclaiming allocator for event scratch space on long streams.
/// The caller receives known usage even when the provider stops early.
pub fn externalWithUsage(gpa: Allocator, arena: Allocator, bindings: []const Binding, name: []const u8, version: u32, req: Request, attempt: *model.Usage) !model.Response {
    attempt.* = .{};
    if (bindings.len > 128) return error.TooManyBindings;
    var selected: ?Binding = null;
    for (bindings, 0..) |binding, i| {
        if ((binding.generate == null) == (binding.events == null) or binding.name.len == 0 or binding.name.len > 128 or !std.unicode.utf8ValidateSlice(binding.name) or binding.version == 0 or std.meta.stringToEnum(Protocol, binding.name) != null) return error.InvalidBinding;
        for (bindings[0..i]) |previous| if (eq(u8, binding.name, previous.name)) return error.DuplicateBinding;
        if (eq(u8, name, binding.name)) selected = binding;
    }
    const b = selected orelse return error.MissingBinding;
    if (version != b.version) return error.BindingMismatch;
    const messages = try arena.dupe(core.Message, req.messages);
    for (messages) |*message| {
        if (message.* == .reply and (req.binding == null or !eq(u8, &req.binding.?, &message.reply.binding)))
            message.* = .{ .assistant = message.reply.text };
        if (message.* == .call) message.call.origin = null;
    }
    var projected = req;
    projected.messages = messages;
    if (b.events) |stream| {
        var decoder: @import("stream.zig").Decoder = .{ .arena = arena, .protocol = stream.protocol };
        defer attempt.* = decoder.usage;
        const frames = try stream.generate(b.context, arena, projected);
        if (frames.len > 65536) return error.TooManyEvents;
        for (frames) |frame| try decoder.pushEvent(gpa, frame);
        var result = try decoder.finish();
        const origins = try arena.dupe(model.Origin, result.origins);
        for (origins) |*origin| origin.protocol = .external;
        result.origins = origins;
        return result;
    }
    const events = try b.generate.?(b.context, arena, projected);
    if (events.len > 65536) return error.TooManyEvents;
    var builder: model.Builder = .{};
    defer attempt.* = builder.usage;
    for (events, 0..) |event, i| {
        if (try builder.push(arena, event)) |response| {
            if (i + 1 != events.len) return error.TrailingEvents;
            if (response.text.len == 0 and response.calls.len == 0) return error.EmptyResponse;
            var result = response;
            const origins = try arena.alloc(model.Origin, response.calls.len);
            @memset(origins, .{ .protocol = .external });
            result.origins = origins;
            return result;
        }
    }
    return error.Interrupted;
}

fn schema(arena: Allocator, comptime Args: type) !V {
    var properties: V = .{ .object = .empty };
    var required: V = .{ .array = json.Array.init(arena) };
    const info = @typeInfo(Args).@"struct";
    inline for (info.field_names, info.field_types, info.field_attrs) |name, T, attrs| {
        var spec: V = .{ .object = .empty };
        const kind = if (T == []const u8) "string" else if (T == bool) "boolean" else "integer";
        try spec.object.put(arena, "type", .{ .string = kind });
        try properties.object.put(arena, name, spec);
        if (attrs.defaultValue(T) == null) try required.array.append(.{ .string = name });
    }
    var result: V = .{ .object = .empty };
    try result.object.put(arena, "type", .{ .string = "object" });
    try result.object.put(arena, "properties", properties);
    try result.object.put(arena, "required", required);
    try result.object.put(arena, "additionalProperties", .{ .bool = false });
    return result;
}

fn toolList(arena: Allocator, j: *json.Stringify, proto: Protocol, tools: core.ToolSet) !void {
    const descriptions = [_][]const u8{
        "Read a file and its version. Lines start at 1.",
        "Write content using the read version, or 0 to create a file.",
        "Replace exactly one occurrence of old with new using the read version.",
        "Search text files by pattern.",
        "Find paths matching a glob.",
        "Run a shell command.",
        "Run async JavaScript. Await tools.read({path}) and use structuredContent. Return explicit output.",
    };
    try j.objectField("tools");
    try j.beginArray();
    inline for (@typeInfo(core.Action).@"union".field_names, @typeInfo(core.Action).@"union".field_types, 0..) |name, Args, i| {
        if (comptime eq(u8, name, "external")) continue;
        if (@field(tools, name)) {
            const f = .{ .name = name, .description = descriptions[i], .parameters = try schema(arena, Args), .strict = false };
            if (proto == .responses) try j.write(.{ .type = "function", .name = f.name, .description = f.description, .parameters = f.parameters, .strict = false }) else try j.write(.{ .type = "function", .function = f });
        }
    }
    try j.endArray();
}

fn writeCall(arena: Allocator, j: *json.Stringify, responses: bool, message: core.Message) !void {
    const call = message.call;
    const id = try std.fmt.allocPrint(arena, "c{d}", .{@backingInt(call.id)});
    const args = switch (call.action) {
        .external => return error.InvalidTool,
        inline else => |arg| try json.Stringify.valueAlloc(arena, arg, .{}),
    };
    const name = @tagName(call.action);
    if (responses) try j.write(.{ .type = "function_call", .call_id = id, .name = name, .arguments = args }) else try j.write(.{ .role = "assistant", .tool_calls = .{.{ .id = id, .type = "function", .function = .{ .name = name, .arguments = args } }} });
}

pub fn encode(arena: Allocator, proto: Protocol, req: Request) ![]const u8 {
    var buf = std.Io.Writer.Allocating.init(arena);
    var j: json.Stringify = .{ .writer = &buf.writer };
    const responses = proto == .responses;
    try j.beginObject();
    if (req.stream) {
        try j.objectField("stream");
        try j.write(true);
        if (!responses) {
            try j.objectField("stream_options");
            try j.write(.{ .include_usage = true });
        }
    }
    try j.objectField("model");
    try j.write(req.model);
    if (responses) {
        try j.objectField("store");
        try j.write(false);
    }
    if (req.reasoning) |effort| {
        if (responses) {
            try j.objectField("include");
            try j.write(.{"reasoning.encrypted_content"});
        }
        try j.objectField(if (responses) "reasoning" else "reasoning_effort");
        if (responses) try j.write(.{ .effort = effort }) else try j.write(effort);
    }
    if (req.tools) |tools| try toolList(arena, &j, proto, tools);
    try j.objectField(if (responses) "input" else "messages");
    try j.beginArray();
    if (req.instructions.len != 0) try j.write(.{ .role = "system", .content = req.instructions });
    var pending: ?core.OperationId = null;
    var emitted: usize = 0;
    for (req.messages, 0..) |message, pos| {
        if (pending != null and message != .result) return error.UnpairedCall;
        switch (message) {
            .user => |input| {
                if (input.pipe_offset) |offset| {
                    if (offset >= input.text.len or input.text[offset] != '\n') return error.InvalidPipeOffset;
                    const Part = struct { type: []const u8, text: []const u8 };
                    const kind = if (responses) "input_text" else "text";
                    const parts = [_]Part{ .{ .type = kind, .text = input.text[0..offset] }, .{ .type = kind, .text = input.text[offset + 1 ..] } };
                    try j.write(.{ .role = "user", .content = parts[@intFromBool(offset == 0)..] });
                } else try j.write(.{ .role = "user", .content = input.text });
            },
            .assistant => |text| if (text.len > 0) try j.write(.{ .role = "assistant", .content = text }),
            .reply => |reply| {
                const compatible = responses and req.binding != null and eq(u8, &req.binding.?, &reply.binding);
                if (compatible) {
                    // Reply stores non-call items at their original positions.
                    // Fill gaps from the immediately following paired batch.
                    var position: usize = 0;
                    for (reply.items) |item| {
                        if (item.index >= 128 or item.index < position) return error.InvalidPosition;
                        while (position < item.index) : (position += 1) {
                            const at = pos + 1 + emitted * 2;
                            if (emitted >= model.Builder.max_calls or at + 1 >= req.messages.len or req.messages[at] != .call or req.messages[at + 1] != .result or
                                (emitted != 0 and req.messages[at - 1].result.batch_end)) return error.UnpairedCall;
                            try writeCall(arena, &j, true, req.messages[at]);
                            emitted += 1;
                        }
                        position += 1;
                        switch (item.kind) {
                            .reasoning => {
                                const encrypted = item.encrypted_content orelse continue;
                                try j.beginObject();
                                try j.objectField("type");
                                try j.write("reasoning");
                                if (item.id) |id| {
                                    try j.objectField("id");
                                    try j.write(id);
                                }
                                try j.objectField("encrypted_content");
                                try j.write(encrypted);
                                try j.objectField("summary");
                                try j.beginArray();
                                for (item.parts) |part| try j.write(.{ .type = "summary_text", .text = part.text });
                                try j.endArray();
                                try j.endObject();
                            },
                            .message => {
                                try j.beginObject();
                                try j.objectField("role");
                                try j.write("assistant");
                                try j.objectField("content");
                                try j.beginArray();
                                for (item.parts) |part| {
                                    if (part.kind == .refusal) try j.write(.{ .type = "refusal", .refusal = part.text }) else try j.write(.{ .type = "output_text", .text = part.text, .annotations = [_]u32{} });
                                }
                                try j.endArray();
                                try j.endObject();
                            },
                        }
                    }
                    // Any trailing calls from the same output must precede
                    // its first tool result as well.
                    while (emitted > 0 and !req.messages[pos + emitted * 2].result.batch_end) {
                        const at = pos + 1 + emitted * 2;
                        if (emitted >= model.Builder.max_calls or at + 1 >= req.messages.len or
                            req.messages[at] != .call or req.messages[at + 1] != .result) return error.UnpairedCall;
                        try writeCall(arena, &j, true, req.messages[at]);
                        emitted += 1;
                    }
                } else if (reply.text.len != 0) try j.write(.{ .role = "assistant", .content = reply.text });
            },
            .call => |call| {
                pending = call.id;
                if (emitted != 0) {
                    emitted -= 1;
                } else try writeCall(arena, &j, responses, message);
            },
            .result => |result| {
                if (pending != result.id) return error.UnpairedCall;
                pending = null;
                const id = try std.fmt.allocPrint(arena, "c{d}", .{@backingInt(result.id)});
                var value = result.value;
                const attachment = value.image;
                value.image = null;
                const output = try json.Stringify.valueAlloc(arena, value, .{ .emit_null_optional_fields = false });
                if (responses) try j.write(.{ .type = "function_call_output", .call_id = id, .output = output }) else try j.write(.{ .role = "tool", .tool_call_id = id, .content = output });
                if (attachment) |img| {
                    const b64 = std.base64.standard.Encoder;
                    const data = b64.encode(try arena.alloc(u8, b64.calcSize(img.data.len)), img.data);
                    const url = try std.fmt.allocPrint(arena, "data:{s};base64,{s}", .{ img.format.mimeType(), data });
                    if (responses) try j.write(.{ .role = "user", .content = .{.{ .type = "input_image", .image_url = url }} }) else try j.write(.{ .role = "user", .content = .{.{ .type = "image_url", .image_url = .{ .url = url } }} });
                }
            },
        }
        if (buf.written().len > 16 * 1024 * 1024) return error.RequestTooLarge;
    }
    if (pending != null or emitted != 0) return error.UnpairedCall;
    try j.endArray();
    try j.endObject();
    return buf.written();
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
fn appendCall(a: Allocator, builder: *model.Builder, item: V) !void {
    _ = try builder.push(a, .{ .call = .{ .name = try string(item, "name"), .arguments = try string(item, "arguments") } });
}

pub const max_response = 4 * 1024 * 1024;
pub fn decode(a: Allocator, proto: Protocol, bytes: []const u8) !model.Response {
    return decodeValue(a, proto, try parseObject(a, bytes));
}

pub fn parseObject(a: Allocator, bytes: []const u8) !V {
    const root = try parseEnvelope(a, bytes);
    if ((root.object.get("error") orelse V.null) != .null) return error.ProviderFailed;
    return root;
}

/// Keep error envelopes available long enough to account for failed attempts.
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

pub fn contextTokens(root: V) !?u64 {
    return amount(root, "context_tokens");
}

pub fn usage(root: V, proto: Protocol) !model.Usage {
    if (root != .object) return error.InvalidUsage;
    const u = root.object.get("usage") orelse return .{};
    if (u == .null) return .{};
    if (u != .object) return error.InvalidUsage;
    const resp = proto == .responses;
    const input = u.object.get(if (resp) "input_tokens_details" else "prompt_tokens_details") orelse V.null;
    const output = u.object.get(if (resp) "output_tokens_details" else "completion_tokens_details") orelse V.null;
    return .{ .total = try amount(u, "total_tokens"), .input = try amount(u, if (resp) "input_tokens" else "prompt_tokens"), .output = try amount(u, if (resp) "output_tokens" else "completion_tokens"), .cached = try amount(input, "cached_tokens"), .reasoning = try amount(output, "reasoning_tokens"), .cache_write = try amount(input, "cache_write_tokens") };
}

pub fn decodeValue(a: Allocator, proto: Protocol, root: V) !model.Response {
    if (root != .object) return error.InvalidResponse;
    if ((root.object.get("error") orelse V.null) != .null) return error.ProviderFailed;
    var builder: model.Builder = .{};
    var origins: std.ArrayList(model.Origin) = .empty;
    var items: std.ArrayList(model.Item) = .empty;
    var refused = false;
    switch (proto) {
        .responses => {
            if (!eq(u8, try string(root, "status"), "completed")) return error.Interrupted;
            const output = try list(root, "output");
            if (output.len > 128) return error.TooManyItems;
            for (output, 0..) |item, pos| {
                const kind = try string(item, "type");
                if (item.object.contains("status") and !eq(u8, try string(item, "status"), "completed")) return error.Interrupted;

                if (eq(u8, kind, "function_call")) {
                    try appendCall(a, &builder, item);
                    try origins.append(a, try (model.Origin{ .protocol = .responses, .item_id = try optionalString(item, "id"), .call_id = try optionalString(item, "call_id") }).copy(a));
                } else if (eq(u8, kind, "message") or eq(u8, kind, "reasoning")) {
                    const reasoning = eq(u8, kind, "reasoning");
                    if (!reasoning and !eq(u8, try string(item, "role"), "assistant")) return error.InvalidResponse;
                    const parts: []const V = if (reasoning and !item.object.contains("summary")) &.{} else try list(item, if (reasoning) "summary" else "content");
                    if (parts.len > 64) return error.TooManyParts;
                    const blocks = try a.alloc(model.Part, parts.len);
                    for (parts, blocks) |part, *block| {
                        const ty = try string(part, "type");
                        if (reasoning) {
                            if (!eq(u8, ty, "summary_text")) return error.InvalidResponse;
                            block.* = .{ .kind = .summary, .text = try a.dupe(u8, try string(part, "text")) };
                        } else {
                            const refusal = eq(u8, ty, "refusal");
                            if (!refusal and !eq(u8, ty, "output_text")) return error.InvalidResponse;
                            const text = try string(part, if (refusal) "refusal" else "text");
                            _ = try builder.push(a, .{ .text = text });
                            refused = refused or refusal;
                            block.* = .{ .kind = if (refusal) .refusal else .text, .text = try a.dupe(u8, text) };
                        }
                    }
                    const id = try optionalString(item, "id");
                    if (id != null and id.?.len > 1024) return error.InvalidIdentifier;
                    const token = if (reasoning) try optionalString(item, "encrypted_content") else null;
                    try items.append(a, .{ .index = @intCast(pos), .id = if (id) |value| try a.dupe(u8, value) else null, .kind = if (reasoning) .reasoning else .message, .parts = blocks, .encrypted_content = if (token) |value| try a.dupe(u8, value) else null });
                } else return error.UnsupportedItem;
            }
        },
        .completions => {
            const choices = try list(root, "choices");
            if (choices.len != 1) return error.InvalidResponse;
            const reason = try string(choices[0], "finish_reason");
            const has_tools = eq(u8, reason, "tool_calls");
            if (!has_tools and !eq(u8, reason, "stop")) return error.Interrupted;
            const msg = try field(choices[0], "message");
            if (!eq(u8, try string(msg, "role"), "assistant")) return error.InvalidResponse;
            if (try optionalString(msg, "refusal")) |text| {
                refused = true;
                _ = try builder.push(a, .{ .text = text });
            }
            if ((msg.object.get("content") orelse V.null) != .null)
                _ = try builder.push(a, .{ .text = try string(msg, "content") });
            if ((msg.object.get("tool_calls") orelse V.null) != .null) {
                for (try list(msg, "tool_calls")) |tool| {
                    if (!eq(u8, try string(tool, "type"), "function")) return error.InvalidResponse;
                    try appendCall(a, &builder, try field(tool, "function"));
                    try origins.append(a, try (model.Origin{ .protocol = .completions, .call_id = try optionalString(tool, "id") }).copy(a));
                }
            }
            if (has_tools != (builder.pending.items.len > 0)) return error.InvalidResponse;
        },
    }
    var result = (try builder.push(a, .completed)).?;
    result.origins = origins.items;
    result.items = items.items;
    result.refused = refused;
    if (refused and result.calls.len != 0) return error.Refused;
    result.usage = try usage(root, proto);
    result.context_tokens = try contextTokens(root);
    if (result.text.len == 0 and result.calls.len == 0) return error.EmptyResponse;
    return result;
}

test "wire adapters preserve input blocks and declare only enabled tools" {
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    for ([_]Protocol{ .responses, .completions }) |proto| {
        const bytes = try encode(a, proto, .{ .model = "demo", .tools = .{ .write = false }, .messages = &.{.{ .user = .{ .id = @fromBackingInt(1), .text = "task\ndiff", .pipe_offset = 4 } }} });
        const root = try json.parseFromSliceLeaky(V, a, bytes, .{});
        const messages = try list(root, if (proto == .responses) "input" else "messages");
        try std.testing.expectEqual(2, (try list(messages[0], "content")).len);
        try std.testing.expectEqual(5, (try list(root, "tools")).len);
        if (proto == .responses) try std.testing.expect(!(try field(root, "store")).bool);
    }
}

test "no dispatch from truncated, refused or malformed snapshots" {
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const body =
        \\{"status":"completed","output":[{"type":"function_call","call_id":"a","name":"read","arguments":"{\"path\":\"x\"}"}]}
    ;
    try std.testing.expectEqualStrings("read", (try decode(a, .responses, body)).calls[0].name);
    try std.testing.expectError(error.Interrupted, decode(a, .responses,
        \\{"status":"incomplete","output":[{"type":"function_call","name":"write","arguments":"{}"}]}
    ));
    try std.testing.expectError(error.Interrupted, decode(a, .completions,
        \\{"choices":[{"finish_reason":"length","message":{"content":"partial"}}]}
    ));
    const refusal = try decode(a, .completions,
        \\{"choices":[{"finish_reason":"stop","message":{"role":"assistant","refusal":"no"}}]}
    );
    try std.testing.expect(refusal.refused);
    try std.testing.expectEqualStrings("no", refusal.text);
}

test "fuzz response snapshots" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            var buf: [4096]u8 = undefined;
            const bytes = buf[0..smith.slice(&buf)];
            _ = decode(arena.allocator(), .responses, bytes) catch {};
            _ = decode(arena.allocator(), .completions, bytes) catch {};
        }
    }.check, .{});
}

test "external bindings reject duplicates, incompatible versions and late fragments" {
    const Fake = struct {
        fn generate(_: ?*anyopaque, _: Allocator, request: Request) ![]const model.Event {
            if (eq(u8, request.model, "bad")) return &.{ .completed, .{ .text = "late" } };
            return &.{ .{ .text = "ok" }, .completed };
        }
    };
    var state = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer state.deinit();
    const a = state.allocator();
    const binding: Binding = .{ .name = "local", .version = 2, .generate = Fake.generate };
    var request: Request = .{ .model = "demo", .messages = &.{} };
    try std.testing.expectError(error.DuplicateBinding, external(a, &.{ binding, binding }, "local", 2, request));
    try std.testing.expectError(error.BindingMismatch, external(a, &.{binding}, "local", 1, request));
    try std.testing.expectEqualStrings("ok", (try external(a, &.{binding}, "local", 2, request)).text);
    request.model = "bad";
    try std.testing.expectError(error.TrailingEvents, external(a, &.{binding}, "local", 2, request));
}

test "failed registered attempts retain usage, and cumulative reports replace deltas" {
    const Fake = struct {
        fn generate(_: ?*anyopaque, _: Allocator, _: Request) ![]const model.Event {
            return &.{
                .{ .usage = .{ .snapshot = .{ .input = 10 } } },
                .{ .usage_delta = .{ .input = 10, .cached = 3 } },
                .{ .usage = .{ .snapshot = .{ .input = 20 } } },
                .{ .call = .{ .name = "read", .arguments = "{}" } },
                .interrupted,
            };
        }
    };
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    var attempt: model.Usage = .{};
    const binding: Binding = .{ .name = "fixture", .version = 1, .generate = Fake.generate };
    try std.testing.expectError(error.Interrupted, externalWithUsage(std.testing.allocator, arena.allocator(), &.{binding}, "fixture", 1, .{ .model = "test", .messages = &.{} }, &attempt));
    try std.testing.expectEqual(20, attempt.input.?);
    try std.testing.expectEqual(3, attempt.cached.?);
    try std.testing.expect(attempt.output == null);
    try std.testing.expectError(error.Overflow, attempt.add(.{ .total = 50, .input = std.math.maxInt(u64) }));
    try std.testing.expect(attempt.total == null);
}
