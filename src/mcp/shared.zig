//! An opt-in, noninteractive native host. The owner keeps the client, environment
//! and bindings at stable addresses until all drivers stop. Never access the
//! client outside this adapter while a driver is running.
const std = @import("std");
const Client = @import("../mcp.zig").Client;
const Thread = @import("../thread.zig").Thread;
const External = @import("../native/driver.zig").External;
const tools = @import("../tools.zig");
const Io = std.Io;
const Text = []const u8;
const Shared = @This();

client: *Client,
io: Io,
base: *const std.process.Environ.Map,
mutex: Io.Mutex = .init,
attempt: std.atomic.Value(u64) = .init(0),
revision: u64 = 1,

/// Use a fresh client for each workspace and credential scope. Interactive
/// callbacks cannot be routed by ticket alone across independent Threads.
pub fn init(client: *Client, io: Io, base: *const std.process.Environ.Map) !Shared {
    if (client.handler != null or client.progress != null or client.directory.capacity != 0) return error.InvalidSharedClient;
    return .{ .client = client, .io = io, .base = base };
}

pub fn bind(self: *Shared, thread: *Thread) Binding {
    return .{ .shared = self, .thread = thread };
}

pub const Binding = struct {
    shared: *Shared,
    thread: *Thread,
    revision: u64 = 0,
    directory: Text = "",

    pub fn deinit(self: *Binding) void {
        self.shared.client.gpa.free(self.directory);
        self.* = undefined;
    }

    pub fn external(self: *Binding) External {
        return .{ .context = self, .refresh = refresh, .reconnect = reconnect, .call = call };
    }

    pub fn connect(self: *Binding) !void {
        try self.update(true);
    }

    fn refresh(ctx: *anyopaque) anyerror!void {
        const self: *Binding = @ptrCast(@alignCast(ctx));
        try self.update(false);
    }

    fn reconnect(ctx: *anyopaque) anyerror!void {
        const self: *Binding = @ptrCast(@alignCast(ctx));
        try self.connect();
    }

    fn update(self: *Binding, retry: bool) !void {
        const host = self.shared;
        const client = host.client;
        const observed = host.attempt.load(.acquire);
        try host.mutex.lock(host.io);
        defer host.mutex.unlock(host.io);
        if (client.workspace_root) |root| {
            const env = self.thread.caps.env orelse return error.BindingMismatch;
            if (!std.mem.eql(u8, env.root orelse env.cwd, root)) return error.BindingMismatch;
        }
        try client.poll();
        if (retry and client.disconnected() and observed == host.attempt.load(.monotonic)) {
            const next = try std.math.add(u64, observed, 1);
            try client.connect(host.io, host.base);
            host.attempt.store(next, .release);
        }
        // A publication is consumed separately by every attached Thread.
        if (client.changed) {
            host.revision = try std.math.add(u64, host.revision, 1);
            client.changed = false;
        }
        if (self.revision == host.revision) return;
        var offline: [16]Text = undefined;
        try self.thread.replaceBindings(client.definitions, client.offlineNamespaces(&offline));
        const snapshot = try client.gpa.dupe(u8, self.thread.caps.catalog.directory);
        client.gpa.free(self.directory);
        self.directory = snapshot;
        self.revision = host.revision;
    }

    fn call(ctx: *anyopaque, _: Io, a: std.mem.Allocator, invoke: tools.Invocation, timestamp: u64) anyerror!tools.ToolResult {
        const self: *Binding = @ptrCast(@alignCast(ctx));
        const host = self.shared;
        try host.mutex.lock(host.io);
        defer host.mutex.unlock(host.io);
        const client = host.client;
        try client.poll();
        // Another driver may have refreshed or reconnected since publication.
        if (self.revision == 0 or !try @import("../codemode/catalog.zig").compatible(client.gpa, .{ .external = client.definitions }, self.directory, invoke.name)) {
            return .{ .ticket = invoke.ticket, .timestamp = timestamp, .status = .failed, .output = &.{}, .diagnostics = &.{.{ .severity = .@"error", .code = "unavailable", .message = "MCP binding changed. Call was not sent." }} };
        }
        return Client.call(client, host.io, a, invoke, timestamp);
    }
};
