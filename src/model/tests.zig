const std = @import("std");
const t = std.testing;
const wire = @import("provider.zig");
const model = @import("../model.zig");
const http = @import("../native/http.zig");
const Decoder = @import("sse.zig").Decoder;
const stream = @import("stream.zig");
const msg = @import("../message.zig");
const ids = @import("../ids.zig");

// Replay transport fragments through the same stream assembler used by Thread.
const Recorder = struct {
    state: stream.Stream = .{},
    sequence: ids.IdSequence = .{},

    fn observer(self: *Recorder) wire.Observer {
        return .{ .context = self, .text = unexpected, .fragment = forward };
    }

    fn unexpected(_: *anyopaque, _: []const u8) !void {
        return error.DuplicateText;
    }

    fn forward(ptr: *anyopaque, value: wire.Fragment) !void {
        const self: *Recorder = @ptrCast(@alignCast(ptr));
        switch (value) {
            .began => |v| try self.state.begin(t.allocator, v, if (v.part == .arguments) try self.sequence.take(ids.CallId) else null),
            .delta => |v| _ = try self.state.append(t.allocator, v.index, v.block, v.part, v.text, false),
            .ended => |v| _ = try self.state.append(t.allocator, v.index, v.block, v.part, v.snapshot, true),
        }
    }

    fn check(self: *Recorder, a: std.mem.Allocator, result: stream.Finished) !void {
        try t.expect(self.state.count > 0);
        const assembled = try self.state.finish(a, result.content, &self.sequence, true);
        try t.expectEqual(result.content.?.len, assembled.len);
    }
};

fn bytes(decoder: *Decoder, data: []const u8) !void {
    try decoder.push(t.allocator, "data: ");
    for (data) |byte| try decoder.push(t.allocator, &.{byte});
    try decoder.push(t.allocator, "\r\n\r\n");
}

test "all three projections use the same paired IDs and omit private values" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const id = try ids.CallId.parse("99");
    const ref = try model.ModelRef.parse("example/vendor/model");
    const request: stream.Request = .{
        .ticket = .{ .id = id },
        .model = ref,
        .instructions = "system",
        .cutoff = try ids.EntryId.parse("3"),
        .items = &.{
            .{ .user = .{ .content = &.{.{ .text = .{ .text = "hello" } }} } },
            .{ .assistant = .{ .model = ref, .stop_reason = .tool_calls, .content = &.{
                .{ .reasoning = .{ .text = "private-marker" } },
                .{ .tool_call = .{ .id = id, .name = "read", .arguments = .{ .object = .empty } } },
            } } },
            .{ .tool_result = .{ .name = "read", .call_id = id, .status = .completed, .content = &.{.{ .text = .{ .text = "ok" } }}, .details = .{ .string = "private-marker" } } },
            .{ .user = .{ .content = &.{.{ .text = .{ .text = "continue" } }} } },
        },
    };
    for (std.meta.tags(model.Protocol)) |proto| {
        const data = try wire.encode(a, .{ .id = ref.id, .context_window = 65536 }, proto, request, true);
        const root = try wire.parseEnvelope(a, data);
        try t.expectEqualStrings(ref.id, try wire.string(root, "model"));
        try t.expectEqual(2, std.mem.count(u8, data, "call_99"));
        try t.expect(std.mem.find(u8, data, "private-marker") == null);
        try t.expect(!root.object.contains("previous_response_id") and !root.object.contains("conversation"));
        if (proto == .responses) try t.expect(!(try wire.field(root, "store")).bool);
        if (proto == .messages) {
            try t.expectEqual(4096, (try wire.field(root, "max_tokens")).integer);
            const entries = try wire.list(root, "messages");
            try t.expectEqual(3, entries.len);
            const last = try wire.list(entries[2], "content");
            try t.expectEqualStrings("tool_result", try wire.string(last[0], "type"));
            try t.expectEqualStrings("continue", try wire.string(last[1], "text"));
        }
    }
    try t.expectEqualStrings("https://example.com/v1/messages", try wire.endpoint(a, "https://example.com/v1/", .messages));
    try t.expectEqualStrings("https://example.com/v1/messages", try wire.endpoint(a, "https://example.com/v1/messages", .messages));
}

