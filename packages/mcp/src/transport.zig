//! Stdio and Streamable HTTP/SSE transport and JSON-RPC session exchange.
const std = @import("std");
const tools = @import("octoii_core").tools;
const elicitation = @import("elicitation.zig");
const host = @import("host.zig");
const modern = @import("modern.zig");
const routing = @import("headers.zig");
const sse = @import("sse.zig");
const config = @import("config.zig");
const Server = @import("discovery.zig").Server;
const Store = @import("octoii_host").CredentialStore;
const json = std.json;
const A = std.mem.Allocator;
const Io = std.Io;
const V = json.Value;
const Text = []const u8;
const eq = std.mem.eql;

pub const version = "2025-11-25";
const max_message = config.max_message;
const parse = config.parse;
const str = config.str;

pub const Operation = struct {
    name: ?Text = null,
    arguments: ?V = null,
    uri: ?Text = null,
    cursor: ?Text = null,
    schema: ?V = null,
};

pub fn timeout(io: Io, ms: i64) void {
    io.sleep(.fromMilliseconds(ms), .awake) catch {};
}

pub fn writeLine(s: *Server, data: Text) !void {
    try s.writer_lock.lock(s.io);
    defer s.writer_lock.unlock(s.io);
    const input = (s.child orelse return error.McpDisconnected).stdin orelse return error.McpDisconnected;
    try input.writeStreamingAll(s.io, data);
    try input.writeStreamingAll(s.io, "\n");
}

pub fn sendNote(s: *Server, a: A, client: *std.http.Client, data: Text) anyerror!void {
    if (s.child != null) return writeLine(s, data);
    _ = try post(s, client, a, data, null, &.{});
}

fn sendCancellation(s: *Server, a: A, id: V) anyerror!void {
    const bytes = try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .method = "notifications/cancelled", .params = .{ .requestId = id } }, .{});
    try sendNote(s, a, &s.http, bytes);
}

// Best effort only. The peer may already have applied the operation.
pub fn cancelCall(s: *Server, a: A) void {
    if (!s.inflight or (s.stateless() and s.child == null)) return;
    s.inflight = false;
    cancelId(s, a, .{ .integer = s.seq });
}

pub fn cancelId(s: *Server, a: A, id: V) void {
    const Outcome = union(enum) { sent: anyerror!void, deadline: void };
    var buf: [2]Outcome = undefined;
    var select = Io.Select(Outcome).init(s.io, &buf);
    defer select.cancelDiscard();
    select.concurrent(.deadline, timeout, .{ s.io, @as(i64, 300) }) catch return;
    select.concurrent(.sent, sendCancellation, .{ s, a, id }) catch return;
    _ = select.await() catch return;
}

pub fn sessionControl(s: *Server, a: A, client: *std.http.Client, packet: V, associated: bool) !bool {
    const id = packet.object.get("id") orelse return false;
    if (!packet.object.contains("method")) return false;
    const method = try str(packet, "method");
    const roots = eq(u8, method, "roots/list");
    if (!roots and !eq(u8, method, "ping")) return false;
    if (!eq(u8, try str(packet, "jsonrpc"), "2.0") or packet.object.contains("result") or packet.object.contains("error") or
        (id != .integer and (id != .string or id.string.len > 256))) return error.InvalidMcpMessage;
    const payload: V = if (roots) blk: {
        if (!associated or s.root_uri == null or !host.validRootParams(packet.object.get("params"))) {
            const unsupported = s.root_uri == null;
            const failure = .{
                .code = if (unsupported) @as(i32, -32601) else -32602,
                .message = if (unsupported) "Roots unavailable" else "Invalid roots request",
            };
            try sendNote(s, a, client, try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .id = id, .@"error" = failure }, .{}));
            return true;
        }
        break :blk try host.roots(a, s.root_uri.?);
    } else .{ .object = .empty };
    const bytes = try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .id = id, .result = payload }, .{});
    try sendNote(s, a, client, bytes);
    return true;
}

