//! Stateless MCP request metadata and bounded multi-round-trip input.
//! Only the current invocation owns the continuation and its answers.
const std = @import("std");
const host = @import("host.zig");
const elicitation = @import("elicitation.zig");
const tools = @import("../tools.zig");
const Ticket = @import("../ids.zig").Ticket;
const V = std.json.Value;
const Text = []const u8;
const A = std.mem.Allocator;
const eq = std.mem.eql;

pub const version = "2026-07-28";
pub const discover = "server/discover";
pub const max_rounds = 8;

pub const Metadata = struct {
    @"io.modelcontextprotocol/protocolVersion": Text = version,
    @"io.modelcontextprotocol/clientInfo": struct { name: Text = "octoii", version: Text = "0.1.0-dev" } = .{},
    @"io.modelcontextprotocol/clientCapabilities": V,
    progressToken: ?i64 = null,
    @"io.modelcontextprotocol/logLevel": ?host.Level = null,
};

pub const Params = struct {
    _meta: Metadata,
    name: ?Text = null,
    arguments: ?V = null,
    uri: ?Text = null,
    cursor: ?Text = null,
    inputResponses: ?V = null,
    requestState: ?Text = null,
};

pub fn supports(v: V) bool {
    if (v != .array or v.array.items.len > 64) return false;
    var found = false;
    for (v.array.items) |entry| {
        if (entry != .string) return false;
        if (eq(u8, entry.string, version)) found = true;
    }
    return found;
}

pub fn errorCode(packet: V) ?i64 {
    if (packet != .object) return null;
    const failure = packet.object.get("error") orelse return null;
    if (failure != .object) return null;
    const code = failure.object.get("code") orelse return null;
    return if (code == .integer) code.integer else null;
}

pub fn versionError(code: i64) bool {
    return switch (code) {
        -32020, -32021, -32022 => true,
        else => false,
    };
}

pub const Round = struct {
    const Input = union(enum) { question: elicitation.Question, roots: Text };
    state: ?Text = null,
    inputs: [max_rounds]Input = undefined,
    root_uri: ?Text = null,
    count: usize = 0,

    pub fn parse(server: Text, ticket: Ticket, v: V, remaining: usize, allow_url: bool, root_uri: ?Text) !Round {
        if (v != .object) return error.InvalidMcpMessage;
        const kind = v.object.get("resultType") orelse return error.InvalidMcpMessage;
        if (kind != .string or !eq(u8, kind.string, "input_required")) return error.InvalidMcpMessage;
        for (v.object.keys()) |key| {
            if (!eq(u8, key, "resultType") and !eq(u8, key, "inputRequests") and !eq(u8, key, "requestState") and !eq(u8, key, "_meta")) return error.InvalidMcpMessage;
        }
        var result: Round = .{ .root_uri = root_uri };
        if (v.object.get("requestState")) |state| {
            if (state != .string or state.string.len > 64 * 1024) return error.InvalidMcpMessage;
            result.state = state.string;
        }
        const requests = v.object.get("inputRequests") orelse {
            if (result.state == null) return error.InvalidMcpMessage;
            return result;
        };
        if (requests != .object or requests.object.count() == 0) return error.InvalidMcpMessage;
        if (requests.object.count() > @min(max_rounds, remaining)) return error.McpInputLimit;
        // Validate the entire batch before prompting or launching a URL.
        for (requests.object.keys(), requests.object.values()) |key, req| {
            if (key.len == 0 or key.len > 256 or req != .object) return error.InvalidMcpMessage;
            const method = req.object.get("method") orelse return error.InvalidMcpMessage;
            if (method != .string) return error.InvalidMcpMessage;
            if (eq(u8, method.string, "roots/list")) {
                if (root_uri == null) return error.InputRequired;
                const params = req.object.get("params");
                if (req.object.count() != 1 + @as(usize, @intFromBool(params != null)) or !host.validRootParams(params)) return error.InvalidMcpMessage;
                result.inputs[result.count] = .{ .roots = key };
                result.count += 1;
                continue;
            }
            if (!eq(u8, method.string, "elicitation/create")) return error.InputRequired;
            if (req.object.count() != 2) return error.InvalidMcpMessage;
            const params = req.object.get("params") orelse return error.InvalidMcpMessage;
            if (try tools.jsonSize(params) > 32768) return error.InputRequired;
            const q = elicitation.Question.parseInput(server, ticket, key, params) catch return error.InputRequired;
            if (q.mode == .url and !allow_url) return error.InputRequired;
            result.inputs[result.count] = .{ .question = q };
            result.count += 1;
        }
        return result;
    }

    pub fn respond(self: *const Round, handler: ?elicitation.Handler, io: std.Io, a: A) !?V {
        if (self.count == 0) return null;
        var responses: V = .{ .object = .empty };
        for (self.inputs[0..self.count]) |input| switch (input) {
            .roots => |key| try responses.object.put(a, key, try host.roots(a, self.root_uri.?)),
            .question => |q| try responses.object.put(a, q.id.string, try elicitation.ask(handler orelse return error.InputRequired, io, a, q)),
        };
        return responses;
    }
};

