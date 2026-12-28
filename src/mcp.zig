//! Host-owned MCP tool client. Only validated, ready definitions enter a Thread.
const std = @import("std");
const tools = @import("tools.zig");
const msg = @import("message.zig");
const wire = @import("message/wire.zig");
const json = std.json;
const A = std.mem.Allocator;
const Io = std.Io;
const V = json.Value;
const Text = []const u8;
const eq = std.mem.eql;
const version = "2025-11-25";
const max_message = 2 * 1024 * 1024;

fn parse(a: A, data: Text) !V {
    try wire.checkJsonBounds(a, data, max_message, 65536);
    const root = try json.parseFromSliceLeaky(V, a, data, .{ .allocate = .alloc_always });
    if (root != .object) return error.InvalidMcpMessage;
    return root;
}
fn str(v: V, key: Text) !Text {
    if (v != .object) return error.InvalidMcpMessage;
    const value = v.object.get(key) orelse return error.InvalidMcpMessage;
    return if (value == .string) value.string else error.InvalidMcpMessage;
}
const Spec = struct {
    command: ?Text = null,
    args: []const Text = &.{},
    cwd: ?Text = null,
    env: ?V = null,
    url: ?Text = null,
    headers: ?V = null,
    description: ?Text = null,
    enabled: bool = true,

    fn validate(self: Spec) !void {
        if ((self.command == null) == (self.url == null)) return error.InvalidMcpConfig;
        if (self.command) |command| {
            if (command.len == 0 or self.headers != null or self.args.len > 256) return error.InvalidMcpConfig;
            for (self.args) |arg| if (std.mem.findScalar(u8, arg, 0) != null) return error.InvalidMcpConfig;
            if (std.mem.findScalar(u8, command, 0) != null or std.mem.findScalar(u8, self.cwd orelse "", 0) != null) return error.InvalidMcpConfig;
        } else {
            if (self.args.len != 0 or self.cwd != null or self.env != null) return error.InvalidMcpConfig;
            const uri = try std.Uri.parse(self.url.?);
            if (uri.host == null or uri.user != null or uri.password != null or uri.fragment != null or (!eq(u8, uri.scheme, "https") and !eq(u8, uri.scheme, "http"))) return error.InvalidMcpConfig;
        }
        if (self.env orelse self.headers) |map| {
            if (map != .object or map.object.count() > 64) return error.InvalidMcpConfig;
            for (map.object.keys(), map.object.values()) |key, value| {
                if (value != .string or key.len == 0 or std.mem.findAny(u8, key, "=:\r\n\x00") != null or std.mem.findScalar(u8, value.string, 0) != null) return error.InvalidMcpConfig;
                if (self.headers != null) {
                    for (key) |ch| if (!std.ascii.isAlphanumeric(ch) and ch != '-') return error.InvalidMcpConfig;
                    for ([_]Text{ "Host", "Content-Length", "Transfer-Encoding", "Connection", "Content-Type", "Accept", "Mcp-Session-Id", "MCP-Protocol-Version" }) |reserved| if (std.ascii.eqlIgnoreCase(key, reserved)) return error.InvalidMcpConfig;
                    if (std.mem.findAny(u8, value.string, "\r\n") != null or !std.mem.startsWith(u8, self.url.?, "https://")) return error.InvalidMcpConfig;
                }
            }
        }
    }
};