// One owner reads stdout for the entire connection. The unbuffered
// rendezvous transfers one owned packet to the active RPC. Idle packets
// must never wait in a queue to be interpreted by a later call.
pub fn readStdio(s: *Server) void {
    defer s.lost.set(s.io);
    defer s.probe_ready.set(s.io);
    defer s.replies.close(s.io);
    const gpa = s.http.allocator;
    var scratch = std.heap.ArenaAllocator.init(gpa);
    defer scratch.deinit();
    var subscription: modern.Subscription = .{ .id = modern.Subscription.stdio_id };
    while (true) {
        s.io.checkCancel() catch return;
        const line = (s.reader.interface.takeDelimiter('\n') catch return) orelse return;
        if (line.len > max_message) return;
        defer _ = scratch.reset(.{ .retain_with_limit = 16384 });
        const packet = parse(scratch.allocator(), line) catch return;
        if (s.subscribed.load(.acquire)) switch (subscription.receive(packet)) {
            .changed => {
                s.dirty.store(true, .release);
                continue;
            },
            .closed => {
                s.subscribed.store(false, .release);
                continue;
            },
            .ignored => continue,
            .unrelated => {},
        };
        const expected = s.expected.load(.acquire);
        if (s.session_requests.load(.acquire) and (sessionControl(s, scratch.allocator(), &s.http, packet, expected > 2) catch return)) continue;
        if (notification(s, packet, expected > 1)) continue;
        if (!packet.object.contains("method")) {
            const id = packet.object.get("id") orelse return;
            if ((id == .integer and id.integer == 1) or (expected == 1 and id == .null and packet.object.contains("error"))) {
                // A late discovery reply cannot satisfy initialize.
                if (s.expected.cmpxchgStrong(1, 0, .acq_rel, .acquire) != null) continue;
                s.probe_ready.set(s.io);
            } else {
                if (expected == 0 or id != .integer or id.integer != expected) return;
                s.expected.store(0, .release);
            }
        } else if (expected <= 1) return;
        const bytes = gpa.dupe(u8, line) catch return;
        s.replies.putOne(s.io, bytes) catch {
            gpa.free(bytes);
            return;
        };
    }
}

pub fn notification(s: *Server, packet: V, active: bool) bool {
    if (packet.object.contains("id") or !packet.object.contains("method")) return false;
    if (packet.object.contains("result") or packet.object.contains("error")) return false;
    if (!eq(u8, str(packet, "jsonrpc") catch return false, "2.0")) return false;
    const method = str(packet, "method") catch return false;
    if (eq(u8, method, "notifications/message")) {
        if (s.logging.load(.acquire) and (active or s.session_requests.load(.acquire))) {
            s.logs.receive(s.io, s.name, s.spec.logLevel.?, s.log_sink, packet.object.get("params") orelse return true);
        }
        return true;
    }
    if (s.session_requests.load(.acquire) and eq(u8, method, "notifications/tools/list_changed")) s.dirty.store(true, .release);
    return !active or !eq(u8, method, "notifications/progress");
}

pub fn request(s: *Server, a: A, method: Text, op: Operation) !V {
    const progress = s.active != null and s.progress != null;
    if (!s.stateless()) {
        const meta = if (progress) .{ .progressToken = try std.math.add(i64, s.seq, 1) } else null;
        return exchange(s, a, method, .{ .name = op.name, .arguments = op.arguments, .uri = op.uri, .cursor = op.cursor, ._meta = meta }, &.{});
    }
    const headers = if (s.child == null) try routing.route(a, method, op.name orelse op.uri, op.schema, op.arguments) else &.{};
    var params: modern.Params = .{
        ._meta = .{ .@"io.modelcontextprotocol/clientCapabilities" = s.capabilities },
        .name = op.name,
        .arguments = op.arguments,
        .uri = op.uri,
        .cursor = op.cursor,
    };
    // The stdio reader also sees idle catalog traffic. Only request
    // stateless logs while a host operation owns the response stream.
    const log_request = s.active != null and s.log_capable;
    if (log_request) params._meta.@"io.modelcontextprotocol/logLevel" = s.spec.logLevel;
    for (0..modern.max_rounds + 1) |round_index| {
        try s.io.checkCancel();
        if (progress) params._meta.progressToken = try std.math.add(i64, s.seq, 1);
        s.last_progress = null;
        const reply = blk: {
            s.logging.store(log_request, .release);
            defer s.logging.store(false, .release);
            break :blk try exchange(s, a, method, params, headers);
        };
        const kind = try str(reply, "resultType");
        if (eq(u8, kind, "complete")) {
            if (reply.object.contains("inputRequests") or reply.object.contains("requestState")) return error.InvalidMcpMessage;
            return reply;
        }
        if (!eq(u8, kind, "input_required") or (!eq(u8, method, "tools/call") and !eq(u8, method, "resources/read"))) return error.InvalidMcpMessage;
        if (round_index == modern.max_rounds) return error.McpInputLimit;
        const round = try modern.Round.parse(s.name, s.active orelse return error.InvalidMcpMessage, reply, modern.max_rounds - s.questions, s.handler != null and s.handler.?.url, s.root_uri);
        s.questions += round.count;
        params.inputResponses = try round.respond(s.handler, s.io, a);
        params.requestState = round.state;
    }
    unreachable;
}

