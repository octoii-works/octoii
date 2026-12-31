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
const settings = @import("host/settings.zig");
const host = @import("mcp/host.zig");
const modern = @import("mcp/modern.zig");
const routing = @import("mcp/headers.zig");
const version = "2025-11-25";
const sse = @import("mcp/sse.zig");
const max_message = sse.max_message;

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
const OAuth = @import("native/oauth.zig");
const Store = @import("native/auth.zig").Store;
const Spec = struct {
    roots: bool = false,
    logLevel: ?host.Level = null,
    oauth: ?OAuth.Config = null,
    command: ?Text = null,
    args: []const Text = &.{},
    cwd: ?Text = null,
    env: ?V = null,
    url: ?Text = null,
    headers: ?V = null,
    description: ?Text = null,
    enabled: bool = true,

    fn sameMap(left: ?V, right: ?V) bool {
        const a = left orelse return right == null;
        const b = right orelse return false;
        if (a.object.count() != b.object.count()) return false;
        for (a.object.keys(), a.object.values()) |key, v| {
            const other = b.object.get(key) orelse return false;
            if (!eq(u8, v.string, other.string)) return false;
        }
        return true;
    }

    fn same(self: Spec, other: Spec) bool {
        if (self.oauth) |cfg| {
            if (!cfg.same(other.oauth orelse return false)) return false;
        } else if (other.oauth != null) return false;
        if (self.roots != other.roots or self.logLevel != other.logLevel or self.enabled != other.enabled or self.args.len != other.args.len) return false;
        inline for (.{ "command", "cwd", "url", "description" }) |key| {
            const left = @field(self, key);
            const right = @field(other, key);
            if ((left == null) != (right == null) or !eq(u8, left orelse "", right orelse "")) return false;
        }
        for (self.args, other.args) |l, r| if (!eq(u8, l, r)) return false;
        return sameMap(self.env, other.env) and sameMap(self.headers, other.headers);
    }

    fn validate(self: Spec) !void {
        if (self.description) |label| if (!tools.validNamespaceDescription(label)) return error.InvalidMcpConfig;
        if ((self.command == null) == (self.url == null)) return error.InvalidMcpConfig;
        if (self.command) |command| {
            if (self.oauth != null or command.len == 0 or self.headers != null or self.args.len > 256) return error.InvalidMcpConfig;
            for (self.args) |arg| if (std.mem.findScalar(u8, arg, 0) != null) return error.InvalidMcpConfig;
            if (std.mem.findScalar(u8, command, 0) != null or std.mem.findScalar(u8, self.cwd orelse "", 0) != null) return error.InvalidMcpConfig;
        } else {
            if (self.args.len != 0 or self.cwd != null or self.env != null) return error.InvalidMcpConfig;
            if (self.oauth) |cfg| try cfg.validate(self.url.?);
            for (self.url.?) |ch| if (ch <= 32 or ch == 127 or ch == '\\') return error.InvalidMcpConfig;
            const uri = try std.Uri.parse(self.url.?);
            if (uri.host == null or uri.user != null or uri.password != null or uri.fragment != null or (!eq(u8, uri.scheme, "https") and !eq(u8, uri.scheme, "http"))) return error.InvalidMcpConfig;
        }
        if (self.env orelse self.headers) |map| {
            if (map != .object or map.object.count() > 64) return error.InvalidMcpConfig;
            for (map.object.keys(), map.object.values()) |key, value| {
                if (value != .string or key.len == 0 or std.mem.findAny(u8, key, "=:\r\n\x00") != null or std.mem.findScalar(u8, value.string, 0) != null) return error.InvalidMcpConfig;
                if (self.headers != null) {
                    if (self.oauth != null and std.ascii.eqlIgnoreCase(key, "Authorization")) return error.InvalidMcpConfig;
                    for (key) |ch| if (!std.ascii.isAlphanumeric(ch) and ch != '-') return error.InvalidMcpConfig;
                    if (std.ascii.startsWithIgnoreCase(key, "Mcp-Param-")) return error.InvalidMcpConfig;
                    for ([_]Text{ "Host", "Content-Length", "Transfer-Encoding", "Connection", "Content-Type", "Accept", "Mcp-Session-Id", "MCP-Protocol-Version", "Mcp-Method", "Mcp-Name", "Last-Event-ID" }) |reserved| if (std.ascii.eqlIgnoreCase(key, reserved)) return error.InvalidMcpConfig;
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
    pub const Shared = @import("mcp/shared.zig");
    pub const Log = host.Message;
    pub const LogSink = host.Sink;
    pub const LogLevel = host.Level;
    /// Absolute host path, borrowed for the client's lifetime. A server
    /// receives a file URI only when its own roots option is enabled.
    workspace_root: ?Text = null,
    log_sink: ?LogSink = null,
    /// Borrowed until all servers and their workers have stopped.
    auth_dir: ?Io.Dir = null,
    progress: ?Progress = null,
    servers: []*Server,
    gpa: A,
    grace_ms: u32 = 2000,
    connection_timeout_ms: u32 = 30000,
    handler: ?elicitation.Handler = null,
    helpers: []tools.ToolDefinition = &.{},
    resource_source: ?*[64]u8 = null,
    definitions: []const tools.ToolDefinition = &.{},
    directory: std.ArrayList(tools.ToolDefinition) = .empty,
    changed: bool = false,

    pub const Project = struct { root: Text, bytes: Text };
    const Declaration = struct { spec: Spec, project: bool };
    const Declarations = std.StringArrayHashMapUnmanaged(Declaration);

    fn layer(a: A, declarations: *Declarations, bytes: Text, project_root: ?Text, path: *Text) !void {
        path.* = "mcpServers";
        var root = try parse(a, bytes);
        try settings.stripSchema(&root);
        if (root.object.count() == 0) return;
        if (root.object.count() != 1) return error.InvalidMcpConfig;
        const list = root.object.get("mcpServers") orelse return error.InvalidMcpConfig;
        if (list != .object or list.object.count() > 16) return error.InvalidMcpConfig;
        for (list.object.keys(), list.object.values()) |name, v| {
            if (name.len == 0 or name.len > 128 or std.mem.findScalar(u8, name, '.') != null or eq(u8, name, "mcp") or eq(u8, name, "execute") or std.meta.stringToEnum(tools.Builtin, name) != null) return error.InvalidMcpConfig;
            for (name) |ch| if (ch < 33 or ch == 127) return error.InvalidMcpConfig;
            var spec = settings.typed(Spec, a, v, "mcpServers.*", path) catch |err| switch (err) {
                error.InvalidEnumTag => return error.InvalidMcpConfig,
                else => return err,
            };
            try spec.validate();
            if (project_root) |dir| {
                if (spec.oauth != null) return error.ProjectMcpOAuth;
                if (spec.command != null) {
                    const cwd = spec.cwd orelse ".";
                    if (!std.fs.path.isAbsolute(cwd)) spec.cwd = try std.fs.path.join(a, &.{ dir, cwd });
                }
            }
            // Replace a whole launch target, including the absence of secrets.
            try declarations.put(a, name, .{ .spec = spec, .project = project_root != null });
            if (declarations.count() > 16) return error.InvalidMcpConfig;
        }
    }

    fn layers(a: A, declarations: *Declarations, user: Text, project: ?Project, path: *Text) !void {
        try layer(a, declarations, user, null, path);
        if (project) |source| {
            if (!std.fs.path.isAbsolute(source.root)) return error.InvalidMcpConfig;
            try layer(a, declarations, source.bytes, source.root, path);
        }
        path.* = "";
    }

    pub fn checkConfig(a: A, user: Text, project: ?Project, path: *Text) !void {
        var declarations: Declarations = .empty;
        try layers(a, &declarations, user, project, path);
    }

    pub fn init(a: A, gpa: A, io: Io, bytes: Text) !Client {
        return initLayers(a, gpa, io, bytes, null);
    }

    /// Only pass a project document accepted by the host. Parsing both
    /// layers is inert. Network and process I/O begin in connect().
    pub fn initLayers(a: A, gpa: A, io: Io, user: Text, project: ?Project) !Client {
        var declarations: Declarations = .empty;
        var path: Text = "";
        try layers(a, &declarations, user, project, &path);
        if (declarations.count() == 0) return .{ .servers = &.{}, .gpa = gpa };
        const servers = try a.alloc(*Server, declarations.count());
        var initialized: usize = 0;
        errdefer for (servers[0..initialized]) |server| server.close();
        for (declarations.keys(), declarations.values(), servers) |name, decl, *dest| {
            dest.* = try Server.create(gpa, io, name, decl.spec, decl.project);
            initialized += 1;
        }
        return .{ .servers = servers, .gpa = gpa, .helpers = try resources.definitions(a, servers.len), .resource_source = try a.create([64]u8) };
    }

    /// Only for an idle reload in the same host and working directory.
    /// Unchanged transports are pinned while the new Thread is validated.
    /// Destroying either client transfers sole ownership to the survivor.
    pub fn prepareReload(self: *Client, previous: *Client) !void {
        if (self == previous or self.directory.capacity != 0) return error.Busy;
        if (!std.meta.eql(self.log_sink, previous.log_sink)) return;
        if (!std.meta.eql(self.auth_dir, previous.auth_dir) or !std.meta.eql(self.gpa, previous.gpa) or !std.meta.eql(self.handler, previous.handler) or !std.meta.eql(self.progress, previous.progress)) return;
        try self.directory.ensureTotalCapacity(self.gpa, self.helpers.len + 512 * self.servers.len);
        for (self.servers) |*slot| {
            const fresh = slot.*;
            for (previous.servers) |old| {
                if (old.reloading or old.active != null or old.lost.isSet()) continue;
                if (fresh.spec.roots and !eq(u8, self.workspace_root orelse "", previous.workspace_root orelse "")) continue;
                if (fresh.project != old.project or !eq(u8, fresh.name, old.name) or !fresh.spec.same(old.spec)) continue;
                if (!old.connected and old.pending == null and old.enabled) continue;
                fresh.close();
                slot.* = old;
                old.reloading = true;
                break;
            }
        }
        self.publish();
    }

    pub fn deinit(self: *Client) void {
        self.directory.deinit(self.gpa);
        for (self.servers) |server| {
            if (server.reloading) server.reloading = false else server.close();
        }
    }
    /// Only enabled but absent services may hold a previously declared call.
    /// Removed services and missing tools on a ready server are withdrawals.
    pub fn offlineNamespaces(self: *const Client, buffer: *[16]Text) []const Text {
        var n: usize = 0;
        for (self.servers) |s| if (s.enabled and !s.connected) {
            buffer[n] = s.name;
            n += 1;
        };
        return buffer[0..n];
    }

    pub fn disconnected(self: *const Client) bool {
        for (self.servers) |s| if (s.enabled and !s.connected) return true;
        return false;
    }

    fn publish(self: *Client) void {
        self.directory.clearRetainingCapacity();
        var sources = std.crypto.hash.Blake3.init(.{});
        for (self.servers) |s| if (s.connected) {
            self.directory.appendSliceAssumeCapacity(s.defs);
            if (s.resources_enabled) sources.update(&s.source);
        };
        if (self.resource_source) |source| {
            var digest: [32]u8 = undefined;
            sources.final(&digest);
            source.* = std.fmt.bytesToHex(digest, .lower);
        }
        for (self.helpers) |*helper| {
            const names = resources.names(helper);
            names.clearRetainingCapacity();
            for (self.servers) |s| if (s.connected and s.resources_enabled) {
                names.appendAssumeCapacity(.{ .string = s.name });
            };
            helper.source = self.resource_source.?;
            if (names.items.len != 0) self.directory.appendAssumeCapacity(helper.*);
        }
        self.definitions = self.directory.items;
        self.changed = true;
    }

    /// Poll without waiting for a slow directory. Only the serial host
    /// publishes completed lists, never the transport reader.
    pub fn pollIdle(self: *Client) !void {
        return self.update(true);
    }

    /// At a dispatch boundary join outstanding catalog refreshes so a call
    /// cannot overtake the change that invalidated its contract.
    pub fn poll(self: *Client) !void {
        return self.update(false);
    }

    fn update(self: *Client, idle: bool) !void {
        var changed = false;
        for (self.servers) |s| {
            if (s.reloading) continue;
            // A pending list refresh does not keep a disconnected server alive.
            if (s.connected and s.lost.isSet()) {
                s.disconnect();
                changed = true;
                continue;
            }
            if (s.pending != null) {
                if (!s.ready.isSet()) continue;
                s.finishDiscovery();
                changed = true;
            }
            if (!s.connected) continue;
            if (s.dirty.swap(false, .acq_rel)) {
                s.ready.reset();
                s.pending = s.io.concurrent(Server.start, .{ s, @as(u32, 2000), true }) catch |err| {
                    s.stop();
                    s.failure = err;
                    changed = true;
                    continue;
                };
            }
        }
        // Refresh different servers concurrently, with a shared wait. New
        // connections still use only the initial grace period in launch().
        if (!idle) {
            for (self.servers) |s| if (!s.reloading and s.connected and s.pending != null) {
                s.finishDiscovery();
                changed = true;
            };
        }
        if (changed) self.publish();
    }

    pub fn oauthTarget(self: *Client, name: Text) !OAuth.Target {
        for (self.servers) |s| if (eq(u8, s.name, name)) return s.target() orelse error.AuthenticationDisabled;
        return error.UnknownMcpServer;
    }

    pub fn resetAuth(self: *Client, name: Text, login: bool, io: Io, base: *const std.process.Environ.Map) !void {
        for (self.servers) |s| if (eq(u8, s.name, name)) {
            if (s.reloading) return error.Busy;
            s.stop();
            s.failure = if (login) null else error.OAuthLoginRequired;
            self.publish();
            if (login and s.enabled) try self.launch(io, base, name, self.grace_ms);
            return;
        };
        return error.UnknownMcpServer;
    }

    pub fn setEnabled(self: *Client, name: Text, enabled: bool, io: Io, base: *const std.process.Environ.Map) !void {
        for (self.servers) |s| if (eq(u8, name, s.name)) {
            if (s.reloading) return error.Busy;
            if (s.enabled == enabled) return;
            s.stop();
            s.enabled = enabled;
            s.failure = null;
            if (enabled) return self.launch(io, base, name, self.grace_ms);
            self.publish();
            return;
        };
        return error.UnknownMcpServer;
    }

    /// All new attempts share one foreground grace period. Existing attempts
    /// continue in the background without charging a second startup delay.
    pub fn connect(self: *Client, io: Io, base: *const std.process.Environ.Map) !void {
        try self.poll();
        return self.launch(io, base, null, self.grace_ms);
    }

    /// Later turns can retry failed services without spending the startup
    /// grace period again. Explicit reconnects still wait for a binding.
    pub fn reconnectBackground(self: *Client, io: Io, base: *const std.process.Environ.Map) !void {
        try self.poll();
        return self.launch(io, base, null, 0);
    }

    fn launch(self: *Client, io: Io, base: *const std.process.Environ.Map, name: ?Text, grace_ms: u32) !void {
        if (self.servers.len == 0) return;
        // Publication and withdrawal cannot fail midway through a directory.
        try self.directory.ensureTotalCapacity(self.gpa, self.helpers.len + 512 * self.servers.len);
        const deadline: Io.Timeout = .{ .deadline = .fromNow(io, .{ .clock = .awake, .raw = .fromMilliseconds(grace_ms) }) };
        var started: [16]*Server = undefined;
        var count: usize = 0;
        for (self.servers) |s| {
            if (s.reloading or !s.enabled or s.connected or s.pending != null or (name != null and !eq(u8, name.?, s.name))) continue;
            s.stop();
            s.resources_enabled = false;
            // RPC 1 is reserved for server/discover on each new connection.
            s.protocol = modern.version;
            s.probe_ready.reset();
            s.session_requests.store(false, .release);
            s.logs = .{};
            s.log_capable = false;
            s.logging.store(false, .release);
            s.log_sink = self.log_sink;
            s.root_uri = if (s.spec.roots and self.workspace_root != null) try host.rootUri(s.arena.allocator(), self.workspace_root.?) else null;
            s.auth_dir = self.auth_dir;
            s.auth_lost.reset();
            s.handler = self.handler;
            s.progress = self.progress;
            s.inflight = false;
            s.seq = 0;
            s.failure = null;
            s.dirty.store(false, .release);
            s.lost.reset();
            s.stopping.store(false, .release);
            s.watch_tools = false;
            s.expected.store(0, .release);
            s.replies = .init(&.{});
            s.ready.reset();
            s.env = .init(s.arena.allocator());
            if (s.spec.command != null) {
                for ([_]Text{ "HOME", "PATH", "LANG", "TMPDIR", "USER" }) |key| if (base.get(key)) |value| try s.env.put(key, value);
                if (s.spec.env) |map| for (map.object.keys(), map.object.values()) |key, value| try s.env.put(key, value.string);
            }
            s.pending = try io.concurrent(Server.start, .{ s, self.connection_timeout_ms, false });
            started[count] = s;
            count += 1;
        }
        if (count != 0) self.changed = true;
        if (grace_ms == 0) return;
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
        for (self.servers) |s| if (eq(u8, s.name, server) and s.connected) {
            if (s.reloading or s.pending != null or s.lost.isSet()) return failed(a, invoke, timestamp, .failed, "MCP directory is unavailable. Call was not sent.");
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
                errdefer {
                    s.probe_ready.set(s.io);
                    s.replies.close(s.io);
                }
                try select.concurrent(.deadline, timeout, .{ io, @as(i64, 30000) });
                try select.concurrent(.reply, Server.invoke, .{ s, a, invoke, timestamp, local, resource });
                const result = try select.await();
                if (result == .deadline) {
                    s.probe_ready.set(s.io);
                    s.replies.close(s.io);
                }
                break :blk result;
            };
            switch (outcome) {
                .reply => |reply| return reply catch |err| switch (err) {
                    error.OutOfMemory => return err,
                    error.OAuthLoginRequired, error.MissingCredentials, error.EndpointMismatch => blk: {
                        const uncertain = s.inflight;
                        s.stop();
                        s.failure = err;
                        break :blk failed(a, invoke, timestamp, if (uncertain) .interrupted else .failed, "MCP authorization required. Sign in before continuing.");
                    },
                    error.InvalidMcpHeader => failed(a, invoke, timestamp, .failed, "Invalid MCP routing parameter. Call was not sent."),
                    error.McpInputLimit => failed(a, invoke, timestamp, .failed, "MCP continuation limit reached."),
                    error.InputRequired => blk: {
                        if (!s.stateless()) s.stop();
                        break :blk tools.ToolResult{ .ticket = invoke.ticket, .timestamp = timestamp, .status = .failed, .output = &.{}, .diagnostics = try a.dupe(msg.Diagnostic, &.{.{ .severity = .@"error", .code = "input_required", .message = "MCP requires interactive input. No further requests were sent." }}) };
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
    spec: Spec,
    config: std.heap.ArenaAllocator,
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
    active: ?@import("ids.zig").Ticket = null,
    questions: usize = 0,
    inflight: bool = false,
    progress: ?Progress = null,
    last_progress: ?f64 = null,
    seq: i64 = 0,
    session: ?Text = null,
    protocol: Text = version,
    capabilities: V = .{ .object = .empty },
    probe_ready: Io.Event = .unset,
    session_requests: std.atomic.Value(bool) = .init(false),
    subscribed: std.atomic.Value(bool) = .init(false),
    defs: []const tools.ToolDefinition = &.{},

    // Both the worker address and its configuration must outlive the CLI
    // arena that parsed mcp.json when an unchanged connection is reused.
    fn create(gpa: A, io: Io, name: Text, spec: Spec, project: bool) !*Server {
        const s = try gpa.create(Server);
        errdefer gpa.destroy(s);
        var owner = std.heap.ArenaAllocator.init(gpa);
        errdefer owner.deinit();
        const a = owner.allocator();
        const encoded = try json.Stringify.valueAlloc(a, spec, .{});
        const copy = try json.parseFromSliceLeaky(Spec, a, encoded, .{});
        const owned_name = try a.dupe(u8, name);
        // Bind frozen calls to the launch target without exposing the
        // command, transport or authentication material to the script.
        const identity = try json.Stringify.valueAlloc(a, .{ project, name, spec.command, spec.args, spec.cwd, spec.url, spec.oauth }, .{});
        var digest: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(identity, &digest, .{});
        s.* = .{ .project = project, .source = std.fmt.bytesToHex(digest, .lower), .config = owner, .name = owned_name, .spec = copy, .enabled = spec.enabled, .io = io, .arena = .init(gpa), .http = .{ .allocator = gpa, .io = io } };
        return s;
    }

    fn sendCancellation(s: *Server, a: A, id: V) anyerror!void {
        const bytes = try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .method = "notifications/cancelled", .params = .{ .requestId = id } }, .{});
        try s.sendNote(a, &s.http, bytes);
    }

    // Best effort only. The peer may already have applied the operation.
    fn cancelCall(s: *Server, a: A) void {
        if (!s.inflight or (s.stateless() and s.child == null)) return;
        s.inflight = false;
        s.cancelId(a, .{ .integer = s.seq });
    }

    fn cancelId(s: *Server, a: A, id: V) void {
        const Outcome = union(enum) { sent: anyerror!void, deadline: void };
        var buf: [2]Outcome = undefined;
        var select = Io.Select(Outcome).init(s.io, &buf);
        defer select.cancelDiscard();
        select.concurrent(.deadline, timeout, .{ s.io, @as(i64, 300) }) catch return;
        select.concurrent(.sent, Server.sendCancellation, .{ s, a, id }) catch return;
        _ = select.await() catch return;
    }

    fn stop(s: *Server) void {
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
        if (s.subscribed.swap(false, .acq_rel)) s.cancelId(s.arena.allocator(), .{ .string = modern.Subscription.stdio_id });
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
    fn close(s: *Server) void {
        const gpa = s.http.allocator;
        s.stop();
        s.http.deinit();
        s.arena.deinit();
        s.config.deinit();
        gpa.destroy(s);
    }
    fn start(s: *Server, ms: u32, refresh: bool) anyerror!void {
        defer s.ready.set(s.io);
        try s.timed(refresh, ms);
    }

    fn disconnect(s: *Server) void {
        s.stop();
        s.failure = if (s.auth_lost.isSet()) error.OAuthLoginRequired else error.McpDisconnected;
    }

    fn finishDiscovery(s: *Server) void {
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
            s.watcher = s.io.concurrent(Server.watchHttp, .{s}) catch null;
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
        try select.concurrent(.deadline, timeout, .{ s.io, @as(i64, ms) });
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
            s.reader = s.child.?.stdout.?.readerStreaming(s.io, try a.alloc(u8, max_message + 1));
            s.watcher = try s.io.concurrent(Server.readStdio, .{s});
        }
        s.capabilities = if (s.handler) |h| try parse(a, if (h.url)
            \\{"elicitation":{"form":{},"url":{}}}
        else
            \\{"elicitation":{"form":{}}}
        ) else .{ .object = .empty };
        if (s.root_uri != null) try s.capabilities.object.put(a, "roots", .{ .object = .empty });
        // Only discovery negotiates protocol versions. Never fall back or
        // change transports once an operation has been dispatched.
        const intro = s.request(a, modern.discover, .{}) catch |err| switch (err) {
            error.LegacyServer => try s.initialize(a),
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
                    _ = s.exchange(a, "logging/setLevel", .{ .level = level }, &.{}) catch |err| switch (err) {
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
            try s.writeLine(request_bytes);
        }
        try s.listTools();
    }

    fn stateless(s: *const Server) bool {
        return eq(u8, s.protocol, modern.version);
    }

    fn initialize(s: *Server, a: A) !V {
        s.protocol = version;
        s.session_requests.store(true, .release);
        const intro = try s.exchange(a, "initialize", .{ .protocolVersion = version, .capabilities = s.capabilities, .clientInfo = .{ .name = "octoii", .version = "0.1.0-dev" } }, &.{});
        s.protocol = try str(intro, "protocolVersion");
        if (!eq(u8, s.protocol, version) and !eq(u8, s.protocol, "2025-06-18") and !eq(u8, s.protocol, "2025-03-26") and !eq(u8, s.protocol, "2024-11-05")) return error.UnsupportedMcpVersion;
        try s.sendNote(a, &s.http, "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}");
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
            const page = try s.request(a, "tools/list", .{ .cursor = cursor });
            const array = page.object.get("tools") orelse return error.InvalidMcpMessage;
            if (array != .array) return error.InvalidMcpMessage;
            for (array.array.items) |item| {
                const local = try str(item, "name");
                const input = item.object.get("inputSchema") orelse return error.InvalidMcpMessage;
                const output = item.object.get("outputSchema");
                const desc = if (item.object.contains("description")) try str(item, "description") else "";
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
            cursor = try str(page, "nextCursor");
        }
        return error.DirectoryLimit;
    }

    fn writeLine(s: *Server, data: Text) !void {
        try s.writer_lock.lock(s.io);
        defer s.writer_lock.unlock(s.io);
        const input = (s.child orelse return error.McpDisconnected).stdin orelse return error.McpDisconnected;
        try input.writeStreamingAll(s.io, data);
        try input.writeStreamingAll(s.io, "\n");
    }

    fn sendNote(s: *Server, a: A, client: *std.http.Client, data: Text) anyerror!void {
        if (s.child != null) return s.writeLine(data);
        _ = try s.post(client, a, data, null, &.{});
    }

    fn sessionControl(s: *Server, a: A, client: *std.http.Client, packet: V, associated: bool) !bool {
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
                try s.sendNote(a, client, try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .id = id, .@"error" = failure }, .{}));
                return true;
            }
            break :blk try host.roots(a, s.root_uri.?);
        } else .{ .object = .empty };
        const bytes = try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .id = id, .result = payload }, .{});
        try s.sendNote(a, client, bytes);
        return true;
    }

    // One owner reads stdout for the entire connection. The unbuffered
    // rendezvous transfers one owned packet to the active RPC. Idle packets
    // must never wait in a queue to be interpreted by a later call.
    fn readStdio(s: *Server) void {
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
            if (s.session_requests.load(.acquire) and (s.sessionControl(scratch.allocator(), &s.http, packet, expected > 2) catch return)) continue;
            if (s.notification(packet, expected > 1)) continue;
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

    fn notification(s: *Server, packet: V, active: bool) bool {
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

    const Operation = struct {
        name: ?Text = null,
        arguments: ?V = null,
        uri: ?Text = null,
        cursor: ?Text = null,
        schema: ?V = null,
    };

    fn request(s: *Server, a: A, method: Text, op: Operation) !V {
        const progress = s.active != null and s.progress != null;
        if (!s.stateless()) {
            const meta = if (progress) .{ .progressToken = try std.math.add(i64, s.seq, 1) } else null;
            return s.exchange(a, method, .{ .name = op.name, .arguments = op.arguments, .uri = op.uri, .cursor = op.cursor, ._meta = meta }, &.{});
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
                break :blk try s.exchange(a, method, params, headers);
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

    fn exchange(s: *Server, a: A, method: Text, params: anytype, headers: []const std.http.Header) !V {
        s.seq = try std.math.add(i64, s.seq, 1);
        const bytes = try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .id = s.seq, .method = method, .params = params }, .{ .emit_null_optional_fields = false });
        if (bytes.len > max_message) return error.MessageTooLarge;
        if (s.child != null) {
            if (s.stopping.load(.acquire)) return error.Canceled;
            s.expected.store(s.seq, .release);
            defer s.expected.store(0, .release);
            try s.writeLine(bytes);
            if (s.seq == 1) {
                s.probe_ready.waitTimeout(s.io, .{ .duration = .{ .clock = .awake, .raw = .fromMilliseconds(1000) } }) catch |err| switch (err) {
                    error.Timeout => if (s.expected.cmpxchgStrong(1, 0, .acq_rel, .acquire) == null) return error.LegacyServer,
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
                if (try s.handlePacket(a, msg_)) continue;
                return s.result(msg_);
            }
            return error.InvalidMcpMessage;
        }
        const data = try s.post(&s.http, a, bytes, method, headers);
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
        if (s.stateless() and packet.object.contains("id")) return error.InvalidMcpMessage;
        if (try s.sessionControl(a, &s.http, packet, s.seq > 2)) return true;
        if (!eq(u8, try str(packet, "jsonrpc"), "2.0") or packet.object.contains("result") or packet.object.contains("error")) return error.InvalidMcpMessage;
        const method = try str(packet, "method");
        const id = packet.object.get("id") orelse {
            if (s.notification(packet, true)) return true;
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
        const reply = try elicitation.ask(handler, s.io, a, question);
        const bytes = try json.Stringify.valueAlloc(a, .{ .jsonrpc = "2.0", .id = id, .result = reply }, .{});
        if (bytes.len > 32768) return error.MessageTooLarge;
        try s.sendNote(a, &s.http, bytes);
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
            if (probe and !modern.versionError(code)) return error.LegacyServer;
            if (code == -32042 or code == -32021) return error.InputRequired;
            return error.McpRpcError;
        }
        const value = response.object.get("result") orelse return error.InvalidMcpMessage;
        if (value != .object) return error.InvalidMcpMessage;
        if (!s.stateless() and (value.object.contains("inputRequests") or value.object.contains("resultType"))) return error.InputRequired;
        return value;
    }

    pub fn target(s: *const Server) ?OAuth.Target {
        const config = s.spec.oauth orelse return null;
        return .{ .id = s.name, .base = s.spec.url.?, .config = config, .mcp = true };
    }

    pub fn needsAuth(s: *const Server) bool {
        if (s.spec.oauth == null) return false;
        return switch (s.failure orelse return false) {
            error.OAuthLoginRequired, error.MissingCredentials, error.EndpointMismatch => true,
            else => false,
        };
    }

    fn headersFor(s: *const Server, client: *std.http.Client, a: A, accept: Text, initialized: bool) !std.ArrayList(std.http.Header) {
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
    fn watchHttp(s: *Server) void {
        var client: std.http.Client = .{ .io = s.io, .allocator = s.http.allocator };
        defer client.deinit();
        var cursor: sse.Resume = .{};
        var delay: u32 = 500;
        var generation: u64 = 0;
        while (true) {
            generation = std.math.add(u64, generation, 1) catch return;
            const outcome = s.subscribe(&client, &cursor, generation) catch |err| switch (err) {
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
        var headers = try s.headersFor(client, a, if (modern_stream) "application/json, text/event-stream" else "text/event-stream", true);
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
            } else if (!try s.sessionControl(frame.allocator(), client, packet, false)) _ = s.notification(packet, false);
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
        var headers = try s.headersFor(client, a, "application/json, text/event-stream", !initializing);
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
            if (s.seq == 1 and !modern.versionError(code orelse 0)) return error.LegacyServer;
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
                if (!try s.handlePacket(a, packet)) return data;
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
        if (resource) |q| {
            const page = try s.request(a, q.method.rpc(), .{ .uri = q.uri, .cursor = q.cursor });
            const projected = q.project(a, page) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => return error.InvalidResource,
            };
            return .{ .ticket = call.ticket, .timestamp = ts, .status = .completed, .output = &.{}, .structured_output = projected };
        }
        const schema = for (s.defs) |def| {
            if (eq(u8, def.name, call.name)) break def.input_schema;
        } else return error.McpRpcError;
        const r = try s.request(a, "tools/call", .{ .name = local, .arguments = call.arguments, .schema = schema });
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
            const bytes = buf[0..smith.slice(&buf)];
            var client = Client.initLayers(arena.allocator(), std.testing.allocator, std.testing.io, "{}", .{ .root = "/work", .bytes = bytes }) catch return;
            client.deinit();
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

test "a staged reload keeps the surviving transport and isolates changed bindings" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const original =
        \\{"mcpServers":{"a":{"command":"test","args":["one"],"env":{"X":"1","Y":"2"}},"b":{"url":"https://example.invalid","headers":{"X-Test":"first"}}}}
    ;
    const updated =
        \\{"mcpServers":{"b":{"url":"https://example.invalid","headers":{"X-Test":"second"}},"a":{"env":{"Y":"2","X":"1"},"command":"test","args":["one"]}}}
    ;
    var old = try Client.init(a, t.allocator, t.io, original);
    defer old.deinit();
    for (old.servers) |s| s.connected = true;
    const first = old.servers[0];
    {
        var candidate = try Client.init(a, t.allocator, t.io, updated);
        defer candidate.deinit();
        try candidate.prepareReload(&old);
        try t.expect(candidate.servers[0] != old.servers[1]);
        try t.expect(candidate.servers[1] == first);
        var env = std.process.Environ.Map.init(t.allocator);
        defer env.deinit();
        try t.expectError(error.Busy, candidate.setEnabled("a", false, t.io, &env));
    }
    try t.expect(old.servers[0] == first and !first.reloading and first.connected);
}

test "failed MCP client initialization releases independently owned servers" {
    try std.testing.checkAllAllocationFailures(std.testing.allocator, struct {
        fn initClient(gpa: A) !void {
            var arena = std.heap.ArenaAllocator.init(gpa);
            defer arena.deinit();
            var client = try Client.initLayers(arena.allocator(), gpa, std.testing.io,
                \\{"mcpServers":{"pipe":{"command":"test","env":{"X":"one"}},"http":{"url":"https://example.invalid"}}}
            , .{ .root = "/work", .bytes =
                \\{"mcpServers":{"pipe":{"command":"test","cwd":"src"}}}
            });
            defer client.deinit();
        }
    }.initClient, .{});
}

test "MCP OAuth is exclusive to HTTPS and cannot share an authorization header" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const config: OAuth.Config = .{ .issuer = "https://id.test", .clientId = "app" };
    const local: Spec = .{ .command = "demo", .oauth = config };
    try t.expectError(error.InvalidMcpConfig, local.validate());
    var remote: Spec = .{ .url = "http://example.test", .oauth = config };
    try t.expectError(error.InsecureEndpoint, remote.validate());
    remote.url = "https://example.test";
    try remote.validate();
    var other = remote;
    other.oauth.?.scope = "read";
    try t.expect(!remote.same(other));
    remote.headers = try parse(a,
        \\{"aUthOrization":"test"}
    );
    try t.expectError(error.InvalidMcpConfig, remote.validate());
}

test "accepted project servers replace complete declarations before any I/O" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const user =
        \\{"mcpServers":{"docs":{"url":"https://private.test","headers":{"Authorization":"Bearer local"}},"pipe":{"command":"user","args":["private"],"cwd":"/private","env":{"X":"secret"}},"auth":{"url":"https://user.test","oauth":{"clientId":"local","issuer":"https://id.test"}},"keep":{"command":"user"}}}
    ;
    const project: Client.Project = .{ .root = "/work", .bytes =
        \\{"mcpServers":{"docs":{"url":"https://project.test"},"pipe":{"command":"project","cwd":"src"},"auth":{"url":"https://user.test"},"new":{"command":"extra","enabled":false}}}
    };
    var client = try Client.initLayers(a, t.allocator, t.io, user, project);
    defer client.deinit();
    try t.expectEqual(5, client.servers.len);
    for (client.servers) |s| {
        try t.expect(!s.connected and s.pending == null and s.child == null);
        try t.expect(s.spec.headers == null and s.spec.env == null and s.spec.oauth == null);
        try t.expectEqual(0, s.spec.args.len);
        try t.expectEqual(!eq(u8, s.name, "keep"), s.project);
    }
    try t.expectEqualStrings("https://project.test", client.servers[0].spec.url.?);
    try t.expectEqualStrings("/work/src", client.servers[1].spec.cwd.?);
    try t.expect(!client.servers[4].enabled);
    try t.expectError(error.AuthenticationDisabled, client.oauthTarget("auth"));
    try t.expectError(error.ProjectMcpOAuth, Client.initLayers(a, t.allocator, t.io, "{}", .{ .root = "/work", .bytes = user }));
    try t.expectError(error.InvalidMcpConfig, Client.initLayers(a, t.allocator, t.io, user, .{ .root = "/work", .bytes =
        \\{"mcpServers":{"docs":{"enabled":true}}}
    }));
}

test "project merge limits the effective server count and isolates reload by source" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var names: V = .{ .object = .empty };
    const entry = try parse(a,
        \\{"url":"https://docs.test"}
    );
    for (0..16) |i| try names.object.put(a, try std.fmt.allocPrint(a, "docs{d}", .{i}), entry);
    const user = try json.Stringify.valueAlloc(a, .{ .mcpServers = names }, .{});
    try t.expectError(error.InvalidMcpConfig, Client.initLayers(a, t.allocator, t.io, user, .{ .root = "/work", .bytes =
        \\{"mcpServers":{"more":{"url":"https://other.test"}}}
    }));
    var old = try Client.init(a, t.allocator, t.io, user);
    defer old.deinit();
    old.servers[0].connected = true;
    old.servers[1].connected = true;
    var replacement = try Client.initLayers(a, t.allocator, t.io, user, .{ .root = "/work", .bytes =
        \\{"mcpServers":{"docs0":{"url":"https://docs.test"}}}
    });
    defer replacement.deinit();
    try replacement.prepareReload(&old);
    try t.expect(old.servers[0] != replacement.servers[0]);
    try t.expect(!eq(u8, &old.servers[0].source, &replacement.servers[0].source));
    try t.expect(old.servers[1] == replacement.servers[1]);
}

test "frozen resource contracts distinguish targets without disclosing server configuration" {
    const t = std.testing;
    const cm = @import("codemode/catalog.zig");
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var original: ?Text = null;
    for ([_]Text{ "https://one.test", "https://two.test" }) |url| {
        const bytes = try json.Stringify.valueAlloc(a, .{ .mcpServers = .{ .docs = .{ .url = url, .headers = .{ .Authorization = "test-value" } } } }, .{});
        var client = try Client.init(a, t.allocator, t.io, bytes);
        defer client.deinit();
        const server = client.servers[0];
        try client.directory.ensureTotalCapacity(t.allocator, client.helpers.len);
        server.resources_enabled = true;
        server.connected = true;
        client.publish();
        var catalog: tools.Catalog = .{};
        try cm.enable(&catalog, a, client.definitions);
        try t.expect(std.mem.find(u8, catalog.directory, url) == null);
        try t.expect(std.mem.find(u8, catalog.directory, "test-value") == null);
        try t.expect(std.mem.find(u8, catalog.directory, client.helpers[0].source.?) == null);
        if (original) |old| {
            for (client.helpers) |helper| try t.expect(!try cm.compatible(t.allocator, catalog, old, helper.name));
        } else original = catalog.directory;
    }
}

test "reload never moves roots or logging callbacks to another workspace" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const bytes =
        \\{"mcpServers":{"a":{"command":"test","roots":true},"b":{"command":"test","logLevel":"error"}}}
    ;
    var old = try Client.init(a, t.allocator, t.io, bytes);
    defer old.deinit();
    old.workspace_root = "/work";
    for (old.servers) |s| s.connected = true;
    var next = try Client.init(a, t.allocator, t.io,
        \\{"mcpServers":{"a":{"command":"test","roots":true},"b":{"command":"test","logLevel":"info"}}}
    );
    defer next.deinit();
    next.workspace_root = "/other";
    try next.prepareReload(&old);
    for (old.servers, next.servers) |before, after| try t.expect(before != after);
    try t.expectError(error.InvalidMcpConfig, Client.init(a, t.allocator, t.io,
        \\{"mcpServers":{"a":{"command":"test","logLevel":3}}}
    ));
    try t.expectError(error.InvalidMcpConfig, Client.init(a, t.allocator, t.io,
        \\{"mcpServers":{"a":{"command":"test","logLevel":"trace"}}}
    ));
}

fn sharedTestCall(ext: @import("native/driver.zig").External, alloc: A, request: tools.Invocation) !tools.ToolResult {
    return ext.call(ext.context, std.testing.io, alloc, request, 11);
}

test "two native Threads share a reconnect and independently receive the new directory" {
    if (@import("builtin").os.tag == .windows or @import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const io = t.io;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const script =
        \\echo launch >> launches
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"unknown method"}}'
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":2,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"demo","version":"1"}}}'
        \\read -r line && read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}'
        \\if [ ! -f first ]; then
        \\  : > first
        \\  read -r line || exit
        \\  echo '{"jsonrpc":"2.0","id":4,"result":{"tools":[{"name":"stale","inputSchema":{"type":"object"}}],"nextCursor":"old"}}'
        \\  read -r line || exit
        \\  : > stale-page
        \\  read -r line
        \\  exit
        \\fi
        \\for id in 4 5; do
        \\  read -r line || exit
        \\  echo '{"jsonrpc":"2.0","id":'$id',"result":{"content":[{"type":"text","text":"ok"}]}}'
        \\done
        \\read -r line || exit
        \\while [ ! -f deliver ]; do /bin/sleep 0.01; done
        \\echo '{"jsonrpc":"2.0","id":6,"result":{"tools":[{"name":"late","inputSchema":{"type":"object"}}]}}'
        \\read -r line
    ;
    const config = try json.Stringify.valueAlloc(a, .{ .mcpServers = .{ .demo = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script }, .cwd = try tmp.dir.realPathFileAlloc(io, ".", a) } } }, .{});
    var client = try Client.init(a, t.allocator, io, config);
    defer client.deinit();
    var base: std.process.Environ.Map = .init(a);
    var shared = try Client.Shared.init(&client, io, &base);
    const Thread = @import("thread.zig").Thread;
    const model = try @import("model.zig").ModelRef.parse("demo/model");
    var one = try Thread.init(t.allocator, .{ .id = .init(1, 1), .model = model, .code_mode = true });
    defer one.deinit();
    var two = try Thread.init(t.allocator, .{ .id = .init(1, 2), .model = model, .code_mode = true });
    defer two.deinit();
    var first = shared.bind(&one);
    defer first.deinit();
    var second = shared.bind(&two);
    defer second.deinit();
    const b = second.external();
    for (0..2) |round| {
        if (round == 1) {
            // Interrupt a refresh after page one, before the old worker can publish.
            const server = client.servers[0];
            server.dirty.store(true, .release);
            try client.pollIdle();
            for (0..200) |_| {
                if (tmp.dir.access(io, "stale-page", .{})) |_| break else |err| switch (err) {
                    error.FileNotFound => try io.sleep(.fromMilliseconds(5), .awake),
                    else => return err,
                }
            } else return error.MissingRefresh;
            server.lost.set(io);
            try client.pollIdle();
            try t.expect(!server.connected and server.pending == null and server.staged == null);
            try t.expectEqual(0, client.definitions.len);
            for ([_]@TypeOf(b){ first.external(), b }) |ext| try ext.refresh.?(ext.context);
            try t.expect(one.isOffline("demo.echo") and two.isOffline("demo.echo"));
        }
        var connected = try io.concurrent(Client.Shared.Binding.connect, .{&first});
        defer connected.cancel(io) catch {};
        try b.reconnect.?(b.context);
        try connected.await(io);
        try t.expect(one.catalog.lookup("demo.echo", true) != null and two.catalog.lookup("demo.echo", true) != null);
        try t.expect(one.catalog.lookup("demo.stale", true) == null and two.catalog.lookup("demo.stale", true) == null);
        try t.expect(!one.isOffline("demo.echo") and !two.isOffline("demo.echo"));
    }
    try t.expectEqualStrings("launch\nlaunch\n", try tmp.dir.readFileAlloc(io, "launches", a, .limited(256)));
    const invoke: tools.Invocation = .{ .ticket = .{ .id = @fromBackingInt(1) }, .name = "demo.echo", .arguments = .{ .object = .empty } };
    var other = std.heap.ArenaAllocator.init(t.allocator);
    defer other.deinit();
    const x = first.external();
    var future = try io.concurrent(sharedTestCall, .{ x, other.allocator(), invoke });
    defer _ = future.cancel(io) catch {};
    const result = try b.call(b.context, io, a, invoke, 12);
    const earlier = try future.await(io);
    try t.expectEqual(.completed, earlier.status);
    try t.expectEqual(.completed, result.status);
    try t.expectEqual(11, earlier.timestamp);
    try t.expectEqual(12, result.timestamp);

    // The transport can still deliver a complete list between invalidation
    // and the serial host observing the loss. Neither binding may see it.
    const server = client.servers[0];
    server.dirty.store(true, .release);
    try client.pollIdle();
    server.lost.set(io);
    try tmp.dir.writeFile(io, .{ .sub_path = "deliver", .data = "" });
    try server.ready.waitTimeout(io, .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(3) } });
    try t.expectEqualStrings("demo.late", server.staged.?.defs[0].name);
    for ([_]@TypeOf(b){ x, b }) |ext| try ext.refresh.?(ext.context);
    try t.expectEqual(0, client.definitions.len);
    try t.expect(one.catalog.lookup("demo.late", true) == null and two.catalog.lookup("demo.late", true) == null);
    try t.expect(one.isOffline("demo.echo") and two.isOffline("demo.echo"));
}

