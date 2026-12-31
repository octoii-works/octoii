//! Host-owned MCP tool client. Only validated, ready definitions enter a Thread.
const std = @import("std");
const tools = @import("tools.zig");
const msg = @import("message.zig");
const elicitation = @import("mcp/elicitation.zig");
const resources = @import("mcp/resources.zig");
const host = @import("mcp/host.zig");
const modern = @import("mcp/modern.zig");
const config = @import("mcp/config.zig");
const discovery = @import("mcp/discovery.zig");
const transport = @import("mcp/transport.zig");
const OAuth = @import("native/oauth.zig");
const A = std.mem.Allocator;
const Io = std.Io;
const Text = []const u8;
const eq = std.mem.eql;

pub const Progress = config.Progress;
pub const Server = discovery.Server;

pub const Client = struct {
    pub const Shared = @import("mcp/shared.zig");
    pub const Log = host.Message;
    pub const LogSink = host.Sink;
    pub const LogLevel = host.Level;
    pub const Project = config.Project;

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

    pub fn checkConfig(a: A, user: Text, project: ?Project, path: *Text) !void {
        var declarations: config.Declarations = .empty;
        try config.layers(a, &declarations, user, project, path);
    }

    pub fn init(a: A, gpa: A, io: Io, bytes: Text) !Client {
        return initLayers(a, gpa, io, bytes, null);
    }

    /// Only pass a project document accepted by the host. Parsing both
    /// layers is inert. Network and process I/O begin in connect().
    pub fn initLayers(a: A, gpa: A, io: Io, user: Text, project: ?Project) !Client {
        var declarations: config.Declarations = .empty;
        var path: Text = "";
        try config.layers(a, &declarations, user, project, &path);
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

    pub fn publish(self: *Client) void {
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
                transport.cancelCall(s, a);
                s.stop();
            }
            const outcome = blk: {
                defer select.cancelDiscard();
                errdefer {
                    s.probe_ready.set(s.io);
                    s.replies.close(s.io);
                }
                try select.concurrent(.deadline, transport.timeout, .{ io, @as(i64, 30000) });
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
                    transport.cancelCall(s, a);
                    s.stop();
                    return failed(a, invoke, timestamp, .interrupted, "MCP call timed out. The operation may have completed.");
                },
            }
        };
        return failed(a, invoke, timestamp, .failed, "MCP server is unavailable.");
    }
};

fn failed(a: A, call: tools.Invocation, ts: u64, status: tools.ToolStatus, reason: Text) !tools.ToolResult {
    return .{ .ticket = call.ticket, .timestamp = ts, .status = status, .output = &.{}, .diagnostics = try a.dupe(msg.Diagnostic, &.{.{ .severity = .@"error", .code = @tagName(status), .message = reason }}) };
}

test {
    _ = @import("mcp/tests.zig");
}