pub fn exchange(s: *Server, a: A, method: Text, params: anytype, headers: []const std.http.Header) !V {
    s.seq = try std.math.add(i64, s.seq, 1);
    const bytes = try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .id = s.seq, .method = method, .params = params }, .{ .emit_null_optional_fields = false });
    if (bytes.len > max_message) return error.MessageTooLarge;
    if (s.child != null) {
        if (s.stopping.load(.acquire)) return error.Canceled;
        s.expected.store(s.seq, .release);
        defer s.expected.store(0, .release);
        try writeLine(s, bytes);
        if (s.seq == 1) {
            s.probe_ready.waitTimeout(s.io, .{ .duration = .{ .clock = .awake, .raw = .fromMilliseconds(1000) } }) catch |err| switch (err) {
                error.Timeout => if (s.expected.cmpxchgStrong(1, 0, .acq_rel, .acquire) == null) return error.SessionRequired,
                else => return err,
            };
            if (s.stopping.load(.acquire)) return error.Canceled;
        }
        s.inflight = s.active != null;
        var remaining: usize = max_message;
        for (0..64) |_| {
            const line = try s.replies.getOne(s.io);
            defer s.http.allocator.free(line);
            if (line.len > remaining) return error.MessageTooLarge;
            remaining -= line.len;
            const msg_ = try parse(a, line);
            if (try handlePacket(s, a, msg_)) continue;
            return result(s, msg_);
        }
        return error.InvalidMcpMessage;
    }
    const data = try post(s, &s.http, a, bytes, method, headers);
    return result(s, try parse(a, data));
}

fn reportProgress(s: *Server, params: V) void {
    const reporter = s.progress orelse return;
    const ticket = s.active orelse return;
    if (params != .object or !s.inflight) return;
    const token = params.object.get("progressToken") orelse return;
    if (token != .integer or token.integer != s.seq) return;
    const current = amount(params.object.get("progress") orelse return) orelse return;
    if (s.last_progress) |prior| if (current <= prior) return;
    s.last_progress = current;
    // Keep server text, URLs and other opaque fields out of diagnostics.
    var buf: [128]u8 = undefined;
    const label = if (params.object.get("total")) |raw| blk: {
        const total = amount(raw) orelse return;
        break :blk std.fmt.bufPrint(&buf, "MCP progress {d}/{d}", .{ current, total }) catch return;
    } else std.fmt.bufPrint(&buf, "MCP progress {d}", .{current}) catch return;
    reporter.emit(reporter.context, s.io, .{ .ticket = ticket, .output = label });
}

fn amount(value: V) ?f64 {
    const n: f64 = switch (value) {
        .integer => @floatFromInt(value.integer),
        .float => value.float,
        else => return null,
    };
    return if (n >= 0 and std.math.isFinite(n)) n else null;
}

// A session has exactly one active parent RPC. Never route server input
// during initialization, discovery, or outside that request's transport.
fn handlePacket(s: *Server, a: A, packet: V) anyerror!bool {
    if (!packet.object.contains("method")) return false;
    if (s.stateless() and packet.object.contains("id")) return error.InvalidMcpMessage;
    if (try sessionControl(s, a, &s.http, packet, s.seq > 2)) return true;
    if (!eq(u8, try str(packet, "jsonrpc"), "2.0") or packet.object.contains("result") or packet.object.contains("error")) return error.InvalidMcpMessage;
    const method = try str(packet, "method");
    const id = packet.object.get("id") orelse {
        if (notification(s, packet, true)) return true;
        if (eq(u8, method, "notifications/progress")) reportProgress(s, packet.object.get("params") orelse return true);
        return true;
    };
    if (!eq(u8, method, "elicitation/create")) return error.InvalidMcpMessage;
    const ticket = s.active orelse return error.InputRequired;
    const handler = s.handler orelse return error.InputRequired;
    if (s.questions >= 8 or !eq(u8, s.protocol, version)) return error.InputRequired;
    s.questions += 1;
    const params = packet.object.get("params") orelse return error.InvalidMcpMessage;
    if (try tools.jsonSize(params) > 32768) return error.InputRequired;
    const question = elicitation.Question.parse(s.name, ticket, id, params) catch return error.InputRequired;
    if (question.mode == .url and !handler.url) return error.InputRequired;
    const reply = try elicitation.ask(handler, s.io, a, question);
    const bytes = try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .id = id, .result = reply }, .{});
    if (bytes.len > 32768) return error.MessageTooLarge;
    try sendNote(s, a, &s.http, bytes);
    return true;
}