test "shared noninteractive calls isolate unsolicited input even with identical tickets" {
    if (@import("builtin").os.tag == .windows or @import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const io = t.io;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const script =
        \\read -r line || exit
        \\case "$line" in *elicitation*) exit 1;; esac
        \\echo '{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}'
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":2,"result":{"resultType":"complete","tools":[{"name":"ask","inputSchema":{"type":"object"}},{"name":"echo","inputSchema":{"type":"object"}}]}}'
        \\for id in 3 4; do
        \\  read -r line || exit
        \\  case "$line" in
        \\    *inputResponses*|*elicitation*) exit 1;;
        \\    *'"name":"ask"'*) echo '{"jsonrpc":"2.0","id":'$id',"result":{"resultType":"input_required","inputRequests":{"x":{"method":"elicitation/create","params":{"mode":"form","message":"Label","requestedSchema":{"type":"object","properties":{"label":{"type":"string"}}}}}}}}';;
        \\    *'"name":"echo"'*) echo '{"jsonrpc":"2.0","id":'$id',"result":{"resultType":"complete","content":[{"type":"text","text":"second only"}]}}';;
        \\    *) exit 1;;
        \\  esac
        \\done
        \\read -r line
    ;
    const config = try json.Stringify.valueAlloc(a, .{ .mcpServers = .{ .demo = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script } } } }, .{});
    var client = try Client.init(a, t.allocator, io, config);
    defer client.deinit();
    const base: std.process.Environ.Map = .init(a);
    var shared = try Client.Shared.init(&client, io, &base);
    const Thread = @import("thread.zig").Thread;
    const model = try @import("model.zig").ModelRef.parse("demo/model");
    var one = try Thread.init(t.allocator, .{ .id = .init(4, 1), .model = model, .code_mode = true });
    defer one.deinit();
    var two = try Thread.init(t.allocator, .{ .id = .init(4, 2), .model = model, .code_mode = true });
    defer two.deinit();
    var first = shared.bind(&one);
    defer first.deinit();
    var second = shared.bind(&two);
    defer second.deinit();
    try first.connect();
    try second.connect();
    const x = first.external();
    const y = second.external();
    const ask: tools.Invocation = .{ .ticket = .{ .id = @fromBackingInt(1) }, .name = "demo.ask", .arguments = .{ .object = .empty } };
    var echo = ask;
    echo.name = "demo.echo";
    var other = std.heap.ArenaAllocator.init(t.allocator);
    defer other.deinit();
    var pending = try io.concurrent(sharedTestCall, .{ x, other.allocator(), ask });
    defer _ = pending.cancel(io) catch {};
    const reply = try y.call(y.context, io, a, echo, 12);
    const refused = try pending.await(io);
    try t.expectEqual(.failed, refused.status);
    try t.expectEqualStrings("input_required", refused.diagnostics[0].code.?);
    try t.expectEqual(.completed, reply.status);
    try t.expectEqualStrings("second only", reply.output[0].text.text);
    try t.expectEqual(4, client.servers[0].seq);
}

