//! Synchronous reference driver. Every effect is consumed before the next step.
//! Child invocations are copied and queued so revocation can stop unstarted work.
const std = @import("std");
const kernel = @import("../thread.zig");
const storage = @import("../storage.zig");
const tools = @import("../tools.zig");
const discovery = @import("../env/discovery.zig");
const ids = @import("../ids.zig");
const provider = @import("../model/provider.zig");
const Event = @import("../event.zig").Event;
const A = std.mem.Allocator;
const Text = []const u8;
const Io = std.Io;
const Arena = std.heap.ArenaAllocator;
const Input = kernel.Input;
const Output = kernel.Output;

pub fn now(io: Io) u64 {
    return @intCast(@max(0, Io.Clock.real.now(io).toMilliseconds()));
}

const Job = struct {
    arena: Arena,
    action: union(enum) { tool: tools.Invocation, discover: discovery.Request },
    cancelled: bool = false,

    fn init(gpa: A, effect: @import("../effect.zig").Effect) !Job {
        var arena = Arena.init(gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        switch (effect) {
            .tool => |call| {
                const owned = tools.Invocation{ .name = try a.dupe(u8, call.name), .ticket = call.ticket, .arguments = try tools.cloneJson(a, call.arguments) };
                return .{ .arena = arena, .action = .{ .tool = owned } };
            },
            .discover => |q| {
                var owned = q;
                owned.binding = try a.dupe(u8, q.binding);
                if (q.query == .paths) owned.query = .{ .paths = try copyPaths(a, q.query.paths) };
                owned.retained_paths = try copyPaths(a, q.retained_paths);
                return .{ .arena = arena, .action = .{ .discover = owned } };
            },
            else => unreachable,
        }
    }
    fn copyPaths(a: A, items: []const Text) ![]const Text {
        const paths = try a.alloc(Text, items.len);
        for (paths, items) |*dest, item| dest.* = try a.dupe(u8, item);
        return paths;
    }
};

pub const Observer = struct {
    context: *anyopaque,
    event: *const fn (*anyopaque, Event) anyerror!void,
};

pub const External = struct {
    context: *anyopaque,
    call: *const fn (*anyopaque, Io, A, tools.Invocation, u64) anyerror!tools.ToolResult,
};

pub const Driver = struct {
    gpa: A,
    io: Io,
    model: provider.Provider,
    store: storage.Store,
    observer: ?Observer = null,
    external: ?External = null,
    disk: ?*@import("store.zig").DiskStore = null,
    last_failure: ?@import("../model.zig").ModelError = null,

    request_timeout_ms: u32 = 120000,

    fn timeout(io: Io, ms: u32) void {
        io.sleep(.fromMilliseconds(ms), .awake) catch {};
    }
    fn generate(self: *Driver, a: A, request: @import("../model/stream.zig").Request) !@import("../model/stream.zig").Finished {
        const Outcome = union(enum) { result: anyerror!@import("../model/stream.zig").Finished, deadline: void };
        var buffer: [2]Outcome = undefined;
        var select = Io.Select(Outcome).init(self.io, &buffer);
        defer select.cancelDiscard();
        try select.concurrent(.deadline, timeout, .{ self.io, self.request_timeout_ms });
        try select.concurrent(.result, provider.Provider.generate, .{ self.model, a, request, null });
        return switch (try select.await()) {
            .result => |reply| reply,
            .deadline => .{ .status = .failed, .failure = .{ .kind = .timeout, .message = "Model request timed out." } },
        };
    }

    fn storageInput(self: *Driver, a: A, e: @import("../effect.zig").Effect) !Input {
        if (e == .load) return .{ .loaded = try self.store.load(a, e.load) };
        const c = e.commit;
        return .{ .committed = self.store.commit(a, c) catch |err| switch (err) {
            error.OutcomeUnknown => return .{ .commit_failed = .{ .ticket = c.ticket, .kind = .unknown } },
            else => return err,
        } };
    }

    fn steer(self: *Driver, th: *kernel.Thread, p: kernel.Prompt) !void {
        var arena = Arena.init(self.gpa);
        defer arena.deinit();
        var out = try th.step(.{ .prompt = p });
        while (out.len == 1 and out[0] == .effect) {
            const e = out[0].effect;
            if (e != .load and e != .commit) return error.UnexpectedEffect;
            out = try th.step(try self.storageInput(arena.allocator(), e));
        }
        for (out) |item| if (item == .event and item.event == .input_accepted) return;
        return error.InputRejected;
    }

    fn execute(self: *Driver, th: *kernel.Thread, a: A, job: Job) !Input {
        const env = th.env;
        if (job.action == .discover) return .{ .discovered = try discovery.discover(env orelse return error.MissingEnvironment, self.io, a, job.action.discover, now(self.io)) };
        const call = job.action.tool;
        if (job.cancelled) return .{ .tool_result = .{ .ticket = call.ticket, .status = .cancelled, .timestamp = now(self.io), .output = &.{} } };
        var result = if (th.catalog.find(call.name) != null)
            try tools.execute(env orelse return error.MissingEnvironment, self.io, a, call, now(self.io))
        else if (self.external) |ext|
            try ext.call(ext.context, self.io, a, call, now(self.io))
        else
            return error.Unavailable;
        if (result.image_bytes) |bytes| {
            if (self.disk) |d| try d.saveImage(a, bytes);
        }
        result.timestamp = now(self.io);
        return .{ .tool_result = result };
    }

    pub fn drive(self: *Driver, th: *kernel.Thread, initial: []const Output, additional: ?kernel.Prompt) !void {
        var jobs: std.ArrayList(Job) = .empty;
        defer {
            for (jobs.items) |*j| j.arena.deinit();
            jobs.deinit(self.gpa);
        }
        try jobs.ensureTotalCapacity(self.gpa, 16);
        var out = initial;
        var extra = additional;
        var compact_failure = false;
        self.last_failure = null;
        while (true) {
            var scratch = Arena.init(self.gpa);
            defer scratch.deinit();
            const a = scratch.allocator();
            var next: ?Input = null;
            for (out) |item| switch (item) {
                .event => |ev| {
                    if (self.observer) |obs| try obs.event(obs.context, ev);
                    switch (ev) {
                        .input_rejected => |failure| return switch (failure.kind) {
                            .discovery => error.DiscoveryFailed,
                            .input_too_large => error.InputTooLarge,
                            else => error.InputRejected,
                        },
                        .compaction_end => |status| compact_failure = status != .completed,
                        .turn_end => |end| switch (end.status) {
                            .completed => {},
                            .cancelled => return error.TurnCancelled,
                            .failed => return error.TurnFailed,
                        },
                        else => {},
                    }
                },
                .effect => |e| switch (e) {
                    .commit, .load => {
                        if (next != null) return error.UnexpectedEffect;
                        next = try self.storageInput(a, e);
                    },
                    .tool, .discover => {
                        if (jobs.items.len >= 16) return error.QueueFull;
                        jobs.appendAssumeCapacity(try Job.init(self.gpa, e));
                    },
                    .cancel => |ticket| {
                        var i: usize = 0;
                        while (i < jobs.items.len) : (i += 1) {
                            const job = &jobs.items[i];
                            switch (job.action) {
                                .tool => |t| if (std.meta.eql(ticket, t.ticket)) {
                                    job.cancelled = true;
                                },
                                .discover => |q| if (std.meta.eql(ticket, q.ticket)) {
                                    job.arena.deinit();
                                    _ = jobs.orderedRemove(i);
                                    break;
                                },
                            }
                        }
                    },
                    .model => |req| {
                        if (next != null) return error.UnexpectedEffect;
                        const reply = try self.generate(a, req);
                        self.last_failure = if (reply.failure) |failure| .{ .kind = failure.kind, .message = @tagName(failure.kind), .status = failure.status } else null;
                        next = .{ .model_event = .{ .timestamp = now(self.io), .ticket = req.ticket, .data = .{ .finished = reply } } };
                    },
                    .timer => |timer| {
                        if (next != null) return error.UnexpectedEffect;
                        const remaining = timer.due_ms -| now(self.io);
                        if (remaining > 0) try self.io.sleep(.fromMilliseconds(@intCast(remaining)), .awake);
                        next = .{ .wake = .{ .timestamp = @max(timer.due_ms, now(self.io)), .ticket = timer.ticket } };
                    },
                    .hook => return error.HookUnsupported,
                },
            };
            if (th.pending == null and th.currentTurn() != null and extra != null) {
                try self.steer(th, extra.?);
                extra = null;
            }
            if (next) |input| out = try th.step(input) else if (jobs.items.len > 0) {
                var job = jobs.orderedRemove(0);
                defer job.arena.deinit();
                out = try th.step(try self.execute(th, a, job));
            } else if (extra) |p| {
                extra = null;
                out = try th.step(.{ .prompt = p });
            } else {
                if (th.status() != .idle) return error.MissingAction;
                if (compact_failure and th.history().len > 0 and th.history()[th.history().len - 1].data == .usage) return error.CompactionFailed;
                return;
            }
        }
    }
};
