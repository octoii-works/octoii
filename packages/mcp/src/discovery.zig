//! Per-server lifecycle, protocol negotiation, and paginated catalog discovery.
const std = @import("std");
const core = @import("octoii_core");
const tools = core.tools;
const elicitation = @import("elicitation.zig");
const resources = @import("resources.zig");
const host = @import("host.zig");
const modern = @import("modern.zig");
const routing = @import("headers.zig");
const config = @import("config.zig");
const transport = @import("transport.zig");
const OAuth = @import("octoii_host").oauth;
const json = std.json;
const A = std.mem.Allocator;
const Io = std.Io;
const V = json.Value;
const Text = []const u8;
const eq = std.mem.eql;

pub const Server = struct {
    root_uri: ?Text = null,
    log_sink: ?host.Sink = null,
    logs: host.Logs = .{},
    log_capable: bool = false,
    logging: std.atomic.Value(bool) = .init(false),
    project: bool,
    source: [64]u8,
    auth_dir: ?Io.Dir = null,
    auth_lost: Io.Event = .unset,
    name: Text,
    spec: config.Spec,
    config_arena: std.heap.ArenaAllocator,
    enabled: bool,
    reloading: bool = false,
    io: Io,
    arena: std.heap.ArenaAllocator,
    http: std.http.Client,
    child: ?std.process.Child = null,
    reader: Io.File.Reader = undefined,
    writer_lock: Io.Mutex = .init,
    connected: bool = false,
    failure: ?anyerror = null,
    pending: ?Io.Future(anyerror!void) = null,
    ready: Io.Event = .unset,
    env: std.process.Environ.Map = undefined,
    dirty: std.atomic.Value(bool) = .init(false),
    watch_tools: bool = false,
    watcher: ?Io.Future(void) = null,
    lost: Io.Event = .unset,
    stopping: std.atomic.Value(bool) = .init(false),
    replies: Io.Queue([]u8) = .init(&.{}),
    expected: std.atomic.Value(i64) = .init(0),
    list_arena: ?std.heap.ArenaAllocator = null,
    staged: ?struct { arena: std.heap.ArenaAllocator, defs: []const tools.ToolDefinition } = null,
    resources_enabled: bool = false,
    handler: ?elicitation.Handler = null,
    active: ?core.Ticket = null,
    questions: usize = 0,
    inflight: bool = false,
    progress: ?config.Progress = null,
    last_progress: ?f64 = null,
    seq: i64 = 0,
    session: ?Text = null,
    protocol: Text = transport.version,
    capabilities: V = .{ .object = .empty },
    probe_ready: Io.Event = .unset,
    session_requests: std.atomic.Value(bool) = .init(false),
    subscribed: std.atomic.Value(bool) = .init(false),
    defs: []const tools.ToolDefinition = &.{},

    // Both the worker address and its configuration must outlive the CLI
    // arena that parsed mcp.json when an unchanged connection is reused.
    pub fn create(gpa: A, io: Io, name: Text, spec: config.Spec, project: bool) !*Server {
        const s = try gpa.create(Server);
        errdefer gpa.destroy(s);
        var owner = std.heap.ArenaAllocator.init(gpa);
        errdefer owner.deinit();
        const a = owner.allocator();
        const encoded = try json.Stringify.valueAlloc(a, spec, .{});
        const copy = try json.parseFromSliceLeaky(config.Spec, a, encoded, .{});
        const owned_name = try a.dupe(u8, name);
        // Bind frozen calls to the launch target without exposing the
        // command, transport or authentication material to the script.
        const identity = try json.Stringify.valueAlloc(a, .{ project, name, spec.command, spec.args, spec.cwd, spec.url, spec.oauth }, .{});
        var digest: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(identity, &digest, .{});
        s.* = .{ .project = project, .source = std.fmt.bytesToHex(digest, .lower), .config_arena = owner, .name = owned_name, .spec = copy, .enabled = spec.enabled, .io = io, .arena = .init(gpa), .http = .{ .allocator = gpa, .io = io } };
        return s;
    }

    pub fn stateless(s: *const Server) bool {
        return eq(u8, s.protocol, modern.version);
    }

    pub fn target(s: *const Server) ?OAuth.Target {
        const oauth_cfg = s.spec.oauth orelse return null;
        return .{ .id = s.name, .base = s.spec.url.?, .config = oauth_cfg, .mcp = true };
    }

    pub fn needsAuth(s: *const Server) bool {
        if (s.spec.oauth == null) return false;
        return switch (s.failure orelse return false) {
            error.OAuthLoginRequired, error.MissingCredentials, error.EndpointMismatch => true,
            else => false,
        };
    }

    pub fn stop(s: *Server) void {
        // Wake any discovery or RPC blocked on probe or reply queues before
        // joining s.pending, without touching s.child or s.watcher while
        // discovery may still be initializing them.
        s.stopping.store(true, .release);
        s.probe_ready.set(s.io);
        s.replies.close(s.io);
        if (s.pending) |*future| {
            _ = future.cancel(s.io) catch {};
            s.pending = null;
        }
        if (s.subscribed.swap(false, .acq_rel)) transport.cancelId(s, s.arena.allocator(), .{ .string = modern.Subscription.stdio_id });
        if (s.watcher) |*worker| {
            worker.cancel(s.io);
            s.watcher = null;
        }
        if (s.staged) |*list| list.arena.deinit();
        s.staged = null;
        if (s.list_arena) |*arena| arena.deinit();
        s.list_arena = null;
        s.defs = &.{};
        if (s.child) |*child| child.kill(s.io);
        s.child = null;
        s.connected = false;
        s.session = null;
        _ = s.arena.reset(.free_all);
    }

    pub fn close(s: *Server) void {
        const gpa = s.http.allocator;
        s.stop();
        s.http.deinit();
        s.arena.deinit();
        s.config_arena.deinit();
        gpa.destroy(s);
    }

    pub fn start(s: *Server, ms: u32, refresh: bool) anyerror!void {
        defer s.ready.set(s.io);
        try s.timed(refresh, ms);
    }

    pub fn disconnect(s: *Server) void {
        s.stop();
        s.failure = if (s.auth_lost.isSet()) error.OAuthLoginRequired else error.McpDisconnected;
    }

    pub fn finishDiscovery(s: *Server) void {
        const discovery = s.pending.?.await(s.io);
        s.pending = null;
        discovery catch |err| {
            s.stop();
            s.failure = err;
            return;
        };
        // The reader may have observed EOF while the final page was in flight.
        if (s.lost.isSet()) return s.disconnect();
        if (s.staged) |list| {
            if (s.list_arena) |*old| old.deinit();
            s.list_arena = list.arena;
            s.defs = list.defs;
            s.staged = null;
        }
        // The optional stream can fail independently of ordinary POSTs.
        const watch_logs = !s.stateless() and s.logging.load(.acquire);
        if (!s.connected and (s.watch_tools or watch_logs) and s.spec.url != null) {
            s.watcher = s.io.concurrent(transport.watchHttp, .{s}) catch null;
        }
        s.connected = true;
    }

    fn timed(s: *Server, refresh: bool, ms: u32) !void {
        const Outcome = union(enum) { finished: anyerror!void, deadline: void };
        var buf: [2]Outcome = undefined;
        var select = Io.Select(Outcome).init(s.io, &buf);
        defer select.cancelDiscard();
        errdefer {
            s.stopping.store(true, .release);
            s.probe_ready.set(s.io);
            s.replies.close(s.io);
        }
        try select.concurrent(.deadline, transport.timeout, .{ s.io, @as(i64, ms) });
        try select.concurrent(.finished, Server.discover, .{ s, refresh });
        return switch (try select.await()) {
            .finished => |reply| reply,
            .deadline => error.Timeout,
        };
    }

    fn discover(s: *Server, refresh: bool) anyerror!void {
        if (s.stopping.load(.acquire)) return error.Canceled;
        if (refresh) return s.listTools();
        const a = s.arena.allocator();
        if (s.spec.command) |command| {
            const argv = try std.mem.concat(a, Text, &.{ &.{command}, s.spec.args });
            var child = try std.process.spawn(s.io, .{ .argv = argv, .environ_map = &s.env, .stdin = .pipe, .stdout = .pipe, .stderr = .ignore, .cwd = .{ .path = s.spec.cwd orelse "." } });
            if (s.stopping.load(.acquire)) {
                child.kill(s.io);
                return error.Canceled;
            }
            s.child = child;
            s.reader = s.child.?.stdout.?.readerStreaming(s.io, try a.alloc(u8, config.max_message + 1));
            s.watcher = try s.io.concurrent(transport.readStdio, .{s});
        }
        s.capabilities = if (s.handler) |h| try config.parse(a, if (h.url)
            \\{"elicitation":{"form":{},"url":{}}}
        else
            \\{"elicitation":{"form":{}}}
        ) else .{ .object = .empty };
        if (s.root_uri != null) try s.capabilities.object.put(a, "roots", .{ .object = .empty });
        // Only discovery negotiates protocol versions. Never fall back or
        // change transports once an operation has been dispatched.
        const intro = transport.request(s, a, modern.discover, .{}) catch |err| switch (err) {
            error.SessionRequired => try s.initialize(a),
            else => return err,
        };
        if (s.stateless() and !modern.supports(intro.object.get("supportedVersions") orelse return error.InvalidMcpMessage))
            return error.UnsupportedMcpVersion;
        const caps = intro.object.get("capabilities") orelse return error.InvalidMcpMessage;
        if (caps != .object) return error.InvalidMcpMessage;
        if (s.spec.logLevel) |level| {
            if (caps.object.get("logging")) |support| {
                if (support != .object) return error.InvalidMcpMessage;
                s.log_capable = true;
                if (!s.stateless()) {
                    s.logging.store(true, .release);
                    _ = transport.exchange(s, a, "logging/setLevel", .{ .level = level }, &.{}) catch |err| switch (err) {
                        error.McpRpcError => s.logging.store(false, .release),
                        else => return err,
                    };
                }
            }
        }
        if (caps.object.get("resources")) |cap| {
            if (cap != .object) return error.InvalidMcpMessage;
            s.resources_enabled = true;
        }
        const tool_cap = caps.object.get("tools") orelse return;
        if (tool_cap != .object) return error.InvalidMcpMessage;
        if (tool_cap.object.get("listChanged")) |cap| {
            if (cap != .bool) return error.InvalidMcpMessage;
            s.watch_tools = cap.bool;
        }
        if (s.watch_tools and s.stateless() and s.child != null) {
            const sub: modern.Subscription = .{ .id = modern.Subscription.stdio_id };
            const request_bytes = try sub.request(a, s.capabilities);
            s.subscribed.store(true, .release);
            try transport.writeLine(s, request_bytes);
        }
        try s.listTools();
    }

    fn initialize(s: *Server, a: A) !V {
        s.protocol = transport.version;
        s.session_requests.store(true, .release);
        const intro = try transport.exchange(s, a, "initialize", .{ .protocolVersion = transport.version, .capabilities = s.capabilities, .clientInfo = .{ .name = "octoii", .version = "0.1.0-dev" } }, &.{});
        s.protocol = try config.str(intro, "protocolVersion");
        if (!eq(u8, s.protocol, transport.version)) return error.UnsupportedMcpVersion;
        try transport.sendNote(s, a, &s.http, "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}");
        return intro;
    }

    fn listTools(s: *Server) !void {
        var arena = std.heap.ArenaAllocator.init(s.http.allocator);
        errdefer arena.deinit();
        const a = arena.allocator();
        var list: std.ArrayList(tools.ToolDefinition) = .empty;
        var cursor: ?Text = null;
        var budget: usize = 512 * 1024;
        for (0..32) |_| {
            const page = try transport.request(s, a, "tools/list", .{ .cursor = cursor });
            const array = page.object.get("tools") orelse return error.InvalidMcpMessage;
            if (array != .array) return error.InvalidMcpMessage;
            for (array.array.items) |item| {
                const local = try config.str(item, "name");
                const input = item.object.get("inputSchema") orelse return error.InvalidMcpMessage;
                const output = item.object.get("outputSchema");
                const desc = if (item.object.contains("description")) try config.str(item, "description") else "";
                if (local.len == 0 or s.name.len + 1 + local.len > 256 or input != .object or (output != null and output.? != .object) or list.items.len >= 512 or desc.len > 32768) return error.InvalidMcpMessage;
                for (local) |ch| if (ch < 32 or ch == 127) return error.InvalidMcpMessage;
                if (s.stateless() and s.spec.url != null and !routing.valid(a, input)) continue;
                const size = try tools.jsonSize(input) + desc.len + local.len + (if (output) |schema| try tools.jsonSize(schema) else 0);
                if (size > budget) return error.DirectoryLimit;
                budget -= size;
                const name = try std.mem.concat(a, u8, &.{ s.name, ".", local });
                for (list.items) |old| if (eq(u8, old.name, name)) return error.DuplicateTool;
                try list.append(a, .{ .name = name, .source = &s.source, .namespace_description = s.spec.description, .description = desc, .input_schema = input, .output_schema = output });
            }
            if (!page.object.contains("nextCursor")) {
                s.staged = .{ .arena = arena, .defs = list.items };
                return;
            }
            cursor = try config.str(page, "nextCursor");
        }
        return error.DirectoryLimit;
    }

    pub fn invoke(s: *Server, a: A, call: tools.Invocation, ts: u64, local: Text, resource: ?resources.Request) !tools.ToolResult {
        s.active = call.ticket;
        defer s.active = null;
        s.questions = 0;
        s.last_progress = null;
        if (resource) |q| {
            const page = try transport.request(s, a, q.method.rpc(), .{ .uri = q.uri, .cursor = q.cursor });
            const projected = q.project(a, page) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => return error.InvalidResource,
            };
            return .{ .ticket = call.ticket, .timestamp = ts, .status = .completed, .output = &.{}, .structured_output = projected };
        }
        const schema = for (s.defs) |def| {
            if (eq(u8, def.name, call.name)) break def.input_schema;
        } else return error.McpRpcError;
        const r = try transport.request(s, a, "tools/call", .{ .name = local, .arguments = call.arguments, .schema = schema });
        return @import("content.zig").project(a, call, ts, r);
    }
};