pub const Client = struct {
    servers: []Server,
    definitions: []const tools.ToolDefinition = &.{},
    directory: std.ArrayList(tools.ToolDefinition) = .empty,
    changed: bool = false,

    pub fn init(a: A, gpa: A, io: Io, bytes: Text) !Client {
        const root = try parse(a, bytes);
        if (root.object.count() == 0) return .{ .servers = &.{} };
        if (root.object.count() != 1) return error.InvalidMcpConfig;
        const list = root.object.get("mcpServers") orelse return error.InvalidMcpConfig;
        if (list != .object or list.object.count() > 16) return error.InvalidMcpConfig;
        const servers = try a.alloc(Server, list.object.count());
        for (list.object.keys(), list.object.values(), servers) |name, v, *dest| {
            if (name.len == 0 or name.len > 128 or std.mem.findScalar(u8, name, '.') != null or eq(u8, name, "execute") or std.meta.stringToEnum(tools.Builtin, name) != null) return error.InvalidMcpConfig;
            for (name) |ch| if (ch < 33 or ch == 127) return error.InvalidMcpConfig;
            const spec = try json.parseFromValueLeaky(Spec, a, v, .{});
            try spec.validate();
            dest.* = .{ .name = name, .spec = spec, .io = io, .arena = .init(gpa), .http = .{ .allocator = gpa, .io = io } };
        }
        return .{ .servers = servers };
    }
    pub fn deinit(self: *Client) void {
        if (self.servers.len != 0) self.directory.deinit(self.servers[0].http.allocator);
        for (self.servers) |*server| server.close();
    }
    pub fn disconnected(self: *const Client) bool {
        for (self.servers) |s| if (s.spec.enabled and !s.connected) return true;
        return false;
    }

    fn publish(self: *Client) void {
        self.directory.clearRetainingCapacity();
        for (self.servers) |s| if (s.connected) {
            self.directory.appendSliceAssumeCapacity(s.defs);
        };
        self.definitions = self.directory.items;
        self.changed = true;
    }

    /// Reconnect only unavailable servers. The caller serializes calls and
    /// directory updates. Never replay an interrupted RPC on a new session.
    pub fn connect(self: *Client, io: Io, base: *const std.process.Environ.Map) !void {
        if (!self.disconnected()) return;
        const Outcome = union(enum) { ready: ?*Server, deadline: void };
        var buf: [17]Outcome = undefined;
        var select = Io.Select(Outcome).init(io, &buf);
        var connecting: [16]*Server = undefined;
        var started: usize = 0;
        errdefer for (connecting[0..started]) |s| s.stop();
        {
            defer select.cancelDiscard();
            try select.concurrent(.deadline, timeout, .{ io, @as(i64, 2000) });
            for (self.servers) |*s| if (s.spec.enabled and !s.connected) {
                s.stop();
                _ = s.arena.reset(.free_all);
                s.defs = &.{};
                s.session = null;
                s.protocol = version;
                s.seq = 0;
                try select.concurrent(.ready, Server.start, .{ s, base });
                connecting[started] = s;
                started += 1;
            };
            var count = started;
            while (count != 0) : (count -= 1) switch (try select.await()) {
                .deadline => break,
                .ready => {},
            };
        }
        var total: usize = 0;
        for (self.servers) |*s| {
            if (s.connected) total += s.defs.len else s.stop();
        }
        try self.directory.ensureTotalCapacity(self.servers[0].http.allocator, total);
        self.publish();
    }

    pub fn call(ctx: *anyopaque, io: Io, a: A, invoke: tools.Invocation, timestamp: u64) !tools.ToolResult {
        const self: *Client = @ptrCast(@alignCast(ctx));
        const dot = std.mem.findScalar(u8, invoke.name, '.') orelse return error.UnknownTool;
        for (self.servers) |*s| if (eq(u8, s.name, invoke.name[0..dot]) and s.connected) {
            const Outcome = union(enum) { reply: anyerror!tools.ToolResult, deadline: void };
            var buf: [2]Outcome = undefined;
            var select = Io.Select(Outcome).init(io, &buf);
            // An interrupted stream may still contain a late RPC reply. Retire
            // the transport only after the in-flight reader has stopped.
            defer if (!s.connected) {
                self.publish();
            };
            errdefer s.stop();
            const outcome = blk: {
                defer select.cancelDiscard();
                try select.concurrent(.deadline, timeout, .{ io, @as(i64, 30000) });
                try select.concurrent(.reply, Server.invoke, .{ s, a, invoke, timestamp, invoke.name[dot + 1 ..] });
                break :blk try select.await();
            };
            switch (outcome) {
                .reply => |reply| return reply catch |err| switch (err) {
                    error.OutOfMemory => return err,
                    error.McpRpcError => failed(a, invoke, timestamp, .failed, "MCP request failed."),
                    else => blk: {
                        s.stop();
                        break :blk failed(a, invoke, timestamp, .interrupted, "MCP result unavailable. The operation may have completed.");
                    },
                },
                .deadline => {
                    s.stop();
                    return failed(a, invoke, timestamp, .interrupted, "MCP call timed out. The operation may have completed.");
                },
            }
        };
        return failed(a, invoke, timestamp, .failed, "MCP server is unavailable.");
    }
};

fn timeout(io: Io, ms: i64) void {
    io.sleep(.fromMilliseconds(ms), .awake) catch {};
}
fn failed(a: A, call: tools.Invocation, ts: u64, status: tools.ToolStatus, reason: Text) !tools.ToolResult {
    return .{ .ticket = call.ticket, .timestamp = ts, .status = status, .output = &.{}, .diagnostics = try a.dupe(msg.Diagnostic, &.{.{ .severity = .@"error", .code = @tagName(status), .message = reason }}) };
}