fn result(s: *Server, response: V) !V {
    const id = response.object.get("id") orelse return error.InvalidMcpMessage;
    const probe = s.seq == 1;
    if (!eq(u8, try str(response, "jsonrpc"), "2.0")) return error.InvalidMcpMessage;
    if (!(probe and id == .null and response.object.contains("error")) and (id != .integer or id.integer != s.seq)) return error.InvalidMcpMessage;
    s.inflight = false;
    if (response.object.contains("error")) {
        if (response.object.contains("result")) return error.InvalidMcpMessage;
        const code = modern.errorCode(response) orelse return error.InvalidMcpMessage;
        if (code == -32020 and s.active != null) s.dirty.store(true, .release);
        if (code == -32022) return error.UnsupportedMcpVersion;
        if (probe and !modern.versionError(code)) return error.SessionRequired;
        if (code == -32042 or code == -32021) return error.InputRequired;
        return error.McpRpcError;
    }
    const value = response.object.get("result") orelse return error.InvalidMcpMessage;
    if (value != .object) return error.InvalidMcpMessage;
    if (!s.stateless() and (value.object.contains("inputRequests") or value.object.contains("resultType"))) return error.InputRequired;
    return value;
}

fn headersFor(s: *Server, client: *std.http.Client, a: A, accept: Text, initialized: bool) !std.ArrayList(std.http.Header) {
    var headers: std.ArrayList(std.http.Header) = .empty;
    try headers.append(a, .{ .name = "Accept", .value = accept });
    if (s.target()) |binding| {
        const store: Store = .{ .dir = s.auth_dir orelse return error.MissingCredentials, .io = s.io };
        const token = try store.access(a, binding, client);
        try headers.append(a, .{ .name = "Authorization", .value = try std.mem.concat(a, u8, &.{ "Bearer ", token }) });
    }
    if (initialized) try headers.append(a, .{ .name = "MCP-Protocol-Version", .value = s.protocol });
    if (s.session) |id| try headers.append(a, .{ .name = "Mcp-Session-Id", .value = id });
    if (s.spec.headers) |map| for (map.object.keys(), map.object.values()) |k, v| try headers.append(a, .{ .name = k, .value = v.string });
    return headers;
}

// The listener has its own HTTP client and per-frame allocations. It can signal
// catalog changes, but cannot resolve a call or request terminal input.
pub fn watchHttp(s: *Server) void {
    var client: std.http.Client = .{ .io = s.io, .allocator = s.http.allocator };
    defer client.deinit();
    var cursor: sse.Resume = .{};
    var delay: u32 = 500;
    var generation: u64 = 0;
    while (true) {
        generation = std.math.add(u64, generation, 1) catch return;
        const outcome = subscribe(s, &client, &cursor, generation) catch |err| switch (err) {
            error.Canceled => return,
            error.OAuthLoginRequired, error.MissingCredentials, error.EndpointMismatch => {
                s.auth_lost.set(s.io);
                s.lost.set(s.io);
                return;
            },
            error.SessionExpired => {
                s.lost.set(s.io);
                return;
            },
            else => false,
        };
        if (outcome or s.stopping.load(.acquire)) return;
        s.io.sleep(.fromMilliseconds(@max(delay, cursor.retry_ms)), .awake) catch return;
        delay = @min(30000, delay * 2);
    }
}

