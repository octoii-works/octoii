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
const elicitation = @import("mcp/elicitation.zig");
const resources = @import("mcp/resources.zig");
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

/// Delivered on the operation worker. The callback must copy borrowed text.
pub const Progress = struct {
    context: *anyopaque,
    emit: *const fn (*anyopaque, Io, tools.Progress) void,
};

pub const Client = struct {
    progress: ?Progress = null,
    servers: []Server,
    grace_ms: u32 = 2000,
    connection_timeout_ms: u32 = 30000,
    handler: ?elicitation.Handler = null,
    helpers: []tools.ToolDefinition = &.{},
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
            if (name.len == 0 or name.len > 128 or std.mem.findScalar(u8, name, '.') != null or eq(u8, name, "mcp") or eq(u8, name, "execute") or std.meta.stringToEnum(tools.Builtin, name) != null) return error.InvalidMcpConfig;
            for (name) |ch| if (ch < 33 or ch == 127) return error.InvalidMcpConfig;
            const spec = try json.parseFromValueLeaky(Spec, a, v, .{});
            try spec.validate();
            dest.* = .{ .name = name, .spec = spec, .io = io, .arena = .init(gpa), .http = .{ .allocator = gpa, .io = io } };
        }
        return .{ .servers = servers, .helpers = try resources.definitions(a, servers.len) };
    }
    pub fn deinit(self: *Client) void {
        if (self.servers.len != 0) self.directory.deinit(self.servers[0].http.allocator);
        for (self.servers) |*server| server.close();
    }
    pub fn disconnected(self: *const Client) bool {
        for (self.servers) |*s| if (s.spec.enabled and !s.connected) return true;
        return false;
    }

    fn publish(self: *Client) void {
        self.directory.clearRetainingCapacity();
        for (self.servers) |*s| if (s.connected) {
            self.directory.appendSliceAssumeCapacity(s.defs);
        };
        for (self.helpers) |*helper| {
            const names = resources.names(helper);
            names.clearRetainingCapacity();
            for (self.servers) |*s| if (s.connected and s.resources_enabled) {
                names.appendAssumeCapacity(.{ .string = s.name });
            };
            if (names.items.len != 0) self.directory.appendAssumeCapacity(helper.*);
        }
        self.definitions = self.directory.items;
        self.changed = true;
    }

    /// Finish background handshakes on the serial caller. Server storage is
    /// stable until deinit, which joins any worker still using its arena.
    pub fn poll(self: *Client) !void {
        var update = false;
        for (self.servers) |*s| {
            if (s.pending) |*future| {
                if (!s.ready.isSet()) continue;
                update = true;
                const result = future.await(s.io);
                s.pending = null;
                result catch |err| {
                    s.stop();
                    s.failure = err;
                    continue;
                };
                s.connected = true;
            }
            if (s.connected and s.dirty) {
                update = true;
                s.dirty = false;
                s.timed(true, 2000) catch |err| {
                    s.stop();
                    s.failure = err;
                };
            }
        }
        if (update) self.publish();
    }

    pub fn setEnabled(self: *Client, name: Text, enabled: bool, io: Io, base: *const std.process.Environ.Map) !void {
        for (self.servers) |*s| if (eq(u8, name, s.name)) {
            if (s.spec.enabled == enabled) return;
            s.stop();
            s.spec.enabled = enabled;
            s.failure = null;
            if (enabled) return self.launch(io, base, name);
            self.publish();
            return;
        };
        return error.UnknownMcpServer;
    }

    /// All new attempts share one foreground grace period. Existing attempts
    /// continue in the background without charging a second startup delay.
    pub fn connect(self: *Client, io: Io, base: *const std.process.Environ.Map) !void {
        return self.launch(io, base, null);
    }

    fn launch(self: *Client, io: Io, base: *const std.process.Environ.Map, name: ?Text) !void {
        if (self.servers.len == 0) return;
        // Publication and withdrawal cannot fail midway through a directory.
        try self.directory.ensureTotalCapacity(self.servers[0].http.allocator, self.helpers.len + 512 * self.servers.len);
        const deadline: Io.Timeout = .{ .deadline = .fromNow(io, .{ .clock = .awake, .raw = .fromMilliseconds(self.grace_ms) }) };
        var started: [16]*Server = undefined;
        var count: usize = 0;
        for (self.servers) |*s| {
            if (!s.spec.enabled or s.connected or s.pending != null or (name != null and !eq(u8, name.?, s.name))) continue;
            s.stop();
            _ = s.arena.reset(.free_all);
            s.defs = &.{};
            s.session = null;
            s.resources_enabled = false;
            s.protocol = version;
            s.handler = self.handler;
            s.progress = self.progress;
            s.inflight = false;
            s.seq = 0;
            s.failure = null;
            s.dirty = false;
            s.ready.reset();
            s.env = .init(s.arena.allocator());
            if (s.spec.command != null) {
                for ([_]Text{ "HOME", "PATH", "LANG", "TMPDIR", "USER" }) |key| if (base.get(key)) |value| try s.env.put(key, value);
                if (s.spec.env) |map| for (map.object.keys(), map.object.values()) |key, value| try s.env.put(key, value.string);
            }
            s.pending = try io.concurrent(Server.start, .{ s, self.connection_timeout_ms });
            started[count] = s;
            count += 1;
        }
        for (started[0..count]) |s| s.ready.waitTimeout(io, deadline) catch |err| switch (err) {
            error.Timeout => break,
            else => return err,
        };
        try self.poll();
    }

    pub fn call(ctx: *anyopaque, io: Io, a: A, invoke: tools.Invocation, timestamp: u64) !tools.ToolResult {
        const self: *Client = @ptrCast(@alignCast(ctx));
        const dot = std.mem.findScalar(u8, invoke.name, '.') orelse return error.UnknownTool;
        const local = invoke.name[dot + 1 ..];
        const resource = if (eq(u8, invoke.name[0..dot], "mcp"))
            resources.Request.parse(local, invoke.arguments) catch return failed(a, invoke, timestamp, .failed, "Invalid MCP resource request.")
        else
            null;
        const server = if (resource) |r| r.server else invoke.name[0..dot];
        for (self.servers) |*s| if (eq(u8, s.name, server) and s.connected) {
            if (resource != null and !s.resources_enabled) return failed(a, invoke, timestamp, .failed, "MCP resources are unavailable on this server.");
            const Outcome = union(enum) { reply: anyerror!tools.ToolResult, deadline: void };
            var buf: [2]Outcome = undefined;
            var select = Io.Select(Outcome).init(io, &buf);
            // An interrupted stream may still contain a late RPC reply. Retire
            // the transport only after the in-flight reader has stopped.
            defer if (!s.connected) {
                self.publish();
            };
            errdefer {
                s.cancelCall(a);
                s.stop();
            }
            const outcome = blk: {
                defer select.cancelDiscard();
                try select.concurrent(.deadline, timeout, .{ io, @as(i64, 30000) });
                try select.concurrent(.reply, Server.invoke, .{ s, a, invoke, timestamp, local, resource });
                break :blk try select.await();
            };
            switch (outcome) {
                .reply => |reply| return reply catch |err| switch (err) {
                    error.OutOfMemory => return err,
                    error.InputRequired => blk: {
                        s.stop();
                        break :blk tools.ToolResult{ .ticket = invoke.ticket, .timestamp = timestamp, .status = .failed, .output = &.{}, .diagnostics = try a.dupe(msg.Diagnostic, &.{.{ .severity = .@"error", .code = "input_required", .message = "MCP requires interactive input. The operation was not retried." }}) };
                    },
                    error.InvalidMcpContent, error.UnsupportedMcpContent => failed(a, invoke, timestamp, .failed, "Invalid or unsupported MCP content. The operation may have completed."),
                    error.InvalidResource => failed(a, invoke, timestamp, .failed, "Invalid or oversized MCP resource result."),
                    error.McpRpcError => failed(a, invoke, timestamp, .failed, "MCP request failed."),
                    else => blk: {
                        s.stop();
                        break :blk failed(a, invoke, timestamp, .interrupted, "MCP result unavailable. The operation may have completed.");
                    },
                },
                .deadline => {
                    s.cancelCall(a);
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
    failure: ?anyerror = null,
    pending: ?Io.Future(anyerror!void) = null,
    ready: Io.Event = .unset,
    env: std.process.Environ.Map = undefined,
    dirty: bool = false,
    list_arena: ?std.heap.ArenaAllocator = null,
    resources_enabled: bool = false,
    handler: ?elicitation.Handler = null,
    active: ?@import("ids.zig").Ticket = null,
    questions: usize = 0,
    inflight: bool = false,
    progress: ?Progress = null,
    last_progress: ?f64 = null,
    seq: i64 = 0,
    session: ?Text = null,
    protocol: Text = version,
    defs: []const tools.ToolDefinition = &.{},

    fn sendCancellation(s: *Server, a: A) anyerror!void {
        const bytes = try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .method = "notifications/cancelled", .params = .{ .requestId = s.seq } }, .{});
        if (s.child) |child| {
            try child.stdin.?.writeStreamingAll(s.io, try std.mem.concat(a, u8, &.{ bytes, "\n" }));
        } else _ = try s.post(a, bytes, true);
    }

    // Best effort only. The peer may already have applied the operation.
    fn cancelCall(s: *Server, a: A) void {
        if (!s.inflight) return;
        s.inflight = false;
        const Outcome = union(enum) { sent: anyerror!void, deadline: void };
        var buf: [2]Outcome = undefined;
        var select = Io.Select(Outcome).init(s.io, &buf);
        defer select.cancelDiscard();
        select.concurrent(.deadline, timeout, .{ s.io, @as(i64, 300) }) catch return;
        select.concurrent(.sent, Server.sendCancellation, .{ s, a }) catch return;
        _ = select.await() catch return;
    }

    fn stop(s: *Server) void {
        if (s.pending) |*future| {
            _ = future.cancel(s.io) catch {};
            s.pending = null;
        }
        if (s.list_arena) |*arena| arena.deinit();
        s.list_arena = null;
        s.defs = &.{};
        if (s.child) |*child| child.kill(s.io);
        s.child = null;
        s.connected = false;
    }
    fn close(s: *Server) void {
        s.stop();
        s.http.deinit();
        s.arena.deinit();
    }
    fn start(s: *Server, ms: u32) anyerror!void {
        defer s.ready.set(s.io);
        try s.timed(false, ms);
    }

    fn timed(s: *Server, refresh: bool, ms: u32) !void {
        const Outcome = union(enum) { finished: anyerror!void, deadline: void };
        var buf: [2]Outcome = undefined;
        var select = Io.Select(Outcome).init(s.io, &buf);
        defer select.cancelDiscard();
        try select.concurrent(.deadline, timeout, .{ s.io, @as(i64, ms) });
        try select.concurrent(.finished, Server.discover, .{ s, refresh });
        return switch (try select.await()) {
            .finished => |reply| reply,
            .deadline => error.Timeout,
        };
    }

    fn discover(s: *Server, refresh: bool) anyerror!void {
        if (refresh) return s.listTools();
        const a = s.arena.allocator();
        if (s.spec.command) |command| {
            const argv = try std.mem.concat(a, Text, &.{ &.{command}, s.spec.args });
            s.child = try std.process.spawn(s.io, .{ .argv = argv, .environ_map = &s.env, .stdin = .pipe, .stdout = .pipe, .stderr = .ignore, .cwd = .{ .path = s.spec.cwd orelse "." } });
            s.reader = s.child.?.stdout.?.readerStreaming(s.io, try a.alloc(u8, max_message + 1));
        }
        const capabilities: V = if (s.handler) |h| try parse(a, if (h.url)
            \\{"elicitation":{"form":{},"url":{}}}
        else
            \\{"elicitation":{"form":{}}}
        ) else .{ .object = .empty };
        const intro = try s.rpc(a, "initialize", .{ .protocolVersion = version, .capabilities = capabilities, .clientInfo = .{ .name = "octoii", .version = "0.1.0-dev" } });
        s.protocol = try str(intro, "protocolVersion");
        if (!eq(u8, s.protocol, version) and !eq(u8, s.protocol, "2025-06-18") and !eq(u8, s.protocol, "2025-03-26") and !eq(u8, s.protocol, "2024-11-05")) return error.UnsupportedMcpVersion;
        const caps = intro.object.get("capabilities") orelse return error.InvalidMcpMessage;
        if (caps != .object) return error.InvalidMcpMessage;
        const note = "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}";
        if (s.child) |child| try child.stdin.?.writeStreamingAll(s.io, note ++ "\n") else _ = try s.post(a, note, true);
        if (caps.object.get("resources")) |cap| {
            if (cap != .object) return error.InvalidMcpMessage;
            s.resources_enabled = true;
        }
        if (!caps.object.contains("tools")) return;
        try s.listTools();
    }

    fn listTools(s: *Server) !void {
        var arena = std.heap.ArenaAllocator.init(s.http.allocator);
        errdefer arena.deinit();
        const a = arena.allocator();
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
                if (s.list_arena) |*old| old.deinit();
                s.list_arena = arena;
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
            s.inflight = s.active != null;
            var remaining: usize = max_message;
            for (0..64) |_| {
                const line = (try s.reader.interface.takeDelimiter('\n')) orelse return error.EndOfStream;
                if (line.len > remaining) return error.MessageTooLarge;
                remaining -= line.len;
                const msg_ = try parse(a, line);
                if (try s.handlePacket(a, msg_)) continue;
                return s.result(msg_);
            }
            return error.InvalidMcpMessage;
        }
        const data = try s.post(a, bytes, false);
        return s.result(try parse(a, data));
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
        if (!eq(u8, try str(packet, "jsonrpc"), "2.0") or packet.object.contains("result") or packet.object.contains("error")) return error.InvalidMcpMessage;
        const method = try str(packet, "method");
        const id = packet.object.get("id") orelse {
            if (eq(u8, method, "notifications/tools/list_changed")) s.dirty = true;
            if (eq(u8, method, "notifications/progress")) s.reportProgress(packet.object.get("params") orelse return true);
            return true;
        };
        if (!eq(u8, method, "elicitation/create")) return error.InvalidMcpMessage;
        const ticket = s.active orelse return error.InputRequired;
        const handler = s.handler orelse return error.InputRequired;
        if (s.questions >= 8 or !eq(u8, s.protocol, version) and !eq(u8, s.protocol, "2025-06-18")) return error.InputRequired;
        s.questions += 1;
        const params = packet.object.get("params") orelse return error.InvalidMcpMessage;
        if (try tools.jsonSize(params) > 32768) return error.InputRequired;
        const question = elicitation.Question.parse(s.name, ticket, id, params) catch return error.InputRequired;
        if (question.mode == .url and (!handler.url or !eq(u8, s.protocol, version))) return error.InputRequired;
        const reply = try handler.ask(handler.context, s.io, a, question);
        const content = if (reply == .accept) reply.accept else null;
        if (reply == .accept) switch (question.mode) {
            .form => try question.validate(content orelse return error.InvalidAnswer),
            .url => if (content != null) return error.InvalidAnswer,
        };
        const bytes = try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .id = id, .result = .{ .action = @tagName(reply), .content = content } }, .{ .emit_null_optional_fields = false });
        if (bytes.len > 32768) return error.MessageTooLarge;
        if (s.child) |child| {
            try child.stdin.?.writeStreamingAll(s.io, try std.mem.concat(a, u8, &.{ bytes, "\n" }));
        } else _ = try s.post(a, bytes, true);
        return true;
    }

    fn result(s: *Server, response: V) !V {
        const id = response.object.get("id") orelse return error.InvalidMcpMessage;
        if (!eq(u8, try str(response, "jsonrpc"), "2.0") or id != .integer or id.integer != s.seq) return error.InvalidMcpMessage;
        s.inflight = false;
        if (response.object.get("error")) |failure| {
            if (failure == .object) if (failure.object.get("code")) |code| {
                if (code == .integer and code.integer == -32042) return error.InputRequired;
            };
            return error.McpRpcError;
        }
        const value = response.object.get("result") orelse return error.InvalidMcpMessage;
        if (value != .object) return error.InvalidMcpMessage;
        if (value.object.contains("inputRequests")) return error.InputRequired;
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
        if (!note) s.inflight = s.active != null;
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
            var line_buf = Io.Writer.Allocating.init(a);
            var remaining: usize = max_message + 65536;
            for (0..4096) |_| {
                line_buf.clearRetainingCapacity();
                const n = try reader.streamDelimiterLimit(&line_buf.writer, '\n', .limited(remaining));
                if (try reader.takeByte() != '\n') return error.InvalidMcpMessage;
                remaining -= n + 1;
                const line = std.mem.trimEnd(u8, line_buf.written(), "\r");
                if (line.len == 0 and event.items.len != 0) {
                    const packet = try parse(a, event.items);
                    if (!try s.handlePacket(a, packet)) return event.items;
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

    fn invoke(s: *Server, a: A, call: tools.Invocation, ts: u64, local: Text, resource: ?resources.Request) !tools.ToolResult {
        s.active = call.ticket;
        defer s.active = null;
        s.questions = 0;
        s.last_progress = null;
        const meta = if (s.progress != null) .{ .progressToken = try std.math.add(i64, s.seq, 1) } else null;
        if (resource) |q| {
            const page = try s.rpc(a, q.method.rpc(), .{ .uri = q.uri, .cursor = q.cursor, ._meta = meta });
            const projected = q.project(a, page) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => return error.InvalidResource,
            };
            return .{ .ticket = call.ticket, .timestamp = ts, .status = .completed, .output = &.{}, .structured_output = projected };
        }
        const r = try s.rpc(a, "tools/call", .{ .name = local, .arguments = call.arguments, ._meta = meta });
        return @import("mcp/content.zig").project(a, call, ts, r);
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
        \\{"mcpServers":{"mcp":{"command":"demo"}}}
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

test "resource helpers follow ready capabilities even for resource-only servers" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var client = try Client.init(a, t.allocator, t.io,
        \\{"mcpServers":{"docs":{"command":"offline"},"tools":{"command":"offline"}}}
    );
    defer client.deinit();
    try client.directory.ensureTotalCapacity(t.allocator, client.helpers.len);
    client.servers[1].connected = true;
    client.servers[0].resources_enabled = true;
    client.publish();
    try t.expectEqual(0, client.definitions.len);
    client.servers[0].connected = true;
    client.publish();
    try t.expectEqual(3, client.definitions.len);
    for (client.helpers) |*helper| {
        const names = resources.names(helper).items;
        try t.expectEqual(1, names.len);
        try t.expectEqualStrings("docs", names[0].string);
    }
    for ([_]Text{ "tools", "Docs", "unknown" }) |name| {
        var args: V = .{ .object = .empty };
        try args.object.put(a, "server", .{ .string = name });
        const output = try Client.call(&client, t.io, a, .{
            .ticket = .{ .id = @fromBackingInt(1) },
            .name = "mcp.list_resources",
            .arguments = args,
        }, 1);
        try t.expectEqual(.failed, output.status);
    }
    try t.expectEqual(0, client.servers[0].seq);
    try t.expectEqual(0, client.servers[1].seq);
    client.servers[0].stop();
    client.publish();
    try t.expectEqual(0, client.definitions.len);
}
