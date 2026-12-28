//! One serial driver per Thread. Inputs are borrowed only for the call.
//! Output slices and nested payloads are valid until the next step or deinit.
const std = @import("std");
const ids = @import("ids.zig");
const msg = @import("message.zig");
const model = @import("model.zig");
const stream = @import("model/stream.zig");
const dispatch = @import("thread/dispatch.zig");
const tools = @import("tools.zig");
const changes = @import("thread/commit.zig");
const storage = @import("storage.zig");
const event = @import("event.zig");
const Effect = @import("effect.zig").Effect;
const Allocator = std.mem.Allocator;
const Arena = std.heap.ArenaAllocator;
const Entry = storage.Entry;
const Ticket = ids.Ticket;
const default_system = "You are Octoii, a coding agent. Help users understand, change, and verify code.";
const max_steering = 128;
const max_key_bytes = 1024;
const max_steering_bytes = 4 * 1024 * 1024;
const wire = @import("message/wire.zig");

pub const Options = struct {
    id: ids.ThreadId,
    model: model.ModelRef,
    instructions: []const u8 = default_system,
    source: ?[]const u8 = null,
    model_options: model.ModelOptions = .{},
    retry_policy: model.RetryPolicy = .{},
    durable: bool = false,
    env: ?@import("env.zig").ExecutionEnv = null,
    hooks: tools.Hooks = .{},
};

const input_data = @import("thread/prompt.zig");
pub const Prompt = input_data.Prompt;

pub const Input = union(enum) {
    wake: struct { ticket: Ticket, timestamp: u64 },
    loaded: storage.Loaded,
    committed: storage.Receipt,
    commit_failed: storage.Failure,
    prompt: Prompt,
    model_event: stream.ModelEvent,
    tool_result: tools.ToolResult,
    tool_progress: tools.Progress,
    hook_resolved: tools.HookResolution,
    transformed: tools.Transformed,
    cancel: struct { turn: ids.EntryId, timestamp: u64 },
};
pub const Output = union(enum) { event: event.Event, effect: Effect };
pub const ThreadStatus = enum { idle, running, waiting };

const Active = struct {
    turn: ids.EntryId,
    ticket: Ticket,
    retry_at: ?u64 = null,
    options: model.ModelOptions,
    policy: model.RetryPolicy,
    tool: ?tools.Frame = null,
    assistant: ?ids.EntryId = null,
    response: stream.Stream = .{},
};