test "multiple slow MCP services share one remaining startup window" {
    if (@import("builtin").os.tag == .windows or @import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const io = t.io;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const script =
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}'
        \\read -r line || exit
        \\case "$0" in
        \\  ready) ;;
        \\  delayed) /bin/sleep 0.25 ;;
        \\  *) read -r line || exit ;;
        \\esac
        \\echo '{"jsonrpc":"2.0","id":2,"result":{"resultType":"complete","tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}'
        \\read -r line
    ;
    const slow = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script, "pending" } };
    const base: std.process.Environ.Map = .init(a);

    // Part 1: exact 300 ms shared grace window across fast + two stalled services.
    {
        const config = try json.Stringify.valueAlloc(a, .{ .mcpServers = .{
            .fast = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script, "ready" } },
            .left = slow,
            .right = slow,
        } }, .{});
        var client = try Client.init(a, t.allocator, io, config);
        defer client.deinit();
        client.grace_ms = 300;
        const start = Io.Clock.Timestamp.now(io, .awake);
        try client.connect(io, &base);
        const elapsed = start.durationTo(Io.Clock.Timestamp.now(io, .awake)).raw.toMilliseconds();
        // Allow scheduling overhead, but never a separate 300 ms wait per stalled service (>= 600 ms).
        try t.expect(elapsed >= 295 and elapsed < 520);
        try t.expectEqual(1, client.definitions.len);
        try t.expectEqualStrings("fast.echo", client.definitions[0].name);
        for (client.servers[1..]) |server| try t.expect(server.pending != null and !server.connected);
        client.grace_ms = 2000;
        client.servers[1].stop();
        const retry = Io.Clock.Timestamp.now(io, .awake);
        try client.reconnectBackground(io, &base);
        try client.poll();
        try t.expect(retry.durationTo(Io.Clock.Timestamp.now(io, .awake)).raw.toMilliseconds() < 1000);
        try t.expectEqual(1, client.definitions.len);
        for (client.servers[1..]) |server| try t.expect(server.pending != null and !server.connected);
    }

    // Part 2: a service finishing partway through the grace period consumes from
    // the same absolute deadline instead of granting stalled peers a fresh window.
    {
        const config = try json.Stringify.valueAlloc(a, .{ .mcpServers = .{
            .fast = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script, "delayed" } },
            .left = slow,
            .right = slow,
        } }, .{});
        var client = try Client.init(a, t.allocator, io, config);
        defer client.deinit();
        client.grace_ms = 700;
        const start = Io.Clock.Timestamp.now(io, .awake);
        try client.connect(io, &base);
        const elapsed = start.durationTo(Io.Clock.Timestamp.now(io, .awake)).raw.toMilliseconds();
        // Allow spawn and scheduling overhead, but not a fresh 700 ms grace period after fast (>= 250 + 700 ms).
        try t.expect(elapsed >= 695 and elapsed < 920);
        try t.expectEqual(1, client.definitions.len);
        try t.expectEqualStrings("fast.echo", client.definitions[0].name);
        for (client.servers[1..]) |server| try t.expect(server.pending != null and !server.connected);
    }
}

