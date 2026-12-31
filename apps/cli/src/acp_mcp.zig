//! CLI-layer MCP bridge injected into `octoii_acp.Agent` via its thin
//! `McpBridge` vtable so `packages/acp` maintains zero dependency on `packages/mcp`.
const std = @import("std");
const oct = @import("octoii_core");
const mcp = @import("octoii_mcp");
const acp = @import("octoii_acp");

const Allocator = std.mem.Allocator;
const Io = std.Io;
const Dir = Io.Dir;
const V = std.json.Value;
const Text = []const u8;

pub const Bridge = struct {
    gpa: Allocator,
    user_dir: Dir,
    environ_map: *const std.process.Environ.Map,

    pub fn interface(self: *Bridge) acp.agent.McpBridge {
        return .{
            .context = self,
            .attach = attachImpl,
        };
    }

    const Attachment = struct {
        gpa: Allocator,
        arena: std.heap.ArenaAllocator,
        client: mcp.Client,
        elicitor: acp.agent.Elicitor,
        cwd: []u8,

        fn askElicitation(ctx: *anyopaque, io: Io, a: Allocator, q: mcp.Elicitation.Question) anyerror!mcp.Elicitation.Answer {
            const self: *Attachment = @ptrCast(@alignCast(ctx));
            const tid = try std.fmt.allocPrint(a, "{d}", .{@backingInt(q.ticket.id)});
            const query: acp.agent.ElicitationQuery = .{
                .server = q.server,
                .tool_call_id = tid,
                .message = q.message,
                .mode = switch (q.mode) {
                    .form => |schema| .{ .form = schema },
                    .url => |u| .{ .url = .{ .url = u.url, .elicitation_id = u.elicitation_id } },
                },
            };
            const answer = try self.elicitor.ask(self.elicitor.context, io, a, query);
            return switch (answer) {
                .accept => |content| switch (q.mode) {
                    .form => .{ .accept = content },
                    // Do not emit `elicitation/complete` on user acceptance; per ACP v2
                    // completion is only reported once the external URL flow completes.
                    .url => .{ .accept = null },
                },
                .decline => .decline,
                .cancel => .cancel,
            };
        }

        fn callImpl(ctx: *anyopaque, io: Io, a: Allocator, call: oct.Invocation, timestamp: u64) anyerror!oct.ToolResult {
            const self: *Attachment = @ptrCast(@alignCast(ctx));
            return mcp.Client.call(&self.client, io, a, call, timestamp);
        }

        fn refreshImpl(ctx: *anyopaque) anyerror!void {
            const self: *Attachment = @ptrCast(@alignCast(ctx));
            try self.client.poll();
        }

        fn deinitImpl(ctx: *anyopaque) void {
            const self: *Attachment = @ptrCast(@alignCast(ctx));
            const gpa = self.gpa;
            self.client.deinit();
            gpa.free(self.cwd);
            self.arena.deinit();
            gpa.destroy(self);
        }
    };

    fn encodeMcpConfig(a: Allocator, cwd: Text, servers: []const acp.protocol.McpServer) ![]u8 {
        var root: std.json.ObjectMap = .empty;
        var map: std.json.ObjectMap = .empty;
        for (servers) |srv| {
            var entry: std.json.ObjectMap = .empty;
            switch (srv) {
                .stdio => |s| {
                    try entry.put(a, "command", .{ .string = s.command });
                    try entry.put(a, "cwd", .{ .string = cwd });
                    if (s.args.len != 0) {
                        var arr = std.json.Array.init(a);
                        for (s.args) |arg| try arr.append(.{ .string = arg });
                        try entry.put(a, "args", .{ .array = arr });
                    }
                    if (s.env.len != 0) {
                        var env_obj: std.json.ObjectMap = .empty;
                        for (s.env) |ev| try env_obj.put(a, ev.name, .{ .string = ev.value });
                        try entry.put(a, "env", .{ .object = env_obj });
                    }
                    try map.put(a, s.name, .{ .object = entry });
                },
                .http => |h| {
                    try entry.put(a, "url", .{ .string = h.url });
                    if (h.headers.len != 0) {
                        var hdr_obj: std.json.ObjectMap = .empty;
                        for (h.headers) |hdr| try hdr_obj.put(a, hdr.name, .{ .string = hdr.value });
                        try entry.put(a, "headers", .{ .object = hdr_obj });
                    }
                    try map.put(a, h.name, .{ .object = entry });
                },
            }
        }
        try root.put(a, "mcpServers", .{ .object = map });
        return std.json.Stringify.valueAlloc(a, V{ .object = root }, .{});
    }

    fn attachImpl(
        ctx: *anyopaque,
        io: Io,
        _: Allocator,
        session_cwd: Text,
        servers: []const acp.protocol.McpServer,
        elicitor: acp.agent.Elicitor,
    ) anyerror!acp.agent.McpAttachment {
        const self: *Bridge = @ptrCast(@alignCast(ctx));
        const att = try self.gpa.create(Attachment);
        errdefer self.gpa.destroy(att);

        att.* = .{
            .gpa = self.gpa,
            .arena = std.heap.ArenaAllocator.init(self.gpa),
            .client = undefined,
            .elicitor = elicitor,
            .cwd = try self.gpa.dupe(u8, session_cwd),
        };
        errdefer {
            self.gpa.free(att.cwd);
            att.arena.deinit();
        }

        const a = att.arena.allocator();
        const cfg_json = try encodeMcpConfig(a, att.cwd, servers);
        // Construct `mcp.Client` directly in its final heap slot with a single owner `errdefer`.
        att.client = try mcp.Client.init(a, self.gpa, io, cfg_json);
        errdefer att.client.deinit();

        att.client.auth_dir = self.user_dir;
        att.client.workspace_root = att.cwd;
        att.client.grace_ms = 5000;
        att.client.handler = .{
            .context = att,
            .ask = Attachment.askElicitation,
            .url = elicitor.supports_url,
        };
        try att.client.connect(io, self.environ_map);
        try att.client.poll();

        return .{
            .context = att,
            .definitions = att.client.definitions,
            .call_fn = Attachment.callImpl,
            .refresh_fn = Attachment.refreshImpl,
            .deinit_fn = Attachment.deinitImpl,
        };
    }
};
