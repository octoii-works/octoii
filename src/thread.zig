//! In-memory Thread driver. The host owns I/O and feeds back one event at a time.
const std = @import("std");
const model = @import("model.zig");
const Allocator = std.mem.Allocator;

pub const ThreadId = enum(u64) { _ };
pub const TurnId = enum(u64) { _ };
pub const InputId = enum(u64) { _ };
pub const OperationId = enum(u64) { _ };

pub const Ticket = struct {
    thread: ThreadId,
    turn: TurnId,
    operation: OperationId,
    attempt: u32 = 1,
};

pub const Input = struct { id: InputId, text: []const u8 };
pub const Read = struct { path: []const u8 };
pub const Edit = struct { path: []const u8, version: u64, old: []const u8, new: []const u8 };
pub const Action = union(enum) { read: Read, edit: Edit };
pub const Outcome = enum { ok, failed, cancelled };
pub const Result = struct {
    outcome: Outcome,
    text: []const u8 = "",
    version: ?u64 = null,
};

pub const Message = union(enum) {
    user: Input,
    assistant: []const u8,
    call: struct { id: OperationId, action: Action },
    result: struct { id: OperationId, value: Result },
};

pub const Event = struct {
    now_ms: u64,
    data: union(enum) {
        input: Input,
        // Only a successfully finalized response may cross this boundary.
        response: struct { ticket: Ticket, value: model.Response },
        interrupted: Ticket,
        tool_result: struct { ticket: Ticket, value: Result },
        cancel: TurnId,
    },
};

pub const Effect = union(enum) {
    request_model: struct { ticket: Ticket, messages: []const Message },
    invoke_tool: struct { ticket: Ticket, action: Action },
    cancel_operation: Ticket,
    accepted: struct { input: InputId, turn: TurnId },
    finished: struct { turn: TurnId, outcome: Outcome, text: []const u8 = "" },
};

pub const Status = enum { idle, running, waiting };

const Receipt = struct { input: Input, turn: TurnId };
const Phase = enum { idle, model_request, tool, resolving_edit };