test "Responses validates positions, snapshots, fragmented UTF-8 and argument deltas" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    var recorder: Recorder = .{};
    defer recorder.state.deinit(t.allocator);
    var stream1: Decoder = .{ .observer = recorder.observer(), .protocol = .responses, .arena = arena.allocator() };
    for (mixed) |data| try bytes(&stream1, data);
    const response = try stream1.finish();
    try recorder.check(arena.allocator(), response);
    const blocks = response.content.?;
    try t.expectEqual(4, blocks.len);
    try t.expectEqualStrings("a", try wire.string(blocks[0].tool_call.arguments, "path"));
    try t.expectEqualStrings("世", blocks[1].text.text);
    try t.expectEqualStrings("界!", blocks[2].text.text);
    try t.expectEqualStrings("b", try wire.string(blocks[3].tool_call.arguments, "path"));
    try t.expectEqual(13, response.usage.?.input.?);
    try t.expectEqual(7, response.usage.?.cache_read.?);
    var partial: Decoder = .{ .protocol = .responses, .arena = arena.allocator() };
    for (mixed[0 .. mixed.len - 1]) |data| try bytes(&partial, data);
    try t.expectError(error.Interrupted, partial.finish());
    var mismatch: Decoder = .{ .protocol = .responses, .arena = arena.allocator() };
    for (mixed[0 .. mixed.len - 1]) |data| try bytes(&mismatch, data);
    const conflict = try std.mem.replaceOwned(u8, arena.allocator(), mixed[mixed.len - 1], "read", "edit");
    try t.expectError(error.SnapshotMismatch, bytes(&mismatch, conflict));
    try t.expectError(error.Interrupted, mismatch.finish());
}

test "Chat Completions requires finish_reason and DONE" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    for ([_]bool{ false, true }) |done| {
        var recorder: Recorder = .{};
        defer recorder.state.deinit(t.allocator);
        var dec: Decoder = .{ .observer = recorder.observer(), .protocol = .completions, .arena = arena.allocator() };
        try bytes(&dec,
            \\{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"read","arguments":"{\"path\":"}}]}}]}
        );
        try bytes(&dec,
            \\{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"x\"}"}}]},"finish_reason":"tool_calls"}]}
        );
        if (!done) {
            try t.expectError(error.Interrupted, dec.finish());
            continue;
        }
        try bytes(&dec,
            \\{"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":3}}
        );
        try bytes(&dec, "[DONE]");
        const result = try dec.finish();
        try recorder.check(arena.allocator(), result);
        try t.expectEqualStrings("x", try wire.string(result.content.?[0].tool_call.arguments, "path"));
        try t.expectEqual(5, result.usage.?.input.?);
    }
}

test "Messages tool blocks require a complete matching terminal event" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    for (0..3) |mode| {
        var recorder: Recorder = .{};
        defer recorder.state.deinit(t.allocator);
        var dec: Decoder = .{ .observer = recorder.observer(), .protocol = .messages, .arena = arena.allocator() };
        try bytes(&dec,
            \\{"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":7,"output_tokens":1,"cache_read_input_tokens":3}}}
        );
        try bytes(&dec,
            \\{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"read","input":{}}}
        );
        try bytes(&dec,
            \\{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}
        );
        try bytes(&dec,
            \\{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"x\"}"}}
        );
        try bytes(&dec,
            \\{"type":"content_block_stop","index":0}
        );
        if (mode == 0) {
            try t.expectError(error.Interrupted, dec.finish());
            continue;
        }
        try bytes(&dec, if (mode == 1)
            \\{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}
        else
            \\{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":12}}
        );
        const stop =
            \\{"type":"message_stop"}
        ;
        if (mode == 1) {
            try t.expectError(error.Truncated, bytes(&dec, stop));
            continue;
        }
        try bytes(&dec, stop);
        const result = try dec.finish();
        try recorder.check(arena.allocator(), result);
        try t.expectEqual(12, result.usage.?.output.?);
        try t.expectEqual(7, result.usage.?.input.?);
        try t.expectEqualStrings("read", result.content.?[0].tool_call.name);
    }
}

