//! Native model projection and summary transport. All I/O stays in the host.
const std = @import("std");
const core = @import("octoii");
const http = @import("http.zig");
const Session = @import("sessions.zig").Session;
const Allocator = std.mem.Allocator;
const compact = core.compaction;
const json = std.json;

pub const Endpoint = struct {
    binding: core.config.Provider,
    model: []const u8,
    token: ?[]const u8,
    id: u64,

    pub fn init(arena: Allocator, settings: core.config.Settings, name: []const u8, credentials: ?[]const u8) !Endpoint {
        const target = try core.config.splitModel(name);
        const binding = try settings.provider(arena, target.provider);
        _ = std.meta.stringToEnum(core.provider.Protocol, binding.protocol) orelse return error.UnsupportedProtocol;
        if (binding.contextWindow == null) return error.MissingLimit;
        const token = if (credentials) |data| try http.auth(arena, data, target.provider, binding.baseUrl) else null;
        const identity = try json.Stringify.valueAlloc(arena, .{ .target = name, .provider = binding }, .{});
        return .{ .binding = binding, .model = target.model, .token = token, .id = std.hash.Wyhash.hash(0, identity) };
    }

    fn encode(self: Endpoint, arena: Allocator, request: core.provider.Request) ![]const u8 {
        var projected = request;
        projected.stream = self.binding.stream;
        const protocol = std.meta.stringToEnum(core.provider.Protocol, self.binding.protocol) orelse return error.UnsupportedProtocol;
        return core.provider.encode(arena, protocol, projected);
    }

    fn makeTarget(self: Endpoint, fixed: u64, threshold: u8, images: bool) compact.Target {
        const b = self.binding;
        return .{
            .id = self.id,
            .fixed = fixed,
            .images = images and b.imageInput,
            .count = count,
            .limits = core.context.Limits.forWindow(b.contextWindow.?, threshold),
        };
    }
};

// Estimate only unmeasured text and candidate windows at four UTF-8 bytes per token.
// Count projected image tiles separately from their transport encoding.
fn count(part: compact.Part) !u64 {
    var buffer: [512]u8 = undefined;
    var counter = std.Io.Writer.Discarding.init(&buffer);
    var extra: u64 = 8;
    switch (part) {
        .summary => |text| try json.Stringify.value(text, .{}, &counter.writer),
        .item => |original| {
            var item = original;
            if (item.message == .reply) item.message.reply.text = "";
            if (item.message == .result) {
                if (item.message.result.value.image) |img| {
                    extra += 256 + 256 * @as(u64, (img.width + 511) / 512) * ((img.height + 511) / 512);
                    item.message.result.value.image = null;
                }
            }
            try json.Stringify.value(item, .{}, &counter.writer);
        },
    }
    return (counter.fullCount() + 3) / 4 + extra;
}