pub const Thread = struct {
    gpa: Allocator,
    id: ThreadId,
    turn: u64 = 0,
    operation: u64 = 0,
    phase: Phase = .idle,
    history: std.ArrayList(Message) = .empty,
    receipts: std.ArrayList(Receipt) = .empty,
    consumed: usize = 0,
    // Each completed model response owns its decoded batch, including path strings.
    batches: std.ArrayList(std.heap.ArenaAllocator) = .empty,
    actions: []const Action = &.{},
    next: usize = 0,
    effects: [2]Effect = undefined,

    pub fn init(gpa: Allocator, id: ThreadId) Thread {
        return .{ .gpa = gpa, .id = id };
    }

    pub fn deinit(self: *Thread) void {
        for (self.receipts.items) |r| self.gpa.free(r.input.text);
        for (self.history.items) |m| switch (m) {
            .result => |r| self.gpa.free(r.value.text),
            else => {},
        };
        for (self.batches.items) |batch| batch.deinit();
        self.batches.deinit(self.gpa);
        self.history.deinit(self.gpa);
        self.receipts.deinit(self.gpa);
    }

    pub fn status(self: *const Thread) Status {
        return switch (self.phase) {
            .idle => .idle,
            .resolving_edit => .waiting,
            else => .running,
        };
    }

    fn ticket(self: *const Thread) Ticket {
        return .{ .thread = self.id, .turn = @fromBackingInt(self.turn), .operation = @fromBackingInt(self.operation) };
    }

    fn one(self: *Thread, effect: Effect) []const Effect {
        self.effects[0] = effect;
        return self.effects[0..1];
    }

    // Callers reserve space for all pending inputs before mutating state.
    fn request(self: *Thread) Effect {
        for (self.receipts.items[self.consumed..]) |r| self.history.appendAssumeCapacity(.{ .user = r.input });
        self.consumed = self.receipts.items.len;
        self.phase = .model_request;
        self.operation += 1;
        return .{ .request_model = .{ .ticket = self.ticket(), .messages = self.history.items } };
    }

    fn finish(self: *Thread, outcome: Outcome, text: []const u8) Effect {
        self.phase = .idle;
        self.consumed = self.receipts.items.len;
        self.actions = &.{};
        self.next = 0;
        return .{ .finished = .{ .turn = @fromBackingInt(self.turn), .outcome = outcome, .text = text } };
    }

    pub fn send(self: *Thread, now_ms: u64, input: Input) ![]const Effect {
        return self.step(.{ .now_ms = now_ms, .data = .{ .input = input } });
    }

    pub fn cancel(self: *Thread, now_ms: u64, turn: TurnId) ![]const Effect {
        return self.step(.{ .now_ms = now_ms, .data = .{ .cancel = turn } });
    }

    /// Returned effects and nested slices are borrowed until the next driver call.
    pub fn step(self: *Thread, event: Event) ![]const Effect {
        switch (event.data) {
            .input => |input| {
                for (self.receipts.items) |r| if (r.input.id == input.id) {
                    if (!std.mem.eql(u8, r.input.text, input.text)) return error.InputConflict;
                    return self.one(.{ .accepted = .{ .input = input.id, .turn = r.turn } });
                };
                if (self.phase == .resolving_edit) return error.Cancelling;
                const start = self.phase == .idle;
                const turn = if (start) try std.math.add(u64, self.turn, 1) else self.turn;
                if (start and self.operation == std.math.maxInt(u64)) return error.Overflow;
                try self.receipts.ensureUnusedCapacity(self.gpa, 1);
                if (start) try self.history.ensureUnusedCapacity(self.gpa, 1);
                const text = try self.gpa.dupe(u8, input.text);
                self.turn = turn;
                self.receipts.appendAssumeCapacity(.{ .input = .{ .id = input.id, .text = text }, .turn = @fromBackingInt(turn) });
                self.effects[0] = .{ .accepted = .{ .input = input.id, .turn = @fromBackingInt(turn) } };
                if (!start) return self.effects[0..1];
                self.effects[1] = self.request();
                return &self.effects;
            },
            .response => |r| {
                if (self.phase != .model_request or !std.meta.eql(self.ticket(), r.ticket)) return &.{};
                return self.acceptResponse(r.value) catch |err| switch (err) {
                    error.OutOfMemory, error.Overflow => return err,
                    else => self.one(self.finish(.failed, @errorName(err))),
                };
            },
            .interrupted => |t| {
                if (self.phase != .model_request or !std.meta.eql(self.ticket(), t)) return &.{};
                return self.one(self.finish(.failed, "model stream interrupted"));
            },
            .tool_result => |r| {
                if ((self.phase != .tool and self.phase != .resolving_edit) or !std.meta.eql(self.ticket(), r.ticket)) return &.{};
                try self.history.ensureUnusedCapacity(self.gpa, 1 + self.receipts.items.len - self.consumed);
                var result = r.value;
                result.text = try self.gpa.dupe(u8, result.text);
                self.record(result);
                if (self.phase == .resolving_edit) {
                    self.cancelRemaining();
                    return self.one(self.finish(.cancelled, ""));
                }
                if (self.next < self.actions.len) return self.one(self.invoke());
                return self.one(self.request());
            },
            .cancel => |id| {
                if (self.phase == .idle or self.phase == .resolving_edit or id != self.ticket().turn) return &.{};
                self.effects[0] = .{ .cancel_operation = self.ticket() };
                if (self.phase == .tool) {
                    if (self.actions[self.next - 1] == .edit) {
                        self.phase = .resolving_edit;
                        return self.effects[0..1];
                    }
                    self.record(.{ .outcome = .cancelled });
                    self.cancelRemaining();
                }
                self.effects[1] = self.finish(.cancelled, "");
                return &self.effects;
            },
        }
    }

    fn record(self: *Thread, result: Result) void {
        self.history.appendAssumeCapacity(.{ .result = .{ .id = self.ticket().operation, .value = result } });
    }

    fn cancelRemaining(self: *Thread) void {
        while (self.next < self.actions.len) {
            _ = self.beginCall();
            self.record(.{ .outcome = .cancelled });
        }
    }

    fn beginCall(self: *Thread) Action {
        const action = self.actions[self.next];
        self.next += 1;
        self.operation += 1;
        self.phase = .tool;
        self.history.appendAssumeCapacity(.{ .call = .{ .id = self.ticket().operation, .action = action } });
        return action;
    }

    fn invoke(self: *Thread) Effect {
        const action = self.beginCall();
        return .{ .invoke_tool = .{ .ticket = self.ticket(), .action = action } };
    }

    fn acceptResponse(self: *Thread, response: model.Response) ![]const Effect {
        if (response.calls.len > model.Builder.max_calls) return error.BatchTooLarge;
        if (response.text.len > model.Builder.max_bytes) return error.ResponseTooLarge;
        var remaining = model.Builder.max_bytes - response.text.len;
        for (response.calls) |call| {
            if (call.name.len > model.Builder.max_name or call.arguments.len > model.Builder.max_arguments or
                call.name.len + call.arguments.len > remaining) return error.ResponseTooLarge;
            remaining -= call.name.len + call.arguments.len;
        }
        _ = try std.math.add(u64, self.operation, response.calls.len + 1);
        var arena = std.heap.ArenaAllocator.init(self.gpa);
        errdefer arena.deinit();
        const alloc = arena.allocator();
        const actions = try alloc.alloc(Action, response.calls.len);
        for (response.calls, actions) |call, *action| {
            const options: std.json.ParseOptions = .{ .allocate = .alloc_always };
            if (std.mem.eql(u8, call.name, "read")) {
                action.* = .{ .read = try std.json.parseFromSliceLeaky(Read, alloc, call.arguments, options) };
            } else if (std.mem.eql(u8, call.name, "edit")) {
                action.* = .{ .edit = try std.json.parseFromSliceLeaky(Edit, alloc, call.arguments, options) };
            } else return error.UnsupportedTool;
        }
        const text = try alloc.dupe(u8, response.text);
        try self.history.ensureUnusedCapacity(self.gpa, actions.len * 2 + 1 + (self.receipts.items.len - self.consumed));
        try self.batches.append(self.gpa, arena);
        self.actions = actions;
        self.next = 0;
        if (text.len != 0) self.history.appendAssumeCapacity(.{ .assistant = text });
        if (actions.len > 0) return self.one(self.invoke());
        if (self.consumed < self.receipts.items.len) return self.one(self.request());
        return self.one(self.finish(.ok, text));
    }
};
