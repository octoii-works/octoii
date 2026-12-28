//! One serial driver per Thread. Inputs are borrowed only for the call.
//! Output slices and nested payloads are valid until the next step or deinit.
const std = @import("std");
const ids = @import("ids.zig");
const msg = @import("message.zig");
const model = @import("model.zig");
const stream = @import("model/stream.zig");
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
};

const input_data = @import("thread/prompt.zig");
pub const Prompt = input_data.Prompt;

pub const Input = union(enum) {
    prompt: Prompt,
    model_event: stream.ModelEvent,
    cancel: struct { turn: ids.EntryId, timestamp: u64 },
};
pub const Output = union(enum) { event: event.Event, effect: Effect };
pub const ThreadStatus = enum { idle, running, waiting };

const Active = struct {
    turn: ids.EntryId,
    ticket: Ticket,
    assistant: ?ids.EntryId = null,
    response: stream.Stream = .{},
};

pub const Thread = struct {
    gpa: Allocator,
    id: ids.ThreadId,
    model: model.ModelRef,
    instructions: []const u8,
    sequence: ids.IdSequence = .{},
    position: storage.Position = .{},
    active: ?Active = null,
    owners: std.ArrayList(Arena) = .empty,
    entries: std.ArrayList(Entry) = .empty,
    steering: std.ArrayList(Entry) = .empty,
    steering_bytes: usize = 0,
    context: std.ArrayList(msg.Message) = .empty,
    outputs: [8]Output = undefined,

    pub fn init(gpa: Allocator, options: Options) !Thread {
        _ = try ids.ThreadId.parse(&options.id.hex());
        if (options.instructions.len > 1024 * 1024 or !std.unicode.utf8ValidateSlice(options.instructions))
            return error.InvalidInstructions;
        _ = wire.encodedSize(msg.Message{ .system = .{ .content = options.instructions } }) catch return error.InvalidInstructions;
        const m = options.model;
        if (m.provider.len == 0 or m.id.len == 0 or m.provider.len > 1024 or m.id.len > 4096 or
            std.mem.findScalar(u8, m.provider, '/') != null or !std.unicode.utf8ValidateSlice(m.provider) or
            !std.unicode.utf8ValidateSlice(m.id)) return error.InvalidModelRef;
        var arena = Arena.init(gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        var self: Thread = .{
            .gpa = gpa,
            .id = options.id,
            .model = .{ .provider = try a.dupe(u8, m.provider), .id = try a.dupe(u8, m.id) },
            .instructions = try a.dupe(u8, options.instructions),
        };
        try self.owners.append(gpa, arena);
        return self;
    }

    pub fn deinit(self: *Thread) void {
        if (self.active) |*active| active.response.deinit(self.gpa);
        for (self.owners.items) |*owner| owner.deinit();
        self.owners.deinit(self.gpa);
        self.entries.deinit(self.gpa);
        self.steering.deinit(self.gpa);
        self.context.deinit(self.gpa);
        self.* = undefined;
    }

    pub fn status(self: *const Thread) ThreadStatus {
        return if (self.active != null) .running else .idle;
    }

    pub fn currentTurn(self: *const Thread) ?ids.EntryId {
        return if (self.active) |a| a.turn else null;
    }

    pub fn history(self: *const Thread) []const Entry {
        return self.entries.items;
    }

    pub fn step(self: *Thread, input: Input) ![]const Output {
        switch (input) {
            .prompt => |p| return self.prompt(p),
            .cancel => |target| {
                const active = self.active orelse return &.{};
                if (target.turn != active.turn) return &.{};
                return self.finish(target.timestamp, .cancelled, null, null);
            },
            .model_event => |e| {
                const active = self.active orelse return &.{};
                if (!std.meta.eql(e.ticket, active.ticket)) return &.{};
                return self.receive(e) catch |err| switch (err) {
                    error.InvalidStream => self.failStream(e),
                    error.InvalidMessage, error.MessageTooLarge => self.finish(e.timestamp, .failed, null, null),
                    else => return err,
                };
            },
        }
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
        const accepted: Output = .{ .event = .{ .input_accepted = .{ .entry = id, .turn = turn } } };
        if (self.active != null) {
            if (size > max_steering_bytes - self.steering_bytes) {
                arena.deinit();
                return self.reject(large);
            }
            try self.steering.ensureUnusedCapacity(self.gpa, 1);
            try self.publish(&arena, self.position, seq, &.{}, &.{});
            self.steering.appendAssumeCapacity(user);
            self.steering_bytes += size;
            self.outputs[1] = accepted;
            return self.outputs[0..2];
        }

        var entries: [2]Entry = undefined;
        entries[0] = user;
        const first = self.entries.items.len == 0;
        if (first) entries[1] = .{
            .id = try seq.take(ids.EntryId),
            .timestamp = p.timestamp,
            .turn = null,
            .data = .{ .message = .{ .system = .{ .content = self.instructions } } },
        };
        const ticket: Ticket = .{ .id = try seq.take(ids.CallId) };
        try self.publish(&arena, self.position, seq, entries[0..if (first) @as(usize, 2) else 1], &.{user.data.message});
        self.outputs[1] = accepted;
        self.outputs[2] = .{ .event = .{ .turn_start = turn } };
        return self.request(turn, ticket, 3);
    }

    /// All fallible work precedes publication. Moving an arena transfers its
    /// buffers without retaining the allocator handle of a stack variable.
    fn publish(self: *Thread, arena: *Arena, base: storage.Position, seq: ids.IdSequence, entries: []const Entry, items: []const msg.Message) !void {
        const next = try base.advance(entries);
        try self.entries.ensureUnusedCapacity(self.gpa, entries.len);
        try self.context.ensureUnusedCapacity(self.gpa, items.len);
        try self.owners.ensureUnusedCapacity(self.gpa, 1);
        self.owners.appendAssumeCapacity(arena.*);
        const start = self.entries.items.len;
        self.entries.appendSliceAssumeCapacity(entries);
        self.context.appendSliceAssumeCapacity(items);
        self.sequence = seq;
        self.position = next;
        self.outputs[0] = .{ .event = .{ .committed = .{ .position = next, .entries = self.entries.items[start..] } } };
    }

    fn request(self: *Thread, turn: ids.EntryId, ticket: Ticket, index: usize) []const Output {
        self.active = .{ .turn = turn, .ticket = ticket };
        self.outputs[index] = .{ .event = .{ .step_start = ticket } };
        self.outputs[index + 1] = .{ .effect = .{ .model = .{
            .ticket = ticket,
            .model = self.model,
            .instructions = self.instructions,
            .items = self.context.items,
            .cutoff = self.entries.items[self.entries.items.len - 1].id,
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
            .finished => |response| return self.finish(e.timestamp, if (response.status == .completed) .completed else .failed, response, response.usage),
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
        var notifications: [3]Output = undefined;
        var before = std.ArrayList(Output).initBuffer(&notifications);

        if (status_ == .completed) {
            const content = try active.response.finish(a, response.?.content);
            const id = active.assistant orelse try seq.take(ids.EntryId);
            const assistant: msg.Message = .{ .assistant = .{
                .model = self.model,
                .content = content,
                .stop_reason = .stop,
                .usage = usage,
            } };
            _ = try wire.encodedSize(assistant);
            if (active.assistant == null) before.appendAssumeCapacity(.{ .event = .{ .message_start = .{
                .id = id,
                .ticket = active.ticket,
                .role = .assistant,
            } } });
            before.appendAssumeCapacity(.{ .event = .{ .message_end = .{ .id = id, .ticket = active.ticket, .message = assistant } } });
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

        before.appendAssumeCapacity(.{ .event = .{ .step_end = .{ .ticket = active.ticket, .status = status_ } } });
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
        const ticket = active.ticket;
        const intent = if (status_ == .cancelled) try self.position.advance(&.{}) else null;
        try self.publish(&arena, intent orelse self.position, seq, rows.items, items.items);
        active.response.deinit(self.gpa);
        self.active = null;
        self.steering.clearRetainingCapacity();
        self.steering_bytes = 0;

        const committed = self.outputs[0];
        var i: usize = 0;
        if (intent) |pos| {
            self.outputs[0] = .{ .event = .{ .committed = .{ .position = pos, .entries = &.{} } } };
            self.outputs[1] = .{ .effect = .{ .cancel = ticket } };
            i = 2;
        }
        @memcpy(self.outputs[i..][0..before.items.len], before.items);
        i += before.items.len;
        self.outputs[i] = committed;
        i += 1;
        if (next_ticket) |next| return self.request(end.turn, next, i);
        self.outputs[i] = .{ .event = .{ .turn_end = end } };
        return self.outputs[0 .. i + 1];
    }
};

test {
    _ = @import("thread/tests.zig");
}