test "stateless input validates a whole batch and binds URL requests by key" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const ticket: Ticket = .{ .id = @fromBackingInt(1) };
    const v = try std.json.parseFromSliceLeaky(V, a,
        \\{"resultType":"input_required","requestState":" opaque +/== ","inputRequests":{"go":{"method":"elicitation/create","params":{"mode":"url","message":"Open","url":"https://example.invalid/"}}}}
    , .{});
    const round = try Round.parse("docs", ticket, v, 1, true, null);
    try t.expectEqualStrings(" opaque +/== ", round.state.?);
    try t.expectEqualStrings("go", round.inputs[0].question.mode.url.elicitation_id);
    try t.expectError(error.InputRequired, round.respond(null, t.io, a));
    try t.expectError(error.InputRequired, Round.parse("docs", ticket, v, 1, false, null));
    try t.expectError(error.McpInputLimit, Round.parse("docs", ticket, v, 0, true, null));
}

test "stateless input rejects ambiguous results before any retry" {
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    for ([_]Text{
        \\{"resultType":"input_required"}
        ,
        \\{"resultType":"input_required","inputRequests":{}}
        ,
        \\{"resultType":"input_required","requestState":123}
        ,
        \\{"resultType":"input_required","requestState":"a","content":[]}
        ,
    }) |raw| try std.testing.expectError(error.InvalidMcpMessage, Round.parse("docs", .{ .id = @fromBackingInt(1) }, try std.json.parseFromSliceLeaky(V, a, raw, .{}), 8, true, null));
}

/// Each stream owns its acknowledgment and identifier. An unassociated
/// message must never change another subscription or complete a tool call.
pub const Subscription = struct {
    pub const method = "subscriptions/listen";
    pub const stdio_id = "octoii-tools";
    id: Text,
    acknowledged: bool = false,
    enabled: bool = false,

    pub fn request(self: Subscription, a: A, caps: V) !Text {
        const meta: Metadata = .{ .@"io.modelcontextprotocol/clientCapabilities" = caps };
        return std.json.Stringify.valueAlloc(a, .{
            .jsonrpc = "2.0",
            .id = self.id,
            .method = method,
            .params = .{ ._meta = meta, .notifications = .{ .toolsListChanged = true } },
        }, .{ .emit_null_optional_fields = false });
    }

    pub const Event = enum { unrelated, ignored, changed, closed };

    pub fn receive(self: *Subscription, packet: V) Event {
        if (packet != .object or !matches(packet, "jsonrpc", "2.0")) return .unrelated;
        if (packet.object.contains("id")) {
            if (!matches(packet, "id", self.id) or packet.object.contains("method")) return .unrelated;
            return .closed;
        }
        const params = packet.object.get("params") orelse return .unrelated;
        if (params != .object) return .unrelated;
        const meta = params.object.get("_meta") orelse return .unrelated;
        if (meta != .object or !meta.object.contains("io.modelcontextprotocol/subscriptionId")) return .unrelated;
        if (!matches(meta, "io.modelcontextprotocol/subscriptionId", self.id)) return .ignored;
        if (matches(packet, "method", "notifications/subscriptions/acknowledged")) {
            if (self.acknowledged) return .ignored;
            self.acknowledged = true;
            const filters = params.object.get("notifications") orelse return .ignored;
            if (filters != .object) return .ignored;
            const change = filters.object.get("toolsListChanged") orelse return .ignored;
            self.enabled = change == .bool and change.bool;
            return .ignored;
        }
        if (self.enabled and matches(packet, "method", "notifications/tools/list_changed")) return .changed;
        return .ignored;
    }

    fn matches(v: V, field: Text, expected: Text) bool {
        const item = v.object.get(field) orelse return false;
        return item == .string and eq(u8, item.string, expected);
    }
};