const Server = struct {
    name: Text,
    spec: Spec,
    io: Io,
    arena: std.heap.ArenaAllocator,
    http: std.http.Client,
    child: ?std.process.Child = null,
    reader: Io.File.Reader = undefined,
    connected: bool = false,
    seq: i64 = 0,
    session: ?Text = null,
    protocol: Text = version,
    defs: []const tools.ToolDefinition = &.{},

    fn stop(s: *Server) void {
        if (s.child) |*child| child.kill(s.io);
        s.child = null;
        s.connected = false;
    }
    fn close(s: *Server) void {
        s.stop();
        s.http.deinit();
        s.arena.deinit();
    }
    fn start(s: *Server, base: *const std.process.Environ.Map) ?*Server {
        s.open(base) catch return null;
        s.connected = true;
        return s;
    }
    fn open(s: *Server, base: *const std.process.Environ.Map) !void {
        const a = s.arena.allocator();
        if (s.spec.command) |command| {
            var env = std.process.Environ.Map.init(a);
            for ([_]Text{ "HOME", "PATH", "LANG", "TMPDIR", "USER" }) |key| if (base.get(key)) |value| try env.put(key, value);
            if (s.spec.env) |map| for (map.object.keys(), map.object.values()) |key, value| try env.put(key, value.string);
            const argv = try std.mem.concat(a, Text, &.{ &.{command}, s.spec.args });
            s.child = try std.process.spawn(s.io, .{ .argv = argv, .environ_map = &env, .stdin = .pipe, .stdout = .pipe, .stderr = .ignore, .cwd = .{ .path = s.spec.cwd orelse "." } });
            s.reader = s.child.?.stdout.?.readerStreaming(s.io, try a.alloc(u8, max_message + 1));
        }
        const intro = try s.rpc(a, "initialize", .{ .protocolVersion = version, .capabilities = V{ .object = .empty }, .clientInfo = .{ .name = "octoii", .version = "0.1.0-dev" } });
        s.protocol = try str(intro, "protocolVersion");
        if (!eq(u8, s.protocol, version) and !eq(u8, s.protocol, "2025-06-18") and !eq(u8, s.protocol, "2025-03-26") and !eq(u8, s.protocol, "2024-11-05")) return error.UnsupportedMcpVersion;
        const caps = intro.object.get("capabilities") orelse return error.InvalidMcpMessage;
        if (caps != .object) return error.InvalidMcpMessage;
        const note = "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}";
        if (s.child) |child| try child.stdin.?.writeStreamingAll(s.io, note ++ "\n") else _ = try s.post(a, note, true);
        if (!caps.object.contains("tools")) return;
        var list: std.ArrayList(tools.ToolDefinition) = .empty;
        var cursor: ?Text = null;
        var budget: usize = 512 * 1024;
        for (0..32) |_| {
            const page = try s.rpc(a, "tools/list", .{ .cursor = cursor });
            const array = page.object.get("tools") orelse return error.InvalidMcpMessage;
            if (array != .array) return error.InvalidMcpMessage;
            for (array.array.items) |item| {
                const local = try str(item, "name");
                const input = item.object.get("inputSchema") orelse return error.InvalidMcpMessage;
                const output = item.object.get("outputSchema");
                const desc = if (item.object.contains("description")) try str(item, "description") else "";
                if (local.len == 0 or s.name.len + 1 + local.len > 256 or input != .object or (output != null and output.? != .object) or list.items.len >= 512 or desc.len > 32768) return error.InvalidMcpMessage;
                for (local) |ch| if (ch < 32 or ch == 127) return error.InvalidMcpMessage;
                const size = try tools.jsonSize(input) + desc.len + local.len + (if (output) |schema| try tools.jsonSize(schema) else 0);
                if (size > budget) return error.DirectoryLimit;
                budget -= size;
                const name = try std.mem.concat(a, u8, &.{ s.name, ".", local });
                for (list.items) |old| if (eq(u8, old.name, name)) return error.DuplicateTool;
                try list.append(a, .{ .name = name, .description = desc, .input_schema = input, .output_schema = output });
            }
            if (!page.object.contains("nextCursor")) {
                s.defs = list.items;
                return;
            }
            cursor = try str(page, "nextCursor");
        }
        return error.DirectoryLimit;
    }

    fn rpc(s: *Server, a: A, method: Text, params: anytype) !V {
        s.seq = try std.math.add(i64, s.seq, 1);
        const bytes = try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .id = s.seq, .method = method, .params = params }, .{ .emit_null_optional_fields = false });
        if (bytes.len > max_message) return error.MessageTooLarge;
        if (s.child) |child| {
            try child.stdin.?.writeStreamingAll(s.io, try std.mem.concat(a, u8, &.{ bytes, "\n" }));
            for (0..64) |_| {
                const line = (try s.reader.interface.takeDelimiter('\n')) orelse return error.EndOfStream;
                const msg_ = try parse(a, line);
                if (!msg_.object.contains("id") and msg_.object.contains("method")) continue;
                return s.result(msg_);
            }
            return error.InvalidMcpMessage;
        }
        const data = try s.post(a, bytes, false);
        return s.result(try parse(a, data));
    }

    fn result(s: *Server, response: V) !V {
        const id = response.object.get("id") orelse return error.InvalidMcpMessage;
        if (!eq(u8, try str(response, "jsonrpc"), "2.0") or id != .integer or id.integer != s.seq) return error.InvalidMcpMessage;
        if (response.object.contains("error")) return error.McpRpcError;
        const value = response.object.get("result") orelse return error.InvalidMcpMessage;
        if (value != .object) return error.InvalidMcpMessage;
        return value;
    }

    fn post(s: *Server, a: A, body: Text, note: bool) !Text {
        var headers: std.ArrayList(std.http.Header) = .empty;
        try headers.append(a, .{ .name = "Accept", .value = "application/json, text/event-stream" });
        if (s.seq > 1 or note) try headers.append(a, .{ .name = "MCP-Protocol-Version", .value = s.protocol });
        if (s.session) |id| try headers.append(a, .{ .name = "Mcp-Session-Id", .value = id });
        if (s.spec.headers) |map| for (map.object.keys(), map.object.values()) |k, v| try headers.append(a, .{ .name = k, .value = v.string });
        var req = try s.http.request(.POST, try std.Uri.parse(s.spec.url.?), .{ .keep_alive = false, .redirect_behavior = .unhandled, .headers = .{ .content_type = .{ .override = "application/json" }, .accept_encoding = .{ .override = "identity" } }, .extra_headers = headers.items });
        defer req.deinit();
        req.transfer_encoding = .{ .content_length = body.len };
        var writer = try req.sendBodyUnflushed(&.{});
        try writer.writer.writeAll(body);
        try writer.end();
        try req.connection.?.flush();
        var response = try req.receiveHead(&.{});
        if (note and response.head.status == .accepted) return "";
        if (response.head.status != .ok) return error.McpTransport;
        if (s.seq == 1 and !note) {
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
            var event: std.ArrayList(u8) = .empty;
            for (0..4096) |_| {
                const line = std.mem.trimEnd(u8, try reader.takeDelimiterExclusive('\n'), "\r");
                if (line.len == 0 and event.items.len != 0) {
                    const packet = try parse(a, event.items);
                    if (packet.object.contains("id")) return event.items;
                    event.clearRetainingCapacity();
                } else if (std.mem.startsWith(u8, line, "data:")) {
                    if (line.len + event.items.len > max_message) return error.MessageTooLarge;
                    try event.appendSlice(a, std.mem.trimStart(u8, line[5..], " "));
                    try event.append(a, '\n');
                }
            }
            return error.InvalidMcpMessage;
        }
        return reader.allocRemaining(a, .limited(max_message));
    }

    fn invoke(s: *Server, a: A, call: tools.Invocation, ts: u64, local: Text) !tools.ToolResult {
        const r = try s.rpc(a, "tools/call", .{ .name = local, .arguments = call.arguments });
        const blocks = r.object.get("content") orelse return error.InvalidMcpMessage;
        if (blocks != .array or blocks.array.items.len > 128) return error.InvalidMcpMessage;
        var output: std.ArrayList(msg.Content) = .empty;
        for (blocks.array.items) |block| {
            if (!eq(u8, try str(block, "type"), "text")) return error.UnsupportedMcpContent;
            try output.append(a, .{ .text = .{ .text = try str(block, "text") } });
        }
        const is_error = r.object.get("isError") orelse V{ .bool = false };
        if (is_error != .bool) return error.InvalidMcpMessage;
        return .{ .ticket = call.ticket, .status = if (is_error.bool) .failed else .completed, .output = output.items, .structured_output = r.object.get("structuredContent"), .timestamp = ts };
    }
};

test "server configuration is inert and rejects ambiguous launch targets" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var client = try Client.init(a, t.allocator, t.io,
        \\{"mcpServers":{"sample":{"command":"not-started","args":["--stdio"]},"disabled":{"url":"https://example.invalid","enabled":false}}}
    );
    defer client.deinit();
    try t.expectEqual(2, client.servers.len);
    try t.expectEqual(null, client.servers[0].child);
    try t.expectEqual(0, client.definitions.len);
    for ([_][]const u8{
        \\{"mcpServers":{"sample":{"command":"demo","url":"https://example.invalid"}}}
        ,
        \\{"mcpServers":{"execute":{"command":"demo"}}}
        ,
        \\{"mcpServers":{"sample":{"url":"https://example.invalid","headers":{"Connection":"upgrade"}}}}
        ,
    }) |bytes| try t.expectError(error.InvalidMcpConfig, Client.init(a, t.allocator, t.io, bytes));
}

test "fuzz bounded MCP documents" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            var buf: [4096]u8 = undefined;
            _ = parse(arena.allocator(), buf[0..smith.slice(&buf)]) catch {};
        }
    }.check, .{});
}