fn subscribe(s: *Server, client: *std.http.Client, cursor: *sse.Resume, generation: u64) !bool {
    var arena = std.heap.ArenaAllocator.init(client.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const modern_stream = s.stateless();
    var subscription: modern.Subscription = .{ .id = try std.fmt.allocPrint(a, "octoii-tools-{d}", .{generation}) };
    var headers = try headersFor(s, client, a, if (modern_stream) "application/json, text/event-stream" else "text/event-stream", true);
    if (modern_stream) {
        try headers.append(a, .{ .name = "Mcp-Method", .value = modern.Subscription.method });
    } else if (cursor.len != 0) try headers.append(a, .{ .name = "Last-Event-ID", .value = try a.dupe(u8, cursor.lastId()) });
    var req = try client.request(if (modern_stream) .POST else .GET, try std.Uri.parse(s.spec.url.?), .{
        .keep_alive = false,
        .redirect_behavior = .unhandled,
        .headers = .{ .content_type = if (modern_stream) .{ .override = "application/json" } else .omit, .accept_encoding = .{ .override = "identity" } },
        .extra_headers = headers.items,
    });
    defer req.deinit();
    if (modern_stream) try sendBody(&req, try subscription.request(a, s.capabilities)) else try req.sendBodiless();
    var response = try req.receiveHead(&.{});
    if (response.head.status == .unauthorized and s.spec.oauth != null) return error.OAuthLoginRequired;
    if (response.head.status == .not_found and s.session != null) return error.SessionExpired;
    if (response.head.status != .ok) return @backingInt(response.head.status) < 500;
    if (!std.ascii.startsWithIgnoreCase(response.head.content_type orelse "", "text/event-stream")) return true;
    var buf: [8192]u8 = undefined;
    var decoder: sse.Decoder = .{ .reader = response.reader(&buf) };
    var frame = std.heap.ArenaAllocator.init(client.allocator);
    defer frame.deinit();
    while (true) {
        try s.io.checkCancel();
        defer _ = frame.reset(.{ .retain_with_limit = 16384 });
        decoder.budget = sse.max_wire;
        const data = try decoder.frame(frame.allocator(), cursor);
        if (data.len == 0) continue;
        const packet = try parse(frame.allocator(), data);
        if (modern_stream) {
            switch (subscription.receive(packet)) {
                .changed => s.dirty.store(true, .release),
                .closed => return true,
                .unrelated, .ignored => {},
            }
        } else if (!try sessionControl(s, frame.allocator(), client, packet, false)) _ = notification(s, packet, false);
    }
}

fn sendBody(req: *std.http.Client.Request, body: Text) !void {
    req.transfer_encoding = .{ .content_length = body.len };
    var writer = try req.sendBodyUnflushed(&.{});
    try writer.writer.writeAll(body);
    try writer.end();
    try req.connection.?.flush();
}

fn post(s: *Server, client: *std.http.Client, a: A, body: Text, method: ?Text, extra: []const std.http.Header) !Text {
    const note = method == null;
    const initializing = !note and eq(u8, method.?, "initialize");
    var headers = try headersFor(s, client, a, "application/json, text/event-stream", !initializing);
    try headers.appendSlice(a, extra);
    var req = try client.request(.POST, try std.Uri.parse(s.spec.url.?), .{ .keep_alive = false, .redirect_behavior = .unhandled, .headers = .{ .content_type = .{ .override = "application/json" }, .accept_encoding = .{ .override = "identity" } }, .extra_headers = headers.items });
    defer req.deinit();
    try sendBody(&req, body);
    if (!note) s.inflight = s.active != null;
    var response = try req.receiveHead(&.{});
    if (response.head.status == .unauthorized and s.spec.oauth != null) return error.OAuthLoginRequired;
    if (note and response.head.status == .accepted) return "";
    if (!note and s.stateless() and response.head.status != .ok) {
        const status = @backingInt(response.head.status);
        if (status != 400 and status != 404 and status != 405) return error.McpTransport;
        var error_buf: [4096]u8 = undefined;
        const data = try response.reader(&error_buf).allocRemaining(a, .limited(65536));
        const code = if (parse(a, data)) |packet| modern.errorCode(packet) else |err| switch (err) {
            error.OutOfMemory => return err,
            else => null,
        };
        if (s.seq == 1 and !modern.versionError(code orelse 0)) return error.SessionRequired;
        if (code == null) return error.McpTransport;
        s.inflight = false;
        if (code == -32020 and s.active != null) s.dirty.store(true, .release);
        if (code == -32022) return error.UnsupportedMcpVersion;
        if (code == -32021) return error.InputRequired;
        return error.McpRpcError;
    }
    if (response.head.status != .ok) return error.McpTransport;
    if (initializing) {
        var iter = response.head.iterateHeaders();
        while (iter.next()) |h| if (std.ascii.eqlIgnoreCase(h.name, "mcp-session-id")) {
            if (h.value.len == 0 or h.value.len > 1024) return error.InvalidMcpMessage;
            for (h.value) |ch| if (ch < 33 or ch > 126) return error.InvalidMcpMessage;
            s.session = try a.dupe(u8, h.value);
        };
    }
    const streaming = std.ascii.startsWithIgnoreCase(response.head.content_type orelse "", "text/event-stream");
    var buf: [8192]u8 = undefined;
    const reader = response.reader(&buf);
    if (note) return "";
    if (streaming) {
        var decoder: sse.Decoder = .{ .reader = reader };
        var cursor: sse.Resume = .{};
        for (0..4096) |_| {
            const data = try decoder.frame(a, &cursor);
            if (data.len == 0) continue;
            const packet = try parse(a, data);
            if (!try handlePacket(s, a, packet)) return data;
        }
        return error.InvalidMcpMessage;
    }
    return reader.allocRemaining(a, .limited(max_message));
}