test "subscriptions require a matching acknowledgment and isolate unrelated responses" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var sub: Subscription = .{ .id = "one" };
    const changed = try std.json.parseFromSliceLeaky(V, a,
        \\{"jsonrpc":"2.0","method":"notifications/tools/list_changed","params":{"_meta":{"io.modelcontextprotocol/subscriptionId":"one"}}}
    , .{});
    const ack = try std.json.parseFromSliceLeaky(V, a,
        \\{"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged","params":{"_meta":{"io.modelcontextprotocol/subscriptionId":"one"},"notifications":{"toolsListChanged":true}}}
    , .{});
    try t.expectEqual(.ignored, sub.receive(changed));
    try t.expectEqual(.ignored, sub.receive(ack));
    try t.expectEqual(.changed, sub.receive(changed));
    sub.id = "two";
    try t.expectEqual(.ignored, sub.receive(changed));
    try t.expectEqual(.unrelated, sub.receive(try std.json.parseFromSliceLeaky(V, a,
        \\{"jsonrpc":"2.0","id":7,"result":{"resultType":"complete"}}
    , .{})));
}

test "fuzz bounded stateless input and subscription frames" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            const a = arena.allocator();
            var buf: [4096]u8 = undefined;
            const raw = buf[0..smith.slice(&buf)];
            @import("../message/wire.zig").checkJsonBounds(a, raw, buf.len, 1024) catch return;
            const frame = std.json.parseFromSliceLeaky(V, a, raw, .{}) catch return;
            var sub: Subscription = .{ .id = "test" };
            _ = sub.receive(frame);
            _ = Round.parse("fixture", .{ .id = @fromBackingInt(1) }, frame, max_rounds, true, "file:///fixture") catch {};
            _ = @import("headers.zig").valid(a, frame);
        }
    }.check, .{});
}

test "stateless roots require a bound URI and never substitute for user input" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const ticket: Ticket = .{ .id = @fromBackingInt(1) };
    const request = try std.json.parseFromSliceLeaky(V, a,
        \\{"resultType":"input_required","inputRequests":{"folder":{"method":"roots/list"}}}
    , .{});
    try t.expectError(error.InputRequired, Round.parse("a", ticket, request, 1, false, null));
    const round = try Round.parse("a", ticket, request, 1, false, "file:///private/work");
    try t.expectEqualStrings(
        \\{"folder":{"roots":[{"uri":"file:///private/work"}]}}
    , try std.json.Stringify.valueAlloc(a, (try round.respond(null, t.io, a)).?, .{}));
    try t.expectError(error.McpInputLimit, Round.parse("a", ticket, request, 0, false, "file:///work"));
    const invalid = try std.json.parseFromSliceLeaky(V, a,
        \\{"resultType":"input_required","inputRequests":{"folder":{"method":"roots/list","params":{"path":"/"}}}}
    , .{});
    try t.expectError(error.InvalidMcpMessage, Round.parse("a", ticket, invalid, 1, false, "file:///work"));
}