test "usage, cost, authentication and retry decisions" {
    const policy = model.RetryPolicy{};
    const quota = http.classify(429, "insufficient_quota", null);
    try t.expectEqual(.quota, quota.kind);
    try t.expectEqual(null, policy.delay(1, quota));
    try t.expectEqual(10000, policy.delay(1, http.classify(429, "", 10000)).?);
    try t.expectEqual(null, policy.delay(1, http.classify(429, "", 61000)));
    for ([_]u32{ 2000, 4000, 8000, 16000, 32000 }, 1..) |delay, n| try t.expectEqual(delay, policy.delay(@intCast(n), http.classify(503, "", null)).?);
    try t.expectEqual(null, policy.delay(6, http.classify(503, "", null)));
    const key = http.Credentials{ .api_key = "fixture", .base_url = "https://a.example" };
    try t.expectError(error.EndpointMismatch, key.validate("https://b.example"));
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const root = try wire.parseEnvelope(arena.allocator(),
        \\{"usage":{"input_tokens":10000,"input_tokens_details":{"cached_tokens":8000,"cache_write_tokens":0},"output_tokens":1500,"output_tokens_details":{"reasoning_tokens":500}}}
    );
    var usage = try wire.usage(root, .responses);
    try t.expectEqual(2000, usage.input.?);
    const price = model.Pricing{ .input = 2.5, .cache_read = 0.25, .output = 10 };
    try t.expectApproxEqAbs(@as(f64, 0.022), price.estimate(usage).?.total.?, 1e-10);
    usage.cost = .{ .source = .provider, .total = 0 };
    try t.expectEqual(0, price.estimate(usage).?.total.?);
}

test "fuzz provider JSON and SSE boundaries" {
    try t.fuzz({}, struct {
        fn check(_: void, smith: *t.Smith) !void {
            var state = std.heap.ArenaAllocator.init(t.allocator);
            defer state.deinit();
            var buf: [2048]u8 = undefined;
            const data = buf[0..smith.slice(&buf)];
            for (std.meta.tags(model.Protocol)) |proto| {
                _ = wire.decode(state.allocator(), proto, data) catch {};
                var decoder: Decoder = .{ .protocol = proto, .arena = state.allocator() };
                try decoder.push(t.allocator, "data: ");
                decoder.push(t.allocator, data) catch continue;
                decoder.push(t.allocator, "\n\n") catch continue;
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

test "image projection resolves an owned blob and does not charge its base64 as text" {
    const raw = @embedFile("../codec/fixtures/red.png");
    const img = (try @import("../env/image.zig").Image.inspect(raw)).?;
    var digest: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(raw, &digest, .{});
    var hex = std.fmt.bytesToHex(digest, .lower);
    const ref = try model.ModelRef.parse("example/vision");
    const request: stream.Request = .{
        .ticket = .{ .id = try ids.CallId.parse("5") },
        .model = ref,
        .instructions = "test",
        .cutoff = try ids.EntryId.parse("4"),
        .items = &.{.{ .user = .{ .content = &.{.{ .image = .{ .width = img.width, .height = img.height, .mime_type = "image/png", .blob = &hex } }} } }},
    };
    const loader = struct {
        fn load(_: *anyopaque, _: []const u8) ![]const u8 {
            return raw;
        }
    };
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const def: model.ModelDefinition = .{ .id = ref.id, .context_window = 65536, .image_input = true };
    try t.expectError(error.ImageUnavailable, wire.encode(a, def, .responses, request, false));
    for (std.meta.tags(model.Protocol)) |protocol| {
        const bytes_ = try wire.encodeWithImages(a, def, protocol, request, false, .{ .context = &hex, .load = loader.load });
        try t.expect(std.mem.find(u8, bytes_, "image/png") != null);
        try t.expect(std.mem.find(u8, bytes_, &hex) == null);
    }
    hex[0] = if (hex[0] == '0') '1' else '0';
    try t.expectError(error.InvalidImage, wire.encodeWithImages(a, def, .responses, request, false, .{ .context = &hex, .load = loader.load }));
}

test "offline presets supply no model and per-model protocol overrides win" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    for (model.presets) |preset| {
        const ref = model.ModelRef{ .provider = preset.id, .id = "demo/model" };
        try t.expectError(error.UnknownModel, preset.bind(&.{}).resolve(ref));
        const def = model.ModelDefinition{ .id = ref.id, .context_window = 4096, .protocol = .completions };
        const custom = preset.bind(&.{def});
        try t.expectEqual(.completions, (try custom.resolve(ref)).protocol.?);
        try t.expectError(error.DuplicateModel, preset.bind(&.{ def, def }).resolve(ref));
        const url = try wire.endpoint(arena.allocator(), preset.base_url, preset.protocol);
        try t.expect(std.mem.startsWith(u8, url, "https://"));
        try t.expect(std.mem.find(u8, url, "/v1/v1/") == null);
    }
}

test "non-streaming snapshots agree across protocols and reject malformed arguments" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const examples = [_][]const u8{
        \\{"status":"completed","output":[{"type":"function_call","name":"read","arguments":"{\"path\":\"a\"}"}]}
        ,
        \\{"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[{"type":"function","function":{"name":"read","arguments":"{\"path\":\"a\"}"}}]}}]}
        ,
        \\{"type":"message","role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","name":"read","input":{"path":"a"}}]}
        ,
    };
    for (std.meta.tags(model.Protocol), examples) |proto, example| {
        const result = try wire.decode(a, proto, example);
        try t.expectEqualStrings("a", try wire.string(result.content.?[0].tool_call.arguments, "path"));
    }
    try t.expectError(error.InvalidCall, wire.decode(a, .responses,
        \\{"status":"completed","output":[{"type":"function_call","name":"read","arguments":"{}"},{"type":"function_call","name":"write","arguments":"[]"}]}
    ));
    try t.expectError(error.Truncated, wire.decode(a, .messages,
        \\{"role":"assistant","stop_reason":"max_tokens","content":[{"type":"tool_use","name":"write","input":{}}]}
    ));
}