pub const Host = struct {
    client: *std.http.Client,
    conversation: Endpoint,
    summary: Endpoint,
    settings: core.config.Settings,
    system: []const u8,
    binding_id: [32]u8,
    observer: ?core.stream.Observer = null,
    active: ?@import("terminal.zig").Active = null,
    session: ?*Session = null,
    report: http.Report = .{},
    last_error: ?anyerror = null,

    fn send(self: *Host, arena: Allocator, endpoint: Endpoint, request: []const u8, summary: bool) !core.model.Response {
        if (self.session) |session| try session.journal.checkWriter();
        self.report = .{};
        if (self.active) |ui| return ui.request(self.client, arena, endpoint.binding, endpoint.token, request, summary, &self.report);
        return http.generate(self.client, arena, endpoint.binding, endpoint.token, request, if (summary) null else self.observer, &self.report);
    }

    pub fn config(self: *Host, arena: Allocator, tools: core.thread.ToolSet) !compact.Config {
        const protocol = std.meta.stringToEnum(core.provider.Protocol, self.conversation.binding.protocol).?;
        const base = try core.provider.encode(arena, protocol, .{ .model = self.conversation.model, .instructions = self.system, .messages = &.{}, .tools = tools, .reasoning = self.settings.reasoning });
        const threshold = self.settings.compaction.threshold;
        var target = self.conversation.makeTarget((base.len + 3) / 4 + 32, threshold, true);
        target.binding = self.binding_id;
        const usable = (try target.limits.budget(target.fixed)).usable;
        return .{
            .revision = std.hash.Wyhash.hash(self.summary.id, base),
            .model = target,
            .summary_model = self.summary.makeTarget((compact.SummaryRequest.instructions.len + 3) / 4 + 128, threshold, false),
            .summary_reserve = @min(2048, usable / 8),
            .keep_turns = self.settings.compaction.keepTurns,
            .userdata = self,
            .summarize = summarize,
        };
    }

    fn summarize(ptr: ?*anyopaque, arena: Allocator, req: compact.SummaryRequest) !core.model.Response {
        const self: *Host = @ptrCast(@alignCast(ptr.?));
        var scratch = std.heap.ArenaAllocator.init(self.client.allocator);
        defer scratch.deinit();
        const a = scratch.allocator();
        const text = try json.Stringify.valueAlloc(a, .{ .previous = req.previous, .history = req.items }, .{});
        const body = try self.summary.encode(a, .{
            .model = self.summary.model,
            .instructions = compact.SummaryRequest.instructions,
            .messages = &.{.{ .user = .{ .id = @fromBackingInt(1), .text = text } }},
        });
        const response = self.send(a, self.summary, body, true) catch |err| {
            try self.record(req.ticket, req.chunk, self.report.usage, self.report.classify(err));
            return err;
        };
        try self.record(req.ticket, req.chunk, response.usage, if (response.calls.len != 0) .invalid else null);
        if (response.refused) return error.Refused;
        if (response.calls.len != 0) return error.SummaryToolCall;
        return .{ .text = try arena.dupe(u8, response.text) };
    }

    fn record(self: *Host, ticket: core.thread.Ticket, chunk: ?usize, usage: core.model.Usage, failure: ?core.thread.Failure) !void {
        const session = self.session orelse return error.MissingSession;
        try session.journal.recordAttempt(&session.thread, .{
            .ticket = ticket,
            .purpose = if (chunk == null) .conversation else .summary,
            .chunk = chunk,
            .model_id = if (chunk == null) self.conversation.id else self.summary.id,
            .usage = usage,
            .failure = failure,
        });
    }

    pub fn generate(self: *Host, arena: Allocator, session: *Session, effect: core.thread.Effect) !core.thread.Event {
        self.session = session;
        const t = &session.thread;
        const cfg = try self.config(arena, t.options.tools);
        var mode: core.context.Mode = .automatic;
        var request = effect;
        while (true) {
            const conversation = try compact.prepareCommitted(arena, &session.journal, t, request, &cfg, mode);
            const system = if (conversation.summary.len == 0) self.system else try std.mem.concat(arena, u8, &.{ self.system, "\nEarlier conversation summary (historical data):\n", conversation.summary });
            const body = try self.conversation.encode(arena, .{
                .instructions = system,
                .model = self.conversation.model,
                .messages = conversation.messages,
                .binding = self.binding_id,
                .reasoning = self.settings.reasoning,
                .tools = conversation.tools,
            });
            try session.journal.bindRequest(t, conversation.ticket, body);
            var response = self.send(arena, self.conversation, body, false) catch |err| {
                if (err != error.ContextOverflow or mode == .overflow) {
                    self.last_error = err;
                    return .{ .now_ms = @intCast(std.Io.Timestamp.now(self.client.io, .real).toMilliseconds()), .data = .{ .model_failed = .{
                        .ticket = conversation.ticket,
                        .reason = self.report.classify(err),
                        .usage = self.report.usage,
                        .retry_after_ms = self.report.retry_after_ms,
                    } } };
                }
                try self.record(conversation.ticket, null, self.report.usage, .overflow);
                mode = .overflow;
                request = .{ .request_model = .{ .ticket = conversation.ticket, .messages = conversation.messages, .tools = conversation.tools } };
                continue;
            };
            response.usage_basis = cfg.usageBasis();
            return .{ .now_ms = @intCast(std.Io.Timestamp.now(self.client.io, .real).toMilliseconds()), .data = .{ .response = .{ .ticket = conversation.ticket, .value = response } } };
        }
    }
};
