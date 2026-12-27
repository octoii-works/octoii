//! Application-facing driver for one Thread. The low-level step interface
//! remains available in thread.zig for hosts with asynchronous storage.
const std = @import("std");
const core = @import("thread.zig");
const planner = @import("compaction.zig");
const Journal = @import("journal.zig").Journal;
const Allocator = std.mem.Allocator;

pub const Receipt = struct { input: core.InputId, turn: core.TurnId };

pub const Workspace = struct {
    context: ?*anyopaque = null,
    tools: core.ToolSet = .{},
    submit: *const fn (?*anyopaque, core.Invocation) void,
};

pub const Provider = struct {
    context: ?*anyopaque = null,
    submit: *const fn (?*anyopaque, @import("model.zig").Model, planner.Conversation) void,
    /// Resolve projection settings for the selected model at each request.
    plan: *const fn (?*anyopaque, Allocator, @import("model.zig").Model, core.ToolSet) anyerror!planner.Config,
};

/// Submissions borrow arguments for the duration of the callback. Copy them
/// before scheduling work and return results through resolve on a later tick.
pub const Options = struct {
    model: @import("model.zig").Model,
    provider: Provider,
    workspace: ?Workspace = null,
    store: ?*Journal = null,
    observer: ?core.Observer = null,
    bindings: []const @import("registry.zig").Binding = &.{},
    before: core.HookScope = .none,
    after: core.HookScope = .none,
    seed: u32 = 1,
    host: ?*anyopaque = null,
    /// Timers, cancellation, external bindings and subscribed hooks.
    dispatch: *const fn (?*anyopaque, core.Effect) void,

    fn settings(self: Options) core.Options {
        return .{
            .model = self.model,
            .workspace = if (self.workspace) |ws| ws.tools else null,
            .tools = if (self.workspace) |ws| ws.tools else .{},
            .durable = true,
            .seed = self.seed,
            .observer = self.observer,
            .bindings = self.bindings,
            .before_tool_call = self.before,
            .after_tool_call = self.after,
        };
    }
};

pub const Thread = struct {
    state: core.Thread,
    options: Options,
    memory: Journal,
    busy: bool = false,

    pub fn init(gpa: Allocator, id: core.ThreadId, options: Options) !Thread {
        if (options.store) |j| {
            if (j.store.thread != id) return error.WrongThread;
            if (j.headSeq() != 0) return error.AlreadyStarted;
        }
        return .{ .state = try core.Thread.initWithOptions(gpa, id, options.settings()), .options = options, .memory = Journal.init(id) };
    }

    fn store(self: *Thread) *Journal {
        return self.options.store orelse &self.memory;
    }

    pub fn restore(gpa: Allocator, options: Options, now_ms: u64) !Thread {
        const j = options.store orelse return error.MissingStore;
        if (j.headSeq() == 0) return error.NotFound;
        var self = Thread{
            .state = try j.restoreWindow(gpa, options.settings()),
            .options = options,
            .memory = Journal.init(j.store.thread),
        };
        errdefer self.deinit();
        if (self.state.phase != .idle and !@import("model.zig").Model.sameBinding(self.state.active_model, options.model)) return error.BindingMismatch;
        _ = try self.publish(try j.resumePending(&self.state, now_ms));
        return self;
    }

    pub fn deinit(self: *Thread) void {
        self.memory.deinit(self.state.gpa);
        self.state.deinit();
    }

    pub fn status(self: *const Thread) core.Status {
        return self.state.status();
    }

    pub fn prompt(self: *Thread, now_ms: u64, input: core.Input) !Receipt {
        return (try self.drive(.{ .now_ms = now_ms, .data = .{ .command = .{ .prompt = input } } })) orelse error.MissingReceipt;
    }

    pub fn resolve(self: *Thread, now_ms: u64, result: core.HostResult) !void {
        _ = try self.drive(.{ .now_ms = now_ms, .data = .{ .result = result } });
    }

    pub fn cancel(self: *Thread, now_ms: u64, turn: core.TurnId) !void {
        _ = try self.drive(.{ .now_ms = now_ms, .data = .{ .command = .{ .cancel = turn } } });
    }

    pub fn configure(self: *Thread, now_ms: u64, patch: core.Configuration) !void {
        _ = try self.drive(.{ .now_ms = now_ms, .data = .{ .command = .{ .configure = patch } } });
    }

    pub fn compact(self: *Thread, now_ms: u64) !void {
        if (self.busy) return error.Busy;
        if (self.state.phase != .idle) {
            _ = try self.drive(.{ .now_ms = now_ms, .data = .{ .command = .compact } });
            return;
        }
        self.busy = true;
        defer self.busy = false;
        var arena = std.heap.ArenaAllocator.init(self.state.gpa);
        defer arena.deinit();
        const p = self.options.provider;
        const config = try p.plan(p.context, arena.allocator(), self.state.active_model, self.state.active_tools);
        self.state.now_ms = now_ms;
        try planner.compactIdle(arena.allocator(), self.store(), &self.state, &config);
        if (self.options.observer) |obs| obs.onEvent(obs.context, .{ .compacted = .{ .through_seq = self.state.context_state.through_seq } });
    }

    pub fn fork(self: *Thread, id: core.ThreadId, dest: ?*Journal) !Thread {
        if (self.busy) return error.Busy;
        if (id == self.state.id) return error.WrongThread;
        if (dest) |j| if (j.store.thread != id) return error.WrongThread;
        var opts = self.options;
        opts.store = dest;
        opts.model = self.state.active_model;
        var memory = Journal.init(id);
        errdefer memory.deinit(self.state.gpa);
        const child = try self.store().forkNamed(&self.state, dest orelse &memory, opts.settings(), null);
        opts.model = child.active_model;
        return .{ .state = child, .options = opts, .memory = memory };
    }

    fn drive(self: *Thread, delivery: core.Delivery) !?Receipt {
        if (self.busy) return error.Busy;
        self.busy = true;
        defer self.busy = false;
        const effects = try self.store().step(&self.state, delivery, .none);
        return self.publish(effects);
    }

    fn publish(self: *Thread, effects: []const core.Effect) !?Receipt {
        var receipt: ?Receipt = null;
        var request: ?core.ModelRequestEffect = null;
        for (effects) |effect| switch (effect) {
            .emit => |event| if (event == .input_accepted) {
                const r = event.input_accepted;
                receipt = .{ .input = r.input, .turn = r.turn };
            },
            .model => |m| request = m,
            .tool => |call| {
                if (call.action == .external) {
                    self.options.dispatch(self.options.host, effect);
                } else {
                    const ws = self.options.workspace orelse return error.MissingWorkspace;
                    ws.submit(ws.context, call);
                }
            },
            .hook, .timer, .cancel => self.options.dispatch(self.options.host, effect),
            .commit, .load => return error.UnresolvedStorage,
        };
        // Preparing a summary may advance the state and invalidate the batch.
        if (request) |m| {
            const p = self.options.provider;
            var arena = std.heap.ArenaAllocator.init(self.state.gpa);
            defer arena.deinit();
            const a = arena.allocator();
            const config = try p.plan(p.context, a, m.model, m.tools);
            const conversation = try planner.prepareCommitted(a, self.store(), &self.state, .{ .model = m }, &config, .automatic);
            p.submit(p.context, self.state.active_model, conversation);
        }
        return receipt;
    }
};