test "public response decoder always returns arena-owned content" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const source =
        \\{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]},{"type":"function_call","name":"read","arguments":"{\"path\":\"test\"}"}]}
    ;
    var data = source.*;
    const result = try wire.decode(arena.allocator(), .responses, &data);
    @memset(&data, 0);
    try t.expectEqualStrings("ok", result.content.?[0].text.text);
    try t.expectEqualStrings("test", try wire.string(result.content.?[1].tool_call.arguments, "path"));
}

test "a summary has an explicit final instruction on every protocol and no tool declarations" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const ref = try model.ModelRef.parse("demo/fixture");
    const req: stream.Request = .{
        .purpose = .summary,
        .ticket = .{ .id = @fromBackingInt(1) },
        .model = ref,
        .instructions = "Summarize",
        .cutoff = @fromBackingInt(2),
        .items = &.{
            .{ .user = .{ .content = &.{.{ .text = .{ .text = "Question" } }} } },
            .{ .assistant = .{ .model = ref, .content = &.{.{ .text = .{ .text = "Answer" } }}, .stop_reason = .stop } },
        },
    };
    for (std.meta.tags(model.Protocol)) |proto| {
        const root = try wire.parseEnvelope(a, try wire.encode(a, .{ .id = ref.id, .context_window = 4000 }, proto, req, true));
        try t.expect(!root.object.contains("tools"));
        const list = try wire.list(root, if (proto == .responses) "input" else "messages");
        const last = list[list.len - 1];
        try t.expectEqualStrings("user", try wire.string(last, "role"));
        try t.expect(std.mem.startsWith(u8, try wire.string(last, "content"), "Summarize"));
    }
}

test "bytewise, merged and uneven Responses frames agree with the terminal snapshot" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const envelope = try wire.parseEnvelope(a, mixed[mixed.len - 1]);
    const snapshot = try wire.decodeValue(a, .responses, try wire.field(envelope, "response"));
    var body: std.ArrayList(u8) = .empty;
    for (mixed) |line| try body.print(a, "data: {s}\r\n\r\n", .{line});
    for ([_]usize{ 1, 17, 263, body.items.len }) |size| {
        var recorder: Recorder = .{};
        defer recorder.state.deinit(t.allocator);
        var decoder: Decoder = .{ .observer = recorder.observer(), .protocol = .responses, .arena = a };
        var cursor: usize = 0;
        while (cursor < body.items.len) {
            const end = @min(cursor + size, body.items.len);
            try decoder.push(t.allocator, body.items[cursor..end]);
            cursor = end;
        }
        const response = try decoder.finish();
        try recorder.check(a, response);
        try t.expectEqualDeep(snapshot.usage, response.usage);
        try t.expectEqualStrings(try std.json.Stringify.valueAlloc(a, snapshot.content, .{}), try std.json.Stringify.valueAlloc(a, response.content, .{}));
    }
}