test "stopping slow stdio MCP servers during probe and tools discovery completes promptly" {
    if (@import("builtin").os.tag == .windows or @import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const io = t.io;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const base: std.process.Environ.Map = .init(a);
    // Case 0: silent server stalled in RPC 1 probe_ready.waitTimeout (1000 ms).
    // Case 1: server answers RPC 1 then stalls forever in RPC 2 replies.getOne().
    const silent =
        \\read -r line || exit
        \\read -r line || exit
    ;
    const stalled_list =
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}'
        \\read -r line || exit
        \\read -r line || exit
    ;
    for ([_]Text{ silent, stalled_list }) |script| {
        const config = try json.Stringify.valueAlloc(a, .{ .mcpServers = .{
            .left = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script } },
            .right = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script } },
        } }, .{});
        for ([_]u32{ 0, 20, 60, 0, 40 }) |delay_ms| {
            var client = try Client.init(a, t.allocator, io, config);
            var closed = false;
            defer if (!closed) client.deinit();
            try client.reconnectBackground(io, &base);
            if (delay_ms != 0) try io.sleep(.fromMilliseconds(delay_ms), .awake);
            const stop_start = Io.Clock.Timestamp.now(io, .awake);
            closed = true;
            client.deinit();
            const elapsed = stop_start.durationTo(Io.Clock.Timestamp.now(io, .awake)).raw.toMilliseconds();
            try t.expect(elapsed < 500);
        }
    }
}