const Harness = struct {
    ticket: ?core.Ticket = null,
    sent: usize = 0,
    fn dispatch(_: ?*anyopaque, effect: core.Effect) void {
        std.debug.assert(effect == .cancel);
    }
    fn submit(ptr: ?*anyopaque, _: @import("model.zig").Model, req: planner.Conversation) void {
        const self: *Harness = @ptrCast(@alignCast(ptr.?));
        self.sent += 1;
        self.ticket = req.ticket;
    }
    fn count(_: planner.Part) !u64 {
        return 1;
    }
    fn summary(_: ?*anyopaque, _: Allocator, _: planner.SummaryRequest) !@import("model.zig").Response {
        return error.UnexpectedSummary;
    }
    fn plan(_: ?*anyopaque, _: Allocator, m: @import("model.zig").Model, _: core.ToolSet) !planner.Config {
        return .{ .revision = 1, .model = .{ .id = 1, .limits = .{ .input = 128000 }, .fixed = 1, .binding = m.bindingIdentity(), .count = count }, .summary_reserve = 10, .summarize = summary };
    }
};

test "application prompt returns committed receipts and routes steering, fork and restore" {
    const t = std.testing;
    var h: Harness = .{};
    const id = core.ThreadId.fromU128(12);
    var journal = Journal.init(id);
    defer journal.deinit(t.allocator);
    const opts: Options = .{ .model = .{}, .provider = .{ .context = &h, .plan = Harness.plan, .submit = Harness.submit }, .dispatch = Harness.dispatch, .store = &journal };
    {
        var app = try Thread.init(t.allocator, id, opts);
        defer app.deinit();
        try t.expectError(error.NoCompressibleSteps, app.compact(0));
        const input: core.Input = .{ .id = core.InputId.fromU64(1), .text = "first" };
        const r = try app.prompt(1, input);
        try t.expectEqual(r, try app.prompt(1, input));
        try t.expectEqual(1, h.sent);
        const steer = try app.prompt(2, .{ .id = core.InputId.fromU64(2), .text = "second" });
        try t.expectEqual(r.turn, steer.turn);
        try app.resolve(3, .{ .model_response = .{ .ticket = h.ticket.?, .value = .{ .text = "a" } } });
        try t.expectEqual(2, h.sent);
        try app.resolve(4, .{ .model_response = .{ .ticket = h.ticket.?, .value = .{ .text = "b" } } });
        try t.expectEqual(core.Status.idle, app.status());
        var child = try app.fork(core.ThreadId.fromU128(13), null);
        defer child.deinit();
        try t.expectEqual(core.Status.idle, child.status());
        try app.configure(5, .{ .model = .{ .name = "other" } });
    }
    var resumed = try Thread.restore(t.allocator, opts, 6);
    defer resumed.deinit();
    const r = try resumed.prompt(7, .{ .id = core.InputId.fromU64(3), .text = "next" });
    try t.expectEqual(3, r.turn.toU64());
    try resumed.cancel(8, r.turn);
    try t.expectEqual(core.Status.idle, resumed.status());
}