test "cumulative usage updates are replacements and unknown fields stay absent" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var decoder: Decoder = .{ .protocol = .responses, .arena = a };
    try bytes(&decoder,
        \\{"type":"response.created","response":{"usage":{"input_tokens":10}}}
    );
    try t.expectEqual(10, decoder.usage.input.?);
    try bytes(&decoder,
        \\{"type":"response.in_progress","response":{"usage":{"input_tokens":20}}}
    );
    try t.expectEqual(20, decoder.usage.input.?);
    try bytes(&decoder,
        \\{"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":""}]}}
    );
    try bytes(&decoder,
        \\{"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}}
    );
    try bytes(&decoder,
        \\{"type":"response.completed","response":{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}],"usage":{"input_tokens":20}}}
    );
    const result = try decoder.finish();
    try t.expectEqualDeep(model.Usage{ .input = 20 }, result.usage.?);
    var totals: model.UsageTotals = .{};
    try totals.add(result.usage);
    try t.expectEqual(20, totals.input.?);
    try t.expectEqual(null, totals.output);
    try t.expectEqual(null, totals.total);
}

test "reasoning omission, explicit off and unsupported selections on every protocol" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const ref = try model.ModelRef.parse("demo/fixture");
    var req: stream.Request = .{ .model = ref, .ticket = .{ .id = @fromBackingInt(2) }, .cutoff = @fromBackingInt(1), .instructions = "test", .items = &.{} };
    for (std.meta.tags(model.Protocol)) |protocol| {
        var def: model.ModelDefinition = .{ .id = ref.id, .context_window = 8192 };
        req.options = .{};
        const plain = try wire.encode(a, def, protocol, req, false);
        try t.expect(std.mem.find(u8, plain, "reasoning") == null);
        for (std.meta.tags(model.Reasoning)) |effort| {
            req.options.reasoning = effort;
            try t.expectError(error.UnsupportedReasoning, wire.encode(a, def, protocol, req, false));
            var supported = def;
            supported.reasoning = true;
            if (protocol == .messages) {
                try t.expectError(error.UnsupportedReasoning, wire.encode(a, supported, protocol, req, false));
                continue;
            }
            const body = try wire.parseEnvelope(a, try wire.encode(a, supported, protocol, req, false));
            const actual = if (protocol == .responses) try wire.string(try wire.field(body, "reasoning"), "effort") else try wire.string(body, "reasoning_effort");
            try t.expectEqualStrings(if (effort == .off) "none" else @tagName(effort), actual);
        }
        def.max_output_tokens = 1024;
        req.options = .{ .max_output_tokens = 1025 };
        try t.expectError(error.InvalidLimits, wire.encode(a, def, protocol, req, false));
    }
}

test "sibling models use independent limits and image capability" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const provider: model.ProviderDefinition = .{ .id = "demo", .base_url = "https://example.invalid", .models = &.{
        .{ .id = "small", .context_window = 1024, .max_output_tokens = 128 },
        .{ .id = "large", .context_window = 64000, .max_output_tokens = 4096, .image_input = true },
    } };
    const raw = @embedFile("../codec/fixtures/red.png");
    const img = (try @import("../env/image.zig").Image.inspect(raw)).?;
    var digest: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(raw, &digest, .{});
    var hex = std.fmt.bytesToHex(digest, .lower);
    const loader = struct {
        fn load(_: *anyopaque, _: []const u8) ![]const u8 {
            return raw;
        }
    };
    for ([_]bool{ false, true, false }) |large| {
        const ref = try model.ModelRef.parse(if (large) "demo/large" else "demo/small");
        const def = try provider.resolve(ref);
        var req: stream.Request = .{ .model = ref, .ticket = .{ .id = @fromBackingInt(2) }, .cutoff = @fromBackingInt(1), .instructions = "test", .items = &.{} };
        const plain = try wire.parseEnvelope(a, try wire.encode(a, def, .responses, req, false));
        try t.expectEqual(@as(i64, if (large) 4096 else 128), (try wire.field(plain, "max_output_tokens")).integer);
        const text: [5000]u8 = @splat('a');
        req.items = &.{.{ .user = .{ .content = &.{.{ .text = .{ .text = &text } }} } }};
        if (large) _ = try wire.encode(a, def, .responses, req, false) else try t.expectError(error.ContextOverflow, wire.encode(a, def, .responses, req, false));
        req.items = &.{.{ .user = .{ .content = &.{.{ .image = .{ .blob = &hex, .width = img.width, .height = img.height, .mime_type = "image/png" } }} } }};
        const body = wire.encodeWithImages(a, def, .responses, req, false, .{ .context = &hex, .load = loader.load });
        if (large) try t.expect(std.mem.find(u8, try body, "image/png") != null) else try t.expectError(error.ImageUnavailable, body);
    }
}