pub const Thread = struct {
    gpa: Allocator,
    id: ids.ThreadId,
    model: model.ModelRef,
    instructions: []const u8,
    source: ?[]const u8,
    model_options: model.ModelOptions,
    retry_policy: model.RetryPolicy,
    durable: bool,
    hooks: tools.Hooks,
    catalog: tools.Catalog,
    env: ?@import("env.zig").ExecutionEnv,
    pending: ?changes.Pending = null,
    loading: ?u64 = null,
    usage: model.UsageTotals = .{},
    history_bytes: usize = 0,
    sequence: ids.IdSequence = .{},
    position: storage.Position = .{},
    active: ?Active = null,
    owners: std.ArrayList(Arena) = .empty,
    entries: std.ArrayList(Entry) = .empty,
    steering: std.ArrayList(Entry) = .empty,
    steering_bytes: usize = 0,
    context: std.ArrayList(msg.Message) = .empty,
    progress: std.ArrayList(u8) = .empty,
    outputs: [8]Output = undefined,

    pub fn init(gpa: Allocator, options: Options) !Thread {
        _ = try ids.ThreadId.parse(&options.id.hex());
        if (options.instructions.len > 1024 * 1024 or !std.unicode.utf8ValidateSlice(options.instructions))
            return error.InvalidInstructions;
        _ = wire.encodedSize(msg.Message{ .system = .{ .content = options.instructions } }) catch return error.InvalidInstructions;
        if (options.model_options.max_output_tokens == 0) return error.InvalidLimits;
        if (options.source) |source| if (source.len == 0 or source.len > 256 or !std.unicode.utf8ValidateSlice(source)) return error.InvalidProviderBinding;
        const m = options.model;
        if (m.provider.len == 0 or m.id.len == 0 or m.provider.len > 1024 or m.id.len > 4096 or
            std.mem.findScalar(u8, m.provider, '/') != null or !std.unicode.utf8ValidateSlice(m.provider) or
            !std.unicode.utf8ValidateSlice(m.id)) return error.InvalidModelRef;
        var arena = Arena.init(gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        var self: Thread = .{
            .gpa = gpa,
            .source = if (options.source) |v| try a.dupe(u8, v) else null,
            .model_options = options.model_options,
            .retry_policy = options.retry_policy,
            .durable = options.durable,
            .env = if (options.env) |e| try e.clone(a) else null,
            .catalog = if (options.env) |e| try tools.Catalog.init(a, e, options.hooks) else .{},
            .hooks = options.hooks,
            .id = options.id,
            .model = .{ .provider = try a.dupe(u8, m.provider), .id = try a.dupe(u8, m.id) },
            .instructions = try a.dupe(u8, options.instructions),
        };
        try self.owners.append(gpa, arena);
        return self;
    }

    pub fn deinit(self: *Thread) void {
        if (self.pending) |*pending| pending.deinit();
        if (self.active) |*active| active.response.deinit(self.gpa);
        for (self.owners.items) |*owner| owner.deinit();
        self.owners.deinit(self.gpa);
        self.entries.deinit(self.gpa);
        self.progress.deinit(self.gpa);
        self.steering.deinit(self.gpa);
        self.context.deinit(self.gpa);
        self.* = undefined;
    }

    pub fn status(self: *const Thread) ThreadStatus {
        if (self.pending != null or self.loading != null) return .waiting;
        if (self.active) |active| if (active.tool) |f| if (f.stage != .running) return .waiting;
        return if (self.active != null) .running else .idle;
    }

    pub fn currentTurn(self: *const Thread) ?ids.EntryId {
        return if (self.active) |a| a.turn else null;
    }

    pub fn history(self: *const Thread) []const Entry {
        return self.entries.items;
    }

    /// Begin a restore on a fresh durable instance. The driver must hold the
    /// writer lease before reading state or processing any returned action.
    pub fn restore(self: *Thread, timestamp: u64) ![]const Output {
        if (!self.durable or self.position.revision != 0 or self.loading != null or self.pending != null) return error.Busy;
        self.loading = timestamp;
        self.outputs[0] = .{ .effect = .{ .load = .{ .id = self.id, .ticket = restore_ticket } } };
        return self.outputs[0..1];
    }

    const restore_ticket: Ticket = .{ .id = @fromBackingInt(1) };

    fn restoreInput(self: *Thread, input: Input) ![]const Output {
        const timestamp = self.loading.?;
        if (input != .loaded) return error.Busy;
        const loaded = input.loaded;
        if (!std.meta.eql(loaded.ticket, restore_ticket) or loaded.result != .snapshot) return &.{};
        var fresh = try Thread.init(self.gpa, .{
            .id = self.id,
            .model = self.model,
            .instructions = self.instructions,
            .durable = true,
            .source = self.source,
            .model_options = self.model_options,
            .retry_policy = self.retry_policy,
            .env = self.env,
            .hooks = self.hooks,
        });
        errdefer fresh.deinit();
        const active = try @import("thread/recovery.zig").load(&fresh, loaded.result.snapshot);
        if (active) |ex| {
            fresh.active = .{ .turn = ex.turn, .ticket = ex.ticket, .retry_at = ex.retry_at, .policy = ex.retry_policy, .options = ex.options };
            fresh.loading = timestamp;
            if (ex.tool) |f| {
                fresh.active.?.tool = f;
                const bound = ex.binding != null and fresh.catalog.binding != null and std.mem.eql(u8, ex.binding.?, fresh.catalog.binding.?);
                _ = try fresh.toolStep(timestamp, .{ .recover = bound });
            } else if (!ex.cancelling and ex.retry_at != null) {
                fresh.outputs[0] = .{ .effect = .{ .timer = .{ .ticket = ex.ticket, .due_ms = ex.retry_at.? } } };
            } else if (ex.cancelling or ex.ticket.attempt > ex.retry_policy.max_retries) {
                _ = try fresh.finish(timestamp, if (ex.cancelling) .cancelled else .failed, null, null);
            } else {
                var arena = Arena.init(self.gpa);
                errdefer arena.deinit();
                _ = try fresh.submit(&arena, fresh.sequence, .{
                    .timestamp = timestamp,
                    .next = try ex.ticket.retry(),
                    .resuming = true,
                });
            }
            fresh.loading = null;
        }
        self.deinit();
        self.* = fresh;
        return self.outputs[0..@intFromBool(active != null)];
    }

    pub fn step(self: *Thread, input: Input) ![]const Output {
        if (self.pending != null) return self.storageInput(input);
        if (self.loading != null) return self.restoreInput(input);
        const frame = if (self.active) |active| active.tool else null;
        switch (input) {
            .wake => |wake| {
                const active = self.active orelse return &.{};
                const due = active.retry_at orelse return &.{};
                if (!std.meta.eql(wake.ticket, active.ticket) or wake.timestamp < due) return &.{};
                var arena = Arena.init(self.gpa);
                errdefer arena.deinit();
                return self.submit(&arena, self.sequence, .{ .timestamp = wake.timestamp, .next = active.ticket, .resuming = true });
            },
            .tool_progress => |r| {
                const f = frame orelse return &.{};
                if (f.stage != .running or f.cancelling or !std.meta.eql(f.ticket, r.ticket) or r.output.len > 50 * 1024 or !std.unicode.utf8ValidateSlice(r.output)) return &.{};
                try self.progress.ensureTotalCapacity(self.gpa, r.output.len);
                self.progress.clearRetainingCapacity();
                self.progress.appendSliceAssumeCapacity(r.output);
                return self.one(.{ .tool_update = .{ .ticket = r.ticket, .output = self.progress.items } });
            },
            .tool_result => |r| {
                const f = frame orelse return &.{};
                if (f.stage != .running or !std.meta.eql(f.ticket, r.ticket)) return &.{};
                return self.toolStep(r.timestamp, .{ .result = r });
            },
            .hook_resolved => |r| {
                const f = frame orelse return &.{};
                if (f.stage != .before or !std.meta.eql(f.ticket, r.ticket)) return &.{};
                return self.toolStep(r.timestamp, .{ .before = r.action });
            },
            .transformed => |r| {
                const f = frame orelse return &.{};
                if (f.stage != .after or !std.meta.eql(f.ticket, r.ticket)) return &.{};
                return self.toolStep(r.timestamp, .{ .after = r.patch });
            },
            .loaded, .committed, .commit_failed => return &.{},
            .prompt => |p| return self.prompt(p),
            .cancel => |target| {
                const active = self.active orelse return &.{};
                if (target.turn != active.turn) return &.{};
                if (frame) |f| {
                    if (f.cancelling) return &.{};
                    return self.toolStep(target.timestamp, .cancel);
                }
                return self.finish(target.timestamp, .cancelled, null, null);
            },
            .model_event => |e| {
                if (frame != null) return &.{};
                const active = self.active orelse return &.{};
                if (active.retry_at != null or !std.meta.eql(e.ticket, active.ticket)) return &.{};
                return self.receive(e) catch |err| switch (err) {
                    error.InvalidStream => self.failStream(e),
                    error.InvalidMessage, error.MessageTooLarge => self.finish(e.timestamp, .failed, null, null),
                    else => return err,
                };
            },
        }
    }

    fn toolStep(self: *Thread, timestamp: u64, action: dispatch.Action) ![]const Output {
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        var seq = self.sequence;
        const change = try dispatch.prepare(self, arena.allocator(), &seq, timestamp, action);
        return self.submit(&arena, seq, change);
    }

    fn failStream(self: *Thread, e: stream.ModelEvent) ![]const Output {
        const usage = if (e.data == .finished) e.data.finished.usage else null;
        return self.finish(e.timestamp, .failed, null, usage) catch |err| switch (err) {
            error.InvalidMessage => self.finish(e.timestamp, .failed, null, null),
            else => return err,
        };
    }

    fn one(self: *Thread, value: event.Event) []const Output {
        self.outputs[0] = .{ .event = value };
        return self.outputs[0..1];
    }

    fn reject(self: *Thread, failure: event.InputError) []const Output {
        return self.one(.{ .input_rejected = failure });
    }

    fn duplicate(self: *Thread, p: Prompt, key: ids.RequestId) ?[]const Output {
        for ([_][]const Entry{ self.steering.items, self.entries.items }) |list| {
            for (list) |entry| {
                const existing = entry.request_id orelse continue;
                if (!std.mem.eql(u8, existing, key)) continue;
                if (!input_data.sameContent(p.content, entry.data.message.user.content))
                    return self.reject(.{ .kind = .request_conflict, .message = "Request ID already belongs to different input." });
                return self.one(.{ .input_accepted = .{ .entry = entry.id, .turn = entry.turn.? } });
            }
        }
        return null;
    }

    fn prompt(self: *Thread, p: Prompt) ![]const Output {
        if (self.active) |active| if (active.tool) |f| if (f.cancelling) return self.reject(.{ .kind = .cancelling, .message = "Turn is being cancelled." });
        const invalid: event.InputError = .{ .kind = .invalid_input, .message = "Invalid prompt." };
        const large: event.InputError = .{ .kind = .input_too_large, .message = "Prompt exceeds the input limit." };
        if (p.content.len == 0) return self.reject(invalid);
        if (p.content.len > 1024) return self.reject(large);
        if (p.request_id) |key| {
            if (key.len > max_key_bytes) return self.reject(large);
            if (key.len == 0 or !std.unicode.utf8ValidateSlice(key)) return self.reject(invalid);
            if (self.duplicate(p, key)) |output| return output;
        }
        if (self.steering.items.len >= max_steering) return self.reject(large);
        // Until compaction can load bounded windows, reserve enough space to
        // settle an accepted turn even with all queued guidance and a reply.
        if (self.durable and (self.history_bytes > storage.codec.max_history - storage.codec.max_segment or
            self.entries.items.len > storage.codec.max_rows - max_steering - 4)) return self.reject(large);

        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        const owned = input_data.copyContent(a, p.content) catch |err| switch (err) {
            error.InvalidInput, error.InputTooLarge => {
                arena.deinit();
                return self.reject(if (err == error.InvalidInput) invalid else large);
            },
            else => return err,
        };
        var seq = self.sequence;
        const id = try seq.take(ids.EntryId);
        const turn = self.currentTurn() orelse id;
        const user: Entry = .{
            .id = id,
            .timestamp = p.timestamp,
            .turn = turn,
            .request_id = if (p.request_id) |key| try a.dupe(u8, key) else null,
            .data = .{ .message = .{ .user = .{ .content = owned } } },
        };
        const size = wire.encodedSize(user.data.message) catch |err| {
            arena.deinit();
            return self.reject(if (err == error.MessageTooLarge) large else invalid);
        };

        if (self.active != null) {
            if (size > max_steering_bytes - self.steering_bytes) {
                arena.deinit();
                return self.reject(large);
            }
            try self.steering.ensureUnusedCapacity(self.gpa, 1);
            return self.submit(&arena, seq, .{ .timestamp = p.timestamp, .steer = user, .steer_size = size });
        }

        var entries: [2]Entry = undefined;
        entries[0] = user;
        const first = self.entries.items.len == 0;
        if (first) entries[1] = .{
            .id = try seq.take(ids.EntryId),
            .timestamp = p.timestamp,
            .turn = null,
            .data = .{ .message = .{ .system = .{ .content = self.instructions, .tools_added = self.catalog.definitions } } },
        };
        const ticket: Ticket = .{ .id = try seq.take(ids.CallId) };
        return self.submit(&arena, seq, .{
            .timestamp = p.timestamp,
            .entries = entries[0..if (first) @as(usize, 2) else 1],
            .items = &.{user.data.message},
            .next = ticket,
        });
    }

    /// Prepare capacity and candidate bytes before exposing any dependent event.
    fn submit(self: *Thread, owner: *Arena, sequence: ids.IdSequence, change: changes.Change) ![]const Output {
        try self.entries.ensureUnusedCapacity(self.gpa, change.entries.len);
        try self.context.ensureUnusedCapacity(self.gpa, change.items.len);
        try self.owners.ensureUnusedCapacity(self.gpa, 1);
        var seq = sequence;
        var base = self.position;
        var scratch = Arena.init(self.gpa);
        defer if (!self.durable) scratch.deinit();
        errdefer if (self.durable) scratch.deinit();
        const a = scratch.allocator();
        var intent: ?storage.Commit = null;
        if (change.cancel != null) {
            base = try base.advance(&.{});
            if (self.durable) {
                const ticket = Ticket{ .id = try seq.take(ids.CallId) };
                var execution = self.activeSnapshot();
                execution.cancelling = true;
                intent = try changes.encode(a, self.position, .{
                    .id = self.id,
                    .position = base,
                    .next_id = seq.next,
                    .updated_at = change.timestamp,
                    .usage = self.usage,
                    .execution = execution,
                }, ticket, &.{});
            }
        }
        var state: storage.State = .{
            .id = self.id,
            .position = try base.advance(change.entries),
            .updated_at = change.timestamp,
            .next_id = seq.next,
            .usage = try changes.accumulate(self.usage, change.entries),
            .execution = null,
        };
        if (!self.durable) {
            const start = self.apply(owner.*, state, change);
            if (change.cancel) |ticket| {
                std.mem.copyBackwards(Output, self.outputs[2..][0..start.len], start);
                self.outputs[0] = .{ .event = .{ .committed = .{ .position = base, .entries = &.{} } } };
                self.outputs[1] = .{ .effect = .{ .cancel = ticket } };
                return self.outputs[0 .. start.len + 2];
            }
            return start;
        }

        const store_ticket: Ticket = .{ .id = try seq.take(ids.CallId) };
        state.next_id = seq.next;
        if (change.steer) |user| {
            var execution = self.activeSnapshot();
            const pending = try a.alloc(Entry, self.steering.items.len + 1);
            @memcpy(pending[0..self.steering.items.len], self.steering.items);
            pending[pending.len - 1] = user;
            execution.steering = pending;
            state.execution = execution;
        } else if (change.tool) |f| {
            var ex = self.activeSnapshot();
            if (change.entries.len != 0) ex.cutoff = change.entries[change.entries.len - 1].id;
            ex.tool = f;
            ex.cancelling = f.cancelling;
            state.execution = ex;
        } else if (change.next) |ticket| {
            const cutoff = if (change.resuming) self.requestCutoff() else change.entries[change.entries.len - 1].id;
            state.execution = .{
                .ticket = ticket,
                .turn = self.currentTurn() orelse change.entries[0].id,
                .binding = self.catalog.binding,
                .cutoff = cutoff,
                .retry_policy = if (change.resuming) self.active.?.policy else self.retry_policy,
                .options = if (change.resuming) self.active.?.options else self.model_options,
                .source = self.source,
                .retry_at = change.retry_at,
                .model = self.model,
                .steering = if (change.resuming) self.steering.items else &.{},
            };
        }

        var saved = change;
        saved.entries = try a.dupe(Entry, change.entries);
        saved.items = try a.dupe(msg.Message, change.items);
        saved.notices = try a.dupe(event.Event, change.notices);
        const candidate = try changes.encode(a, base, state, store_ticket, change.entries);
        if (candidate.history.len > storage.codec.max_history - self.history_bytes or
            change.entries.len > storage.codec.max_rows - self.entries.items.len) return error.HistoryLimit;
        self.pending = .{ .payload = owner.*, .scratch = scratch, .change = saved, .state = state, .commit = candidate, .intent = intent };
        return self.sendCommit();
    }

    fn requestCutoff(self: *const Thread) ids.EntryId {
        var i = self.entries.items.len;
        while (i > 0) {
            i -= 1;
            if (self.entries.items[i].data == .message) return self.entries.items[i].id;
        }
        unreachable;
    }

    fn activeSnapshot(self: *const Thread) storage.Execution {
        const active = self.active.?;
        return .{ .ticket = active.ticket, .turn = active.turn, .model = self.model, .binding = self.catalog.binding, .tool = active.tool, .cutoff = self.requestCutoff(), .source = self.source, .options = active.options, .retry_policy = active.policy, .retry_at = active.retry_at, .steering = self.steering.items };
    }

    fn retryCommit(self: *Thread) ![]const Output {
        const pending = &self.pending.?;
        const c = if (pending.intent) |*intent| intent else &pending.commit;
        c.ticket = try c.ticket.retry();
        pending.verifying = false;
        return self.sendCommit();
    }

    fn sendCommit(self: *Thread) []const Output {
        self.outputs[0] = .{ .effect = .{ .commit = self.pending.?.current() } };
        return self.outputs[0..1];
    }

    fn confirm(self: *Thread, receipt: storage.Receipt) []const Output {
        const pending = &self.pending.?;
        const candidate = pending.current();
        if (!std.meta.eql(candidate.receipt(), receipt)) return &.{};
        pending.verifying = false;
        if (pending.intent != null) {
            self.position = candidate.position;
            pending.intent = null;
            self.outputs[0] = .{ .event = .{ .committed = .{ .position = candidate.position, .entries = &.{} } } };
            self.outputs[1] = .{ .effect = .{ .cancel = pending.change.cancel.? } };
            self.outputs[2] = .{ .effect = .{ .commit = pending.commit } };
            return self.outputs[0..3];
        }
        const result = self.apply(pending.payload, pending.state, pending.change);
        pending.scratch.deinit();
        self.pending = null;
        return result;
    }

    fn storageInput(self: *Thread, input: Input) ![]const Output {
        const pending = &self.pending.?;
        const candidate = pending.current();
        switch (input) {
            .committed => |receipt| return if (pending.verifying) &.{} else self.confirm(receipt),
            .commit_failed => |failure| {
                if (pending.verifying or !std.meta.eql(failure.ticket, candidate.ticket)) return &.{};
                if (failure.kind == .unpublished) {
                    if (failure.retry) return self.retryCommit();
                    if (self.active != null and pending.change.steer == null) return error.StorageUnavailable;
                    // A delayed acknowledgement must never match a new prompt.
                    self.sequence.next = pending.state.next_id;
                    pending.deinit();
                    self.pending = null;
                    return self.reject(.{ .kind = .storage, .message = "Prompt was not published." });
                }
                pending.verifying = true;
                self.outputs[0] = .{ .effect = .{ .load = .{ .ticket = candidate.ticket, .id = self.id, .verify = candidate } } };
                return self.outputs[0..1];
            },
            .loaded => |loaded| {
                if (!pending.verifying or !std.meta.eql(loaded.ticket, candidate.ticket)) return &.{};
                switch (loaded.result) {
                    .verified => |receipt| return self.confirm(receipt),
                    .unpublished => return self.retryCommit(),
                    .snapshot => return &.{},
                }
            },
            else => return error.Busy,
        }
    }

    fn apply(self: *Thread, payload: Arena, state: storage.State, change: changes.Change) []const Output {
        self.owners.appendAssumeCapacity(payload);
        const start = self.entries.items.len;
        self.entries.appendSliceAssumeCapacity(change.entries);
        self.context.appendSliceAssumeCapacity(change.items);
        self.sequence.next = state.next_id;
        self.usage = state.usage;
        if (self.durable) {
            const prior = if (self.position.segment == state.position.segment) self.position.offset else 0;
            self.history_bytes += @intCast(state.position.offset - prior);
        }
        self.position = state.position;
        var i: usize = 0;
        for (change.notices) |notice| {
            self.outputs[i] = .{ .event = notice };
            i += 1;
        }
        self.outputs[i] = .{ .event = .{ .committed = .{ .position = state.position, .entries = self.entries.items[start..] } } };
        i += 1;
        if (change.steer) |user| {
            self.steering.appendAssumeCapacity(user);
            self.steering_bytes += change.steer_size;
            self.outputs[i] = .{ .event = .{ .input_accepted = .{ .entry = user.id, .turn = user.turn.? } } };
            return self.outputs[0 .. i + 1];
        }
        if (change.tool) |f| {
            self.active.?.response.deinit(self.gpa);
            self.active.?.tool = f;
            if (f.cancelling) {
                self.outputs[i] = .{ .effect = .{ .cancel = f.ticket } };
            } else if (f.stage == .running) {
                self.outputs[i] = .{ .event = .{ .tool_start = f.ticket } };
                i += 1;
                self.outputs[i] = .{ .effect = .{ .tool = f.invocation() } };
            } else self.outputs[i] = .{ .effect = .{ .hook = .{ .call = f.invocation(), .result = f.result, .structured_output = f.structured_output } } };
            return self.outputs[0 .. i + 1];
        }
        const turn = self.currentTurn() orelse change.entries[0].id;
        const policy = if (change.resuming) self.active.?.policy else self.retry_policy;
        const options = if (change.resuming) self.active.?.options else self.model_options;
        if (self.active) |*active| {
            active.response.deinit(self.gpa);
            self.active = null;
            if (!change.resuming) {
                self.steering.clearRetainingCapacity();
                self.steering_bytes = 0;
            }
        } else {
            self.outputs[i] = .{ .event = .{ .input_accepted = .{ .entry = turn, .turn = turn } } };
            self.outputs[i + 1] = .{ .event = .{ .turn_start = turn } };
            i += 2;
        }
        if (change.next) |ticket| self.active = .{ .turn = turn, .ticket = ticket, .retry_at = change.retry_at, .policy = policy, .options = options };
        if (change.retry_at) |due| {
            const next = change.next.?;
            self.outputs[i] = .{ .event = .{ .retry_start = .{ .ticket = next, .due_ms = due } } };
            self.outputs[i + 1] = .{ .effect = .{ .timer = .{ .ticket = next, .due_ms = due } } };
            return self.outputs[0 .. i + 2];
        }
        if (change.next) |ticket| return self.request(ticket, i);
        self.outputs[i] = .{ .event = .{ .turn_end = change.end.? } };
        return self.outputs[0 .. i + 1];
    }

    fn request(self: *Thread, ticket: Ticket, index: usize) []const Output {
        self.outputs[index] = .{ .event = .{ .step_start = ticket } };
        self.outputs[index + 1] = .{ .effect = .{ .model = .{
            .ticket = ticket,
            .model = self.model,
            .instructions = self.instructions,
            .items = self.context.items,
            .tools = self.catalog.definitions,
            .cutoff = self.requestCutoff(),
            .source = self.source,
            .options = self.active.?.options,
        } } };
        return self.outputs[0 .. index + 2];
    }

    fn receive(self: *Thread, e: stream.ModelEvent) ![]const Output {
        const active = &self.active.?;
        switch (e.data) {
            .began => |begin| {
                var seq = self.sequence;
                const id = active.assistant orelse try seq.take(ids.EntryId);
                try active.response.begin(self.gpa, begin);
                if (active.assistant != null) return &.{};
                self.sequence = seq;
                active.assistant = id;
                return self.one(.{ .message_start = .{ .id = id, .ticket = e.ticket, .role = .assistant } });
            },
            inline .delta, .ended => |data| {
                const bytes = try active.response.append(self.gpa, data.index, data.part, if (e.data == .delta) e.data.delta.text else e.data.ended.snapshot, e.data == .ended);
                if (bytes.len == 0) return &.{};
                return self.one(.{ .message_update = .{
                    .id = active.assistant.?,
                    .ticket = e.ticket,
                    .delta = .{ .index = data.index, .part = data.part, .text = bytes },
                } });
            },
            .finished => |response| {
                if (response.failure) |failure| {
                    if (active.policy.delay(active.ticket.attempt, failure)) |delay| {
                        var arena = Arena.init(self.gpa);
                        errdefer arena.deinit();
                        var seq = self.sequence;
                        var row: [1]Entry = undefined;
                        if (response.usage) |u| row[0] = .{
                            .id = try seq.take(ids.EntryId),
                            .turn = active.turn,
                            .timestamp = e.timestamp,
                            .data = .{ .usage = .{ .ticket = active.ticket, .model = self.model, .usage = u } },
                        };
                        return self.submit(&arena, seq, .{
                            .entries = if (response.usage != null) &row else &.{},
                            .timestamp = e.timestamp,
                            .resuming = true,
                            .next = try active.ticket.retry(),
                            .retry_at = try std.math.add(u64, e.timestamp, delay),
                            .notices = if (active.ticket.attempt > 1) &.{.{ .retry_end = active.ticket }} else &.{},
                        });
                    }
                }
                return self.finish(e.timestamp, if (response.failure == null and response.status == .completed) .completed else .failed, response, response.usage);
            },
        }
    }

    fn finish(self: *Thread, timestamp: u64, status_: storage.TurnStatus, response: ?stream.Finished, usage: ?model.Usage) ![]const Output {
        const active = &self.active.?;
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        var seq = self.sequence;
        const pending = self.steering.items;
        const more = status_ == .completed and pending.len != 0;
        var rows: std.ArrayList(Entry) = .empty;
        defer rows.deinit(self.gpa);
        var items: std.ArrayList(msg.Message) = .empty;
        defer items.deinit(self.gpa);
        var notifications: [4]event.Event = undefined;
        var before = std.ArrayList(event.Event).initBuffer(&notifications);

        if (active.ticket.attempt > 1) before.appendAssumeCapacity(.{ .retry_end = active.ticket });
        if (status_ == .completed) {
            const id = active.assistant orelse try seq.take(ids.EntryId);
            const content = try active.response.finish(a, response.?.content, &seq, self.catalog.definitions.len != 0);
            var calls: usize = 0;
            for (content) |block| if (block == .tool_call) {
                calls += 1;
            };
            if (calls > 32) return error.InvalidStream;
            const assistant: msg.Message = .{ .assistant = .{
                .model = self.model,
                .content = content,
                .stop_reason = if (calls != 0) .tool_calls else .stop,
                .usage = usage,
            } };
            _ = try wire.encodedSize(assistant);
            if (calls != 0) {
                const change = try dispatch.prepare(self, a, &seq, timestamp, .{ .start = .{ .turn = active.turn, .id = id, .timestamp = timestamp, .data = .{ .message = assistant } } });
                return self.submit(&arena, seq, change);
            }
            if (active.assistant == null) before.appendAssumeCapacity(.{ .message_start = .{
                .id = id,
                .ticket = active.ticket,
                .role = .assistant,
            } });
            before.appendAssumeCapacity(.{ .message_end = .{ .id = id, .ticket = active.ticket, .message = assistant } });
            try rows.append(self.gpa, .{ .id = id, .turn = active.turn, .timestamp = timestamp, .data = .{ .message = assistant } });
            try items.append(self.gpa, assistant);
        } else if (usage) |u| {
            try rows.append(self.gpa, .{
                .id = try seq.take(ids.EntryId),
                .turn = active.turn,
                .timestamp = timestamp,
                .data = .{ .usage = .{ .ticket = active.ticket, .model = self.model, .usage = u } },
            });
        }

        before.appendAssumeCapacity(.{ .step_end = .{ .ticket = active.ticket, .status = status_ } });
        try rows.appendSlice(self.gpa, pending);
        var end: storage.TurnEnd = .{ .turn = active.turn, .status = status_ };
        var next_ticket: ?Ticket = null;
        if (more) {
            for (pending) |p| try items.append(self.gpa, p.data.message);
            next_ticket = .{ .id = try seq.take(ids.CallId) };
        } else {
            if (pending.len != 0) {
                const unprocessed = try a.alloc(ids.EntryId, pending.len);
                for (pending, unprocessed) |p, *id| id.* = p.id;
                end.unprocessed = unprocessed;
            }
            try rows.append(self.gpa, .{ .id = try seq.take(ids.EntryId), .turn = active.turn, .timestamp = timestamp, .data = .{ .turn_end = end } });
        }
        return self.submit(&arena, seq, .{
            .timestamp = timestamp,
            .entries = rows.items,
            .items = items.items,
            .notices = before.items,
            .next = next_ticket,
            .end = if (more) null else end,
            .cancel = if (status_ == .cancelled and self.loading == null) active.ticket else null,
        });
    }
};

test {
    _ = @import("thread/tests.zig");
}
