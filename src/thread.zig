//! In-memory Thread driver. The host owns I/O and feeds back one event at a time.
const std = @import("std");
const Script = @import("script.zig").Script;
const model = @import("model.zig");
const Allocator = std.mem.Allocator;

pub const ThreadId = @import("storage.zig").ThreadId;
pub const TurnId = enum(u64) { _ };
pub const InputId = enum(u64) { _ };
pub const OperationId = @import("storage.zig").OperationId;

pub const Ticket = struct {
    thread: ThreadId,
    turn: TurnId,
    operation: OperationId,
    attempt: u32 = 1,
};

pub const Input = struct { id: InputId, text: []const u8, pipe_offset: ?u32 = null };
pub const Read = struct { path: []const u8, offset: u32 = 1, limit: u32 = 2000 };
pub const Grep = @import("search.zig").Grep;
pub const Glob = @import("search.zig").Glob;
pub const Shell = struct {
    command: []const u8,
    timeoutMs: u32 = 120000,

    pub fn validate(self: Shell) !void {
        if (self.command.len == 0 or self.command.len > 64 * 1024 or std.mem.findScalar(u8, self.command, 0) != null or
            self.timeoutMs == 0 or self.timeoutMs > 600000) return error.InvalidCommand;
    }
};
/// Version zero requires a missing path. Positive versions require an exact match.
pub const Write = struct { path: []const u8, version: u64, content: []const u8 };
pub const Edit = struct { path: []const u8, version: u64, old: []const u8, new: []const u8 };
pub const Action = union(enum) {
    read: Read,
    write: Write,
    edit: Edit,
    grep: Grep,
    glob: Glob,
    shell: Shell,
    execute: struct { code: []const u8 },
    external: struct { name: []const u8, arguments: []const u8, version: u32 = 1, parallel: bool = false },

    // A well-formed call that failed schema validation. Keep the original
    // arguments for projection but never offer this action to a host.
    invalid: struct { name: []const u8, arguments: []const u8, reason: []const u8 },

    pub fn parallelSafe(self: Action) bool {
        return switch (self) {
            .read => |r| !@import("history.zig").internal(r.path),
            .grep, .glob => true,
            .external => |e| e.parallel,
            else => false,
        };
    }

    fn mayMutate(self: Action) bool {
        return switch (self) {
            .read, .glob, .grep => false,
            .write, .edit, .shell, .external => true,
            .execute, .invalid => false,
        };
    }
};
pub const ToolSet = struct {
    read: bool = true,
    write: bool = true,
    edit: bool = true,
    grep: bool = true,
    glob: bool = true,
    shell: bool = false,
    execute: bool = true,

    fn contains(self: ToolSet, action: Action) bool {
        return switch (action) {
            .read => self.read,
            .write => self.write,
            .edit => self.edit,
            .glob => self.glob,
            .grep => self.grep,
            .shell => self.shell,
            .execute => self.execute,
            .invalid => false,
            .external => |ext| self.execute and (self.read or !std.mem.eql(u8, ext.name, "history.search")),
        };
    }
};

/// Hosts select which calls produce hook effects. The core never prompts.
pub const HookScope = enum {
    none,
    mutations,
    all,

    fn matches(self: HookScope, action: Action) bool {
        return switch (self) {
            .none => false,
            .mutations => action.mayMutate(),
            .all => true,
        };
    }
};

pub const Options = struct {
    seed: u32 = 1,
    bindings: []const @import("registry.zig").Binding = &.{},
    /// Immutable host binding names borrowed for the lifetime of this Thread.
    external: []const []const u8 = &.{},
    before_tool_call: HookScope = .none,
    provider_identity: [32]u8 = @splat(0),
    after_tool_call: HookScope = .none,
    image_input: bool = true,
    tools: ToolSet = .{},
};

pub const HookOutcome = enum { proceed, skip, failed };
pub const Invocation = struct { ticket: Ticket, action: Action, parent: ?OperationId = null };
pub const Outcome = enum { ok, failed, cancelled };
pub const Result = struct {
    outcome: Outcome,
    rejection: ?enum { disabled, skipped, hook_failed, script_failed, invalid_arguments } = null,
    text: []const u8 = "",
    image: ?model.Image = null,
    version: ?u64 = null,
    next_offset: ?usize = null,
    exit_code: ?u8 = null,
    output_path: ?[]const u8 = null,
    output_expired: ?bool = null,
    truncated: bool = false,
};

pub const Message = union(enum) {
    user: Input,
    assistant: []const u8,
    call: struct { id: OperationId, action: Action, origin: ?model.Origin = null },
    result: struct { id: OperationId, value: Result, batch_end: bool },
    reply: model.Reply,
};

pub const Failure = enum { transport, rate_limit, temporary, authentication, quota, invalid, interrupted, overflow, cancelled };
pub const ModelFailure = struct {
    ticket: Ticket,
    reason: Failure,
    usage: model.Usage = .{},
    retry_after_ms: u64 = 0,
};
pub const Retry = struct {
    pub const max_retries = 2;
    pub const max_wait_ms = 10_000;
    count: u8 = 0,
    spent_ms: u64 = 0,
    due_ms: ?u64 = null,
    config_revision: u64 = 0,
    fingerprint: ?[32]u8 = null,
    tools: ToolSet = .{},
};

pub const ModelBinding = struct {
    provider_identity: [32]u8,
    image_input: bool,

    pub fn from(options: Options) ModelBinding {
        return .{ .provider_identity = options.provider_identity, .image_input = options.image_input };
    }
};

pub const Configuration = struct {
    tools: ToolSet,
    binding: ?ModelBinding = null,
};

pub const Timer = struct { ticket: Ticket, jobs: u16 };

pub const Event = struct {
    now_ms: u64,
    data: union(enum) {
        input: Input,
        resume_pending,
        // Only a successfully finalized response may cross this boundary.
        response: struct { ticket: Ticket, value: model.Response },
        interrupted: Ticket,
        tools_changed: ToolSet,
        hook_resolved: struct { ticket: Ticket, outcome: HookOutcome, arguments: ?[]const u8 = null },
        // Null means the output hook failed. It cannot change execution status.
        transformed: struct { ticket: Ticket, text: ?[]const u8 },
        tool_result: struct { ticket: Ticket, value: Result },
        cancel: TurnId,
        model_failed: ModelFailure,
        retry_due: Ticket,
        configure: Configuration,
        timer_fired: Timer,
    },
};

pub const Effect = union(enum) {
    request_model: struct { ticket: Ticket, messages: []const Message, tools: ToolSet, binding: ModelBinding, config_revision: u64 },
    run_hook: Invocation,
    run_after: struct { call: Invocation, value: Result },
    invoke_tool: Invocation,
    cancel_operation: Ticket,
    accepted: struct { input: InputId, turn: TurnId },
    finished: struct { turn: TurnId, outcome: Outcome, text: []const u8 = "", unprocessed: []const InputId = &.{} },
    wait_model: struct { ticket: Ticket, due_ms: u64 },
    schedule_timer: Timer,
};

pub const Status = enum { idle, running, waiting };

pub const Source = struct { thread: ThreadId, turn: TurnId };
pub const Receipt = struct {
    input: Input,
    turn: TurnId,
    /// One-based local history position. Zero means the input never entered
    /// a request. The receipt cursor distinguishes pending from unprocessed.
    position: usize = 0,
};
pub const Phase = enum { parallel, idle, model_request, hook, tool, after, uncertain, resolving_mutation, timer };

pub const max_effects = 130;
pub const Slot = struct {
    ticket: Ticket,
    action: Action,
    stage: enum { hook, tool, after, done },
    result: ?Result = null,
    pending: ?Script.Pending = null,
};
pub const Thread = struct {
    compacting: bool = false,
    // Transient. Reopening resolves publication from the authoritative head.
    storage_blocked: bool = false,
    committed_status: ?Status = null,
    restored: bool = false,
    retry: Retry = .{},
    attempt: u32 = 1,
    context_state: @import("compaction.zig").State = .{},
    history_ids: @import("history.zig").Ids = .{},
    parallel: []Slot = &.{},
    batch_count: usize = 0,
    gpa: Allocator,
    id: ThreadId,
    options: Options,
    config_revision: u64 = 0,
    next_binding: ?ModelBinding = null,
    script: ?*Script = null,
    machine: ?*@import("codemode.zig").Machine = null,
    actual: ?Result = null,
    now_ms: u64 = 0,
    journal_generation: u64 = 0,
    turn: u64 = 0,
    operation: u64 = 0,
    phase: Phase = .idle,
    history: std.ArrayList(Message) = .empty,
    inherited: std.AutoHashMapUnmanaged(usize, Source) = .empty,
    receipts: std.ArrayList(Receipt) = .empty,
    consumed: usize = 0,
    queued_ids: std.ArrayList(InputId) = .empty,
    // Each completed model response owns its decoded batch, including path strings.
    batches: std.ArrayList(std.heap.ArenaAllocator) = .empty,
    actions: []const Action = &.{},
    origins: []const model.Origin = &.{},
    next: usize = 0,
    effects: [max_effects]Effect = undefined,

    pub fn init(gpa: Allocator, id: ThreadId) Thread {
        return initWithOptions(gpa, id, .{});
    }

    pub fn initWithOptions(gpa: Allocator, id: ThreadId, options: Options) Thread {
        return .{ .gpa = gpa, .id = id, .options = options };
    }

    fn dropMachine(self: *Thread) void {
        if (self.machine) |m| m.destroy(self.gpa);
        self.machine = null;
    }

    fn timer(self: *const Thread) Timer {
        return .{ .ticket = self.script.?.parent, .jobs = self.script.?.cursor };
    }

    pub fn deinit(self: *Thread) void {
        self.dropMachine();
        if (self.actual) |value| self.freeResult(value);
        for (self.receipts.items) |r| self.gpa.free(r.input.text);
        for (self.history.items) |m| switch (m) {
            .result => |r| self.freeResult(r.value),
            else => {},
        };
        for (self.batches.items) |batch| batch.deinit();
        self.batches.deinit(self.gpa);
        self.history.deinit(self.gpa);
        self.inherited.deinit(self.gpa);
        self.receipts.deinit(self.gpa);
        self.queued_ids.deinit(self.gpa);
    }

    pub fn isUnprocessed(self: *const Thread, index: usize) bool {
        return index < self.consumed and self.receipts.items[index].position == 0;
    }

    /// Resolve user messages in order. An inherited input ID belongs to the
    /// original Thread and must never match a locally accepted receipt.
    pub fn inputTurn(self: *const Thread, seq: usize, input: InputId, receipt: *usize) !TurnId {
        if (self.inherited.get(seq)) |source| return source.turn;
        while (receipt.* < self.consumed) {
            const r = self.receipts.items[receipt.*];
            receipt.* += 1;
            if (r.position == seq and r.input.id == input) return r.turn;
        }
        return error.MissingReceipt;
    }

    // Cancellation during a result hook retains execution metadata only.
    // Never transfer borrowed, untransformed payloads to the history.
    fn cancelledDisplay(value: Result) Result {
        return .{
            .outcome = value.outcome,
            .version = value.version,
            .rejection = value.rejection,
            .exit_code = value.exit_code,
        };
    }

    fn freeResult(self: *Thread, value: Result) void {
        self.gpa.free(value.text);
        if (value.output_path) |p| self.gpa.free(p);
        if (value.image) |image| self.gpa.free(image.data);
    }

    pub fn status(self: *const Thread) Status {
        if (self.storage_blocked) return self.committed_status orelse .waiting;
        if (self.compacting) return .running;
        return switch (self.phase) {
            .idle => .idle,
            .parallel => blk: {
                for (self.parallel) |slot| if (slot.stage == .hook) break :blk .waiting;
                break :blk .running;
            },
            .hook, .uncertain, .resolving_mutation, .timer => .waiting,
            else => .running,
        };
    }

    pub fn ticket(self: *const Thread) Ticket {
        // An execute result belongs to its parent call. The operation
        // counter must stay past every child, including after restoration.
        const op: OperationId = if (self.phase == .after and self.actual != null and self.script == null)
            self.history.getLast().call.id
        else
            @fromBackingInt(self.operation);
        return .{ .thread = self.id, .turn = @fromBackingInt(self.turn), .operation = op, .attempt = self.attempt };
    }

    fn one(self: *Thread, effect: Effect) []const Effect {
        self.effects[0] = effect;
        const len = @max(1, self.batch_count);
        self.batch_count = 0;
        return self.effects[0..len];
    }

    fn activateBinding(self: *Thread) void {
        const binding = self.next_binding orelse return;
        self.next_binding = null;
        if (!std.meta.eql(binding, ModelBinding.from(self.options))) {
            self.options.provider_identity = binding.provider_identity;
            self.options.image_input = binding.image_input;
            self.context_state.measurement = null;
        }
    }

    fn modelEffect(self: *const Thread) Effect {
        return .{ .request_model = .{
            .ticket = self.ticket(),
            .messages = self.history.items,
            .tools = self.retry.tools,
            .binding = ModelBinding.from(self.options),
            .config_revision = self.retry.config_revision,
        } };
    }

    fn request(self: *Thread) Effect {
        self.activateBinding();
        self.retry.config_revision = self.config_revision;
        return self.prepareRequest();
    }

    // Callers reserve space for all pending inputs before mutating state.
    fn prepareRequest(self: *Thread) Effect {
        for (self.receipts.items[self.consumed..]) |*r| {
            self.history.appendAssumeCapacity(.{ .user = r.input });
            r.position = self.history.items.len;
        }
        self.queued_ids.clearRetainingCapacity();
        self.consumed = self.receipts.items.len;
        self.phase = .model_request;
        self.retry.fingerprint = null;
        self.retry.tools = self.options.tools;
        self.retry.due_ms = null;
        self.operation += 1;
        self.attempt = 1;
        return self.modelEffect();
    }

    fn finish(self: *Thread, outcome: Outcome, text: []const u8) Effect {
        // Borrow the IDs until the next step, like all other effect data.
        const unprocessed = self.queued_ids.items;
        std.debug.assert(unprocessed.len == self.receipts.items.len - self.consumed);
        std.debug.assert(outcome != .ok or unprocessed.len == 0);
        self.queued_ids.items.len = 0;
        self.activateBinding();
        self.phase = .idle;
        self.retry.due_ms = null;
        self.consumed = self.receipts.items.len;
        self.actions = &.{};
        self.origins = &.{};
        self.next = 0;
        return .{ .finished = .{ .turn = @fromBackingInt(self.turn), .outcome = outcome, .text = text, .unprocessed = unprocessed } };
    }

    pub fn reissue(self: *Thread) !Effect {
        if (self.storage_blocked) return error.PendingCommit;
        if (self.phase != .model_request) return error.NoModelRequest;
        if (self.operation == std.math.maxInt(u64)) return error.Overflow;
        try self.history.ensureUnusedCapacity(self.gpa, self.receipts.items.len - self.consumed);
        // Projection changes for the same logical request (including a
        // context-overflow retry) still use its original model.
        return self.prepareRequest();
    }

    /// A summary built under an obsolete configuration must not be sent.
    /// Replace its not-yet-dispatched conversation with a new logical request.
    pub fn replaceModelRequest(self: *Thread) !Effect {
        if (self.storage_blocked) return error.PendingCommit;
        if (self.phase != .model_request or self.next_binding == null or self.compacting or self.retry.due_ms != null)
            return error.NoModelRequest;
        if (self.operation == std.math.maxInt(u64)) return error.Overflow;
        try self.history.ensureUnusedCapacity(self.gpa, self.receipts.items.len - self.consumed);
        return self.request();
    }

    pub fn send(self: *Thread, now_ms: u64, input: Input) ![]const Effect {
        return self.step(.{ .now_ms = now_ms, .data = .{ .input = input } });
    }

    pub fn configure(self: *Thread, now_ms: u64, patch: Configuration) ![]const Effect {
        return self.step(.{ .now_ms = now_ms, .data = .{ .configure = patch } });
    }

    pub fn cancel(self: *Thread, now_ms: u64, turn: TurnId) ![]const Effect {
        return self.step(.{ .now_ms = now_ms, .data = .{ .cancel = turn } });
    }

    fn retryModel(self: *Thread, failure: ModelFailure) ![]const Effect {
        if (self.phase != .model_request or self.retry.due_ms != null or !std.meta.eql(failure.ticket, self.ticket())) return &.{};
        switch (failure.reason) {
            .transport, .rate_limit, .temporary => {},
            .cancelled => return self.one(self.finish(.cancelled, "")),
            else => return self.one(self.finish(.failed, @tagName(failure.reason))),
        }
        if (self.retry.count >= Retry.max_retries or !std.meta.eql(self.retry.tools, self.options.tools))
            return self.one(self.finish(.failed, "RetryUnavailable"));
        const delay = @max(failure.retry_after_ms, @as(u64, 200) << @intCast(self.retry.count));
        if (delay > Retry.max_wait_ms - self.retry.spent_ms) return self.one(self.finish(.failed, "RetryBudgetExceeded"));
        const due = try std.math.add(u64, self.now_ms, delay);
        self.attempt = try std.math.add(u32, self.attempt, 1);
        self.retry.count += 1;
        self.retry.spent_ms += delay;
        self.retry.due_ms = due;
        return self.one(.{ .wait_model = .{ .ticket = self.ticket(), .due_ms = due } });
    }

    // Uncertain writes require reconciliation on the original ticket.
    fn resumePending(self: *Thread) ![]const Effect {
        if (!self.restored) return &.{};
        var count: usize = 0;
        switch (self.phase) {
            .idle, .resolving_mutation, .tool => {},
            .timer => {
                self.restored = false;
                return self.one(.{ .schedule_timer = self.timer() });
            },
            .model_request => {
                if (self.retry.due_ms) |due| {
                    self.restored = false;
                    return self.one(.{ .wait_model = .{ .ticket = self.ticket(), .due_ms = due } });
                }
                if (self.retry.count >= Retry.max_retries or !std.meta.eql(self.retry.tools, self.options.tools)) {
                    self.restored = false;
                    return self.one(self.finish(.failed, "RetryUnavailable"));
                }
                self.attempt = try std.math.add(u32, self.attempt, 1);
                self.retry.count += 1;
                self.effects[0] = self.modelEffect();
                count = 1;
            },
            .hook, .after, .uncertain => {
                const action = self.currentAction();
                if (self.phase == .hook) {
                    self.effects[0] = .{ .run_hook = self.invocation(action) };
                } else if (self.phase == .after) {
                    self.effects[0] = self.resumeAfter().?;
                } else if (action.parallelSafe() and self.options.tools.contains(action) and (self.script == null or self.options.tools.execute)) {
                    self.attempt = try std.math.add(u32, self.attempt, 1);
                    self.phase = .tool;
                    self.effects[0] = .{ .invoke_tool = self.invocation(action) };
                } else {
                    self.restored = false;
                    return &.{};
                }
                count = 1;
            },
            .parallel => {
                if (self.parallel.len == 0 or self.parallel.len > model.Builder.max_calls) return error.Corrupt;
                for (self.parallel) |slot| {
                    if (!slot.action.parallelSafe() or (slot.stage == .after and slot.result == null)) return error.Corrupt;
                    if (slot.stage == .tool) {
                        if (slot.ticket.attempt == std.math.maxInt(u32)) return error.Overflow;
                        if (!self.options.tools.contains(slot.action) or (self.script != null and !self.options.tools.execute)) return error.Disabled;
                    }
                }
                for (self.parallel) |*slot| {
                    if (slot.stage == .done) continue;
                    if (slot.stage == .tool) slot.ticket.attempt += 1;
                    const call = self.parallelCall(slot.*);
                    self.effects[count] = switch (slot.stage) {
                        .hook => .{ .run_hook = call },
                        .after => .{ .run_after = .{ .call = call, .value = slot.result.? } },
                        .tool => .{ .invoke_tool = call },
                        .done => unreachable,
                    };
                    count += 1;
                }
            },
        }
        self.restored = false;
        return self.effects[0..count];
    }

    const ReplayPosition = struct {
        pending: ?Script.Pending,
        entries: usize,
        images: []const model.Image,
        bytes: usize,
        cursor: u16,
    };

    pub fn step(self: *Thread, event: Event) ![]const Effect {
        if (self.storage_blocked) return error.PendingCommit;
        // A single event may complete several internal calls before yielding.
        // Track append positions and control state, never copies of growable
        // lists whose backing allocations can move during the transition.
        const history_len = self.history.items.len;
        const batch_len = self.batches.items.len;
        const previous = .{
            .now_ms = self.now_ms,
            .restored = self.restored,
            .phase = self.phase,
            .operation = self.operation,
            .attempt = self.attempt,
            .actions = self.actions,
            .origins = self.origins,
            .next = self.next,
            .parallel = self.parallel,
            .script = self.script,
            .actual = self.actual,
            .context_state = self.context_state,
            .batch_count = self.batch_count,
        };
        const replay: ?ReplayPosition = if (self.script) |script| .{
            .pending = script.pending,
            .entries = script.entries.items.len,
            .images = script.images,
            .bytes = script.bytes,
            .cursor = script.cursor,
        } else null;
        errdefer {
            for (self.history.items[history_len..]) |msg| if (msg == .result) self.freeResult(msg.result.value);
            self.history.items.len = history_len;
            for (self.batches.items[batch_len..]) |batch| batch.deinit();
            self.batches.items.len = batch_len;
            inline for (@typeInfo(@TypeOf(previous)).@"struct".field_names) |name| {
                @field(self, name) = @field(previous, name);
            }
            if (replay) |saved| {
                const script = self.script.?;
                script.pending = saved.pending;
                script.entries.items.len = saved.entries;
                script.images = saved.images;
                script.bytes = saved.bytes;
                script.cursor = saved.cursor;
            }
        }
        const patch: Configuration = switch (event.data) {
            .configure => |change| change,
            .tools_changed => |tools| .{ .tools = tools },
            else => return self.applyEvent(event),
        };
        const revision = try std.math.add(u64, self.config_revision, 1);
        const old_options = self.options;
        const old_revision = self.config_revision;
        const old_binding = self.next_binding;
        errdefer {
            self.options = old_options;
            self.config_revision = old_revision;
            self.next_binding = old_binding;
        }
        // Revocation may complete the last outstanding hook and immediately
        // request the next model. Stage both changes in the same transition.
        if (patch.binding) |binding| {
            self.next_binding = binding;
            if (self.phase == .idle) self.activateBinding();
        }
        self.config_revision = revision;
        return self.applyEvent(.{ .now_ms = event.now_ms, .data = .{ .tools_changed = patch.tools } });
    }

    fn applyEvent(self: *Thread, event: Event) ![]const Effect {
        self.now_ms = event.now_ms;
        if (event.data == .resume_pending) return self.resumePending();
        const was_restored = self.restored;
        const previous_phase = self.phase;
        const previous_operation = self.operation;
        defer if (was_restored and (self.phase != previous_phase or self.operation != previous_operation)) {
            self.restored = false;
        };
        if (self.phase == .parallel and event.data != .input) {
            return self.parallelStep(event) catch |err| switch (err) {
                error.ImageLimit, error.JournalLimit, error.OutputLimit => {
                    if (self.script == null or (event.data != .tool_result and event.data != .transformed)) return err;
                    return self.abortParallelScript(err, if (event.data == .tool_result) event.data.tool_result.ticket else event.data.transformed.ticket);
                },
                else => return err,
            };
        }
        switch (event.data) {
            .configure, .resume_pending => unreachable,
            .timer_fired => |wake| {
                if (self.phase != .timer or !std.meta.eql(wake, self.timer())) return &.{};
                try self.reserveCompletion();
                return self.one(try self.advance());
            },
            .input => |input| {
                if (input.pipe_offset) |offset| {
                    if (offset >= input.text.len or input.text[offset] != '\n') return error.InvalidPipeOffset;
                }
                for (self.receipts.items) |r| if (r.input.id == input.id) {
                    if (r.input.pipe_offset != input.pipe_offset or !std.mem.eql(u8, r.input.text, input.text)) return error.InputConflict;
                    return self.one(.{ .accepted = .{ .input = input.id, .turn = r.turn } });
                };
                if (self.phase == .resolving_mutation) return error.Cancelling;
                const start = self.phase == .idle;
                const turn = if (start) try std.math.add(u64, self.turn, 1) else self.turn;
                if (start and self.operation == std.math.maxInt(u64)) return error.Overflow;
                try self.receipts.ensureUnusedCapacity(self.gpa, 1);
                if (start) try self.history.ensureUnusedCapacity(self.gpa, 1) else try self.queued_ids.ensureUnusedCapacity(self.gpa, 1);
                const text = try self.gpa.dupe(u8, input.text);
                if (start) self.retry = .{};
                self.turn = turn;
                self.receipts.appendAssumeCapacity(.{ .input = .{ .id = input.id, .text = text, .pipe_offset = input.pipe_offset }, .turn = @fromBackingInt(turn) });
                self.effects[0] = .{ .accepted = .{ .input = input.id, .turn = @fromBackingInt(turn) } };
                if (!start) {
                    self.queued_ids.appendAssumeCapacity(input.id);
                    return self.effects[0..1];
                }
                self.effects[1] = self.request();
                return self.effects[0..2];
            },
            .model_failed => |f| return self.retryModel(f),
            .retry_due => |ticket_id| {
                const due = self.retry.due_ms orelse return &.{};
                if (self.phase != .model_request or !std.meta.eql(ticket_id, self.ticket()) or self.now_ms < due) return &.{};
                if (!std.meta.eql(self.options.tools, self.retry.tools)) return self.one(self.finish(.failed, "ToolPolicyChanged"));
                self.retry.due_ms = null;
                return self.one(self.modelEffect());
            },
            .response => |r| {
                if (self.phase != .model_request or self.retry.due_ms != null or !std.meta.eql(self.ticket(), r.ticket)) return &.{};
                return self.acceptResponse(r.value) catch |err| switch (err) {
                    error.OutOfMemory, error.Overflow => return err,
                    else => self.one(self.finish(.failed, @errorName(err))),
                };
            },
            .interrupted => |t| {
                if (self.phase != .model_request or self.retry.due_ms != null or !std.meta.eql(self.ticket(), t)) return &.{};
                return self.one(self.finish(.failed, "model stream interrupted"));
            },
            .tools_changed => |tools| {
                if (self.phase == .hook and (!tools.contains(self.currentAction()) or (self.script != null and !tools.execute))) {
                    try self.reserveCompletion();
                    self.options.tools = tools;
                    const revoked = self.ticket();
                    const n = self.one(try self.complete(.{ .outcome = .failed, .rejection = .disabled })).len;
                    std.mem.copyBackwards(Effect, self.effects[1 .. n + 1], self.effects[0..n]);
                    self.effects[0] = .{ .cancel_operation = revoked };
                    return self.effects[0 .. n + 1];
                }
                self.options.tools = tools;
                return &.{};
            },
            .hook_resolved => |r| {
                if (self.phase != .hook or !std.meta.eql(self.ticket(), r.ticket)) return &.{};
                const action = self.currentAction();
                try self.reserveCompletion();
                if (r.outcome == .proceed and self.options.tools.contains(action)) {
                    if (r.arguments) |args| {
                        if (self.attempt >= 16) return error.RewriteLimit;
                        const replacement = try self.rewritten(action, args);
                        if (self.script) |script| {
                            script.pending.?.action = replacement;
                        } else {
                            const actions = try self.batchArena().dupe(Action, self.actions);
                            actions[self.next - 1] = replacement;
                            self.actions = actions;
                        }
                        self.attempt += 1;
                        return self.one(.{ .run_hook = self.invocation(replacement) });
                    }
                    return self.one(try self.dispatch(action));
                }
                return self.one(try self.complete(.{ .outcome = .failed, .rejection = switch (r.outcome) {
                    .skip => .skipped,
                    .failed => .hook_failed,
                    .proceed => .disabled,
                } }));
            },
            .transformed => |r| {
                if (self.phase != .after or !std.meta.eql(self.ticket(), r.ticket)) return &.{};
                try self.reserveCompletion();
                const text = r.text orelse "Result transformation failed";
                if (text.len > @import("codemode.zig").max_output) return error.OutputLimit;
                const actual = self.actual.?;
                self.actual = null;
                const effect = if (self.script) |script| scripted: {
                    script.settle(self.batchArena(), actual, text) catch |err| break :scripted try self.scriptFailure(err);
                    break :scripted try self.advance();
                } else direct: {
                    var display = actual;
                    display.text = text;
                    break :direct try self.complete(try self.copyStoredResult(display));
                };
                self.freeResult(actual);
                return self.one(effect);
            },
            .tool_result => |r| {
                if ((self.phase != .tool and self.phase != .uncertain and self.phase != .resolving_mutation) or !std.meta.eql(self.ticket(), r.ticket)) return &.{};
                try self.reserveCompletion();
                if (self.phase == .resolving_mutation) {
                    if (self.script) |script| {
                        try script.settle(self.batchArena(), r.value, null);
                        self.record(.{ .outcome = .cancelled });
                    } else self.record(try self.copyResult(r.value));
                    self.cancelRemaining();
                    return self.one(self.finish(.cancelled, ""));
                }
                if (self.options.after_tool_call.matches(self.currentAction())) {
                    return self.one(self.awaitDisplay(try self.copyResult(r.value)));
                }
                if (self.script != null) {
                    if (r.value.image != null and !self.options.image_input)
                        return self.one(try self.complete(.{ .outcome = .failed, .text = "ImageInputUnsupported" }));
                    return self.one(try self.complete(r.value));
                }
                return self.one(try self.complete(try self.copyResult(r.value)));
            },
            .cancel => |id| {
                if (self.phase == .idle or self.phase == .resolving_mutation or id != self.ticket().turn) return &.{};
                self.effects[0] = .{ .cancel_operation = self.ticket() };
                if (self.phase == .timer) {
                    self.effects[0] = .{ .cancel_operation = self.timer().ticket };
                    self.dropMachine();
                    self.record(.{ .outcome = .cancelled });
                    self.cancelRemaining();
                } else if (self.phase == .after) {
                    const value = self.actual.?;
                    if (self.script) |script| {
                        try script.settle(self.batchArena(), value, "");
                        self.freeResult(value);
                        self.record(.{ .outcome = .cancelled });
                    } else {
                        self.record(cancelledDisplay(value));
                        self.freeResult(value);
                    }
                    self.actual = null;
                    self.cancelRemaining();
                } else if (self.phase == .tool or self.phase == .uncertain or self.phase == .hook) {
                    if (self.phase != .hook and self.currentAction().mayMutate()) {
                        self.phase = .resolving_mutation;
                        return self.effects[0..1];
                    }
                    self.record(.{ .outcome = .cancelled });
                    self.cancelRemaining();
                }
                self.effects[1] = self.finish(.cancelled, "");
                return self.effects[0..2];
            },
        }
    }

    // Recheck attachments supplied by external hosts before copying any payload.
    pub fn copyResult(self: *Thread, value: Result) !Result {
        if (value.image != null and !self.options.image_input)
            return self.copyStoredResult(.{ .outcome = .failed, .text = "ImageInputUnsupported", .version = value.version });
        return self.copyStoredResult(value);
    }

    /// Recovery keeps the original attachment. Projection applies the
    /// current model's capabilities without altering recorded results.
    pub fn copyStoredResult(self: *Thread, value: Result) !Result {
        var result = value;
        if (value.image) |supplied| {
            const image = try model.Image.inspect(supplied.data) orelse return error.InvalidImage;
            if (image.format != supplied.format or image.width != supplied.width or image.height != supplied.height)
                return error.InvalidImage;
        }
        if (result.output_path) |path| result.output_path = try copyOutputPath(self.gpa, path);
        errdefer if (result.output_path) |p| self.gpa.free(p);
        result.text = try self.gpa.dupe(u8, result.text);
        errdefer self.gpa.free(result.text);
        if (result.image) |*image| image.data = try self.gpa.dupe(u8, image.data);
        return result;
    }

    fn record(self: *Thread, result: Result) void {
        const id = self.history.getLast().call.id;
        self.history.appendAssumeCapacity(.{ .result = .{ .id = id, .value = result, .batch_end = self.next == self.actions.len } });
        self.script = null;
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
        self.attempt = 1;
        self.history.appendAssumeCapacity(.{ .call = .{ .id = self.ticket().operation, .action = action, .origin = if (self.origins.len != 0) self.origins[self.next - 1] else null } });
        return action;
    }

    // A skipped call may skip the rest of a disabled batch and immediately
    // inject every input that arrived during the hook.
    fn reserveCompletion(self: *Thread) !void {
        const remaining = self.actions.len - self.next;
        const queued = self.receipts.items.len - self.consumed;
        try self.history.ensureUnusedCapacity(self.gpa, 1 + 2 * remaining + queued);
    }

    fn batchArena(self: *Thread) Allocator {
        return self.batches.items[self.batches.items.len - 1].allocator();
    }

    /// Restoring an issued write exposes a reconciliation request, never a
    /// second invocation. Pending hooks can be presented without running tools.
    pub fn pending(self: *Thread) ?Invocation {
        if (self.storage_blocked) return null;
        return switch (self.phase) {
            .hook, .uncertain, .resolving_mutation => self.invocation(self.currentAction()),
            else => null,
        };
    }

    pub fn resumeAfter(self: *Thread) ?Effect {
        if (self.storage_blocked or self.phase != .after) return null;
        return .{ .run_after = .{ .call = self.invocation(self.currentAction()), .value = self.actual.? } };
    }

    fn rewritten(self: *Thread, action: Action, args: []const u8) !Action {
        if (args.len > model.Builder.max_arguments) return error.ResponseTooLarge;
        const arena = self.batchArena();
        if (action == .external) {
            const ext = action.external;
            if (std.mem.eql(u8, ext.name, "history.search")) return error.UnsupportedRewrite;
            for (self.script.?.input.bindings) |binding| {
                if (!std.mem.eql(u8, binding.name, ext.name)) continue;
                try binding.validate(arena, args);
                break;
            } else try (@import("registry.zig").Binding{ .name = ext.name, .version = ext.version }).validate(arena, args);
            var replacement = action;
            replacement.external.arguments = try arena.dupe(u8, args);
            return replacement;
        }
        return decodeAction(arena, .{ .name = @tagName(action), .arguments = args });
    }

    fn currentAction(self: *Thread) Action {
        if (self.script) |script| return script.pending.?.action;
        return self.actions[self.next - 1];
    }

    fn invocation(self: *Thread, action: Action) Invocation {
        return .{ .ticket = self.ticket(), .action = action, .parent = if (self.script) |script| script.parent.operation else null };
    }

    fn lookupHistory(self: *Thread, arena: Allocator, action: Action) !Result {
        const history = @import("history.zig");
        // Exclude the requesting call itself, including its script source.
        const messages = self.history.items[0 .. self.history.items.len - 1];
        if (action == .read) {
            const r = action.read;
            if (std.mem.startsWith(u8, r.path, "blob://")) {
                if (!self.options.image_input) return error.ImageInputUnsupported;
                if (r.offset != 1 or r.limit != 2000) return error.ImageRangeUnsupported;
                return .{ .outcome = .ok, .image = try history.attachmentWithIds(self.history_ids, messages, r.path) };
            }
            return .{ .outcome = .ok, .text = try history.readWithIds(self.history_ids, arena, messages, r.path) };
        }
        const query = try std.json.parseFromSliceLeaky(struct { query: []const u8, offset: u64 = 0, limit: usize = 10 }, arena, action.external.arguments, .{});
        return .{ .outcome = .ok, .text = try history.searchWithIds(self.history_ids, arena, messages, query.query, query.offset, query.limit) };
    }

    fn dispatch(self: *Thread, action: Action) Allocator.Error!Effect {
        if ((action == .read and @import("history.zig").internal(action.read.path)) or
            (action == .external and std.mem.eql(u8, action.external.name, "history.search")))
        {
            var scratch = std.heap.ArenaAllocator.init(self.gpa);
            defer scratch.deinit();
            const value = self.lookupHistory(scratch.allocator(), action) catch |err| blk: {
                if (err == error.OutOfMemory) return error.OutOfMemory;
                break :blk Result{ .outcome = .failed, .text = @errorName(err) };
            };
            if (self.options.after_tool_call.matches(action)) {
                const owned = self.copyResult(value) catch |err| return self.scriptFailure(err);
                return self.awaitDisplay(owned);
            }
            if (self.script != null) return self.complete(value);
            return self.complete(self.copyResult(value) catch |err| return self.scriptFailure(err));
        }
        if (action == .execute) {
            self.script = Script.start(self.batchArena(), self.ticket(), self.options, action.execute.code, self.now_ms) catch |err| return self.scriptFailure(err);
            return self.advance();
        }
        self.phase = .tool;
        return .{ .invoke_tool = self.invocation(action) };
    }

    fn awaitDisplay(self: *Thread, owned: Result) Effect {
        self.actual = owned;
        self.phase = .after;
        return self.resumeAfter().?;
    }

    fn finishScript(self: *Thread, owned: Result) ?Effect {
        if (self.options.after_tool_call.matches(self.actions[self.next - 1])) {
            if (self.script) |script| self.attempt = script.parent.attempt;
            self.script = null;
            return self.awaitDisplay(owned);
        }
        self.record(owned);
        return null;
    }

    fn scriptFailure(self: *Thread, err: anyerror) Allocator.Error!Effect {
        if (err == error.OutOfMemory) return error.OutOfMemory;
        return self.finishScript(.{ .outcome = .failed, .rejection = .script_failed, .text = try self.gpa.dupe(u8, @errorName(err)) }) orelse self.advance();
    }

    fn complete(self: *Thread, result: Result) Allocator.Error!Effect {
        if (self.script) |script| {
            script.settle(self.batchArena(), result, null) catch |err| return self.scriptFailure(err);
        } else self.record(result);
        return self.advance();
    }

    fn parallelCall(self: *Thread, slot: Slot) Invocation {
        return .{ .ticket = slot.ticket, .action = slot.action, .parent = if (self.script) |script| script.parent.operation else null };
    }

    fn beginParallel(self: *Thread, slots: []Slot) Effect {
        self.parallel = slots;
        self.phase = .parallel;
        for (slots, 0..) |*slot, i| {
            self.operation += 1;
            self.attempt = 1;
            slot.ticket = self.ticket();
            const call = self.parallelCall(slot.*);
            const effect: Effect = if (self.options.before_tool_call.matches(slot.action)) .{ .run_hook = call } else .{ .invoke_tool = call };
            slot.stage = if (self.options.before_tool_call.matches(slot.action)) .hook else .tool;
            self.effects[i] = effect;
        }
        self.batch_count = slots.len;
        return self.effects[0];
    }

    fn finishSlot(self: *Thread, slot: *Slot, value: Result, display: ?[]const u8) !void {
        if (self.script) |script| {
            try script.deliver(self.batchArena(), slot.pending.?, value, display);
            slot.result = null;
        } else {
            var saved = value;
            if (display) |text| saved.text = try self.batchArena().dupe(u8, text);
            slot.result = saved;
        }
        slot.stage = .done;
    }

    fn copyOutputPath(a: Allocator, path: []const u8) ![]const u8 {
        if (path.len == 0 or path.len > 4096 or std.mem.findScalar(u8, path, 0) != null or !std.unicode.utf8ValidateSlice(path)) return error.InvalidPath;
        return a.dupe(u8, path);
    }

    fn saveSlotResult(self: *Thread, value: Result) !Result {
        if (value.text.len > 1024 * 1024) return error.OutputLimit;
        var result = value;
        if (value.image) |image| {
            if (!self.options.image_input) return .{ .outcome = .failed, .rejection = .disabled };
            const checked = try model.Image.inspect(image.data) orelse return error.InvalidImage;
            result.image = checked;
            result.image.?.data = try self.batchArena().dupe(u8, image.data);
        }
        if (value.output_path) |p| result.output_path = try copyOutputPath(self.batchArena(), p);
        result.text = try self.batchArena().dupe(u8, value.text);
        return result;
    }

    fn flushParallel(self: *Thread, cancelled: bool) ![]const Effect {
        if (self.script == null) {
            for (self.parallel, 0..) |slot, i| {
                const result = try self.copyResult(slot.result orelse Result{ .outcome = .cancelled });
                self.history.appendAssumeCapacity(.{ .call = .{ .id = slot.ticket.operation, .action = slot.action, .origin = if (self.origins.len != 0) self.origins[i] else null } });
                self.history.appendAssumeCapacity(.{ .result = .{ .id = slot.ticket.operation, .value = result, .batch_end = i + 1 == self.parallel.len } });
            }
        } else if (cancelled) self.record(.{ .outcome = .cancelled });
        self.parallel = &.{};
        if (cancelled) {
            self.cancelRemaining();
            return self.one(self.finish(.cancelled, ""));
        }
        return self.one(try self.advance());
    }

    // A resource failure is terminal for this script. Outstanding parallel
    // work is read-only and can be revoked without mutation reconciliation.
    fn abortParallelScript(self: *Thread, err: anyerror, completed: Ticket) Allocator.Error![]const Effect {
        const slots = self.parallel;
        self.parallel = &.{};
        const n = self.one(try self.scriptFailure(err)).len;
        var revoked: [model.Builder.max_calls]Ticket = undefined;
        var count: usize = 0;
        for (slots) |slot| {
            if (slot.stage == .done or std.meta.eql(completed, slot.ticket)) continue;
            revoked[count] = slot.ticket;
            count += 1;
        }
        std.mem.copyBackwards(Effect, self.effects[count..][0..n], self.effects[0..n]);
        for (revoked[0..count], 0..) |ticket_id, i| self.effects[i] = .{ .cancel_operation = ticket_id };
        return self.effects[0 .. count + n];
    }

    fn parallelStep(self: *Thread, event: Event) ![]const Effect {
        const match = switch (event.data) {
            .tool_result => |r| r.ticket,
            .hook_resolved => |r| r.ticket,
            .transformed => |r| r.ticket,
            .cancel => |turn| blk: {
                if (turn != self.ticket().turn) return &.{};
                break :blk null;
            },
            .tools_changed => null,
            else => return &.{},
        };
        try self.history.ensureUnusedCapacity(self.gpa, 2 * self.parallel.len + 2 * (self.actions.len - self.next) + (self.receipts.items.len - self.consumed));
        // A single configuration change can settle multiple queued calls.
        // Keep the previous stages and payloads until the entire batch can
        // be published. Script settlements append into the batch arena.
        if (self.parallel.len > model.Builder.max_calls) return error.Corrupt;
        const Previous = struct { stage: @FieldType(Slot, "stage"), result: ?Result };
        var previous: [model.Builder.max_calls]Previous = undefined;
        for (self.parallel, 0..) |slot, i| previous[i] = .{ .stage = slot.stage, .result = slot.result };
        const slots = self.parallel;
        errdefer {
            for (slots, 0..) |*slot, i| {
                slot.stage = previous[i].stage;
                slot.result = previous[i].result;
            }
        }
        var revoked: [max_effects]Ticket = undefined;
        var count: usize = 0;
        const cancelling = event.data == .cancel;
        if (event.data == .tools_changed) self.options.tools = event.data.tools_changed;
        for (self.parallel) |*slot| {
            if (slot.stage == .done) continue;
            if (match) |id| if (!std.meta.eql(id, slot.ticket)) continue;
            switch (event.data) {
                .cancel, .tools_changed => {
                    if (!cancelling and (slot.stage != .hook or (self.options.tools.contains(slot.action) and (self.script == null or self.options.tools.execute)))) continue;
                    revoked[count] = slot.ticket;
                    count += 1;
                    if (cancelling) {
                        if (slot.stage == .after) slot.result = cancelledDisplay(slot.result.?);
                        slot.stage = .done;
                    } else try self.finishSlot(slot, .{ .outcome = .failed, .rejection = .disabled }, null);
                },
                .hook_resolved => |r| {
                    if (slot.stage != .hook) return &.{};
                    if (r.outcome == .proceed and self.options.tools.contains(slot.action)) {
                        if (r.arguments) |args| {
                            if (slot.ticket.attempt >= 16) return error.RewriteLimit;
                            const replacement = try self.rewritten(slot.action, args);
                            if (!replacement.parallelSafe()) return error.UnsupportedRewrite;
                            slot.action = replacement;
                            if (slot.pending) |*pending_call| pending_call.action = replacement;
                            slot.ticket.attempt += 1;
                            return self.one(.{ .run_hook = self.parallelCall(slot.*) });
                        }
                        slot.stage = .tool;
                        return self.one(.{ .invoke_tool = self.parallelCall(slot.*) });
                    }
                    try self.finishSlot(slot, .{ .outcome = .failed, .rejection = if (r.outcome == .failed) .hook_failed else .skipped }, null);
                },
                .tool_result => |r| {
                    if (slot.stage != .tool) return &.{};
                    const actual = try self.saveSlotResult(r.value);
                    if (self.options.after_tool_call.matches(slot.action)) {
                        slot.stage = .after;
                        slot.result = actual;
                        return self.one(.{ .run_after = .{ .call = self.parallelCall(slot.*), .value = actual } });
                    }
                    try self.finishSlot(slot, actual, null);
                },
                .transformed => |r| {
                    if (slot.stage != .after) return &.{};
                    const display = r.text orelse "Result transformation failed";
                    if (display.len > 65536) return error.OutputLimit;
                    try self.finishSlot(slot, slot.result.?, display);
                },
                else => unreachable,
            }
        }
        var n: usize = 0;
        for (self.parallel) |slot| {
            if (slot.stage != .done) break;
        } else n = (try self.flushParallel(cancelling)).len;
        if (count + n > self.effects.len) return error.BatchTooLarge;
        if (count != 0) {
            std.mem.copyBackwards(Effect, self.effects[count..][0..n], self.effects[0..n]);
            for (revoked[0..count], 0..) |id, i| self.effects[i] = .{ .cancel_operation = id };
        }
        return self.effects[0 .. count + n];
    }

    fn advance(self: *Thread) Allocator.Error!Effect {
        while (self.script != null or self.next < self.actions.len) {
            const action = if (self.script) |script| child: {
                if (!self.options.tools.execute) {
                    self.dropMachine();
                    return self.scriptFailure(error.ScriptDisabled);
                }
                const suspended = self.phase == .timer;
                if (suspended) self.phase = .tool;
                const progress = script.next(self.gpa, self.batchArena(), suspended, &self.machine) catch |err| return self.scriptFailure(err);
                switch (progress) {
                    .yielded => {
                        self.phase = .timer;
                        return .{ .schedule_timer = self.timer() };
                    },
                    .end => |result| return self.finishScript(result) orelse continue,
                    .batch => |children| {
                        const slots = self.batchArena().alloc(Slot, children.len) catch |err| return self.scriptFailure(err);
                        for (children, slots) |pending_call, *slot| {
                            if (!self.options.tools.contains(pending_call.action)) return self.scriptFailure(error.ToolDisabled);
                            slot.* = .{ .action = pending_call.action, .pending = pending_call, .stage = .hook, .ticket = undefined };
                        }
                        return self.beginParallel(slots);
                    },
                    .child => |child_action| {
                        self.operation += 1;
                        self.attempt = 1;
                        break :child child_action;
                    },
                }
            } else self.beginCall();
            if (action == .invalid) {
                const rejected: Result = .{ .outcome = .failed, .rejection = .invalid_arguments, .text = action.invalid.reason };
                if (self.script) |script| {
                    script.settle(self.batchArena(), rejected, null) catch |err| return self.scriptFailure(err);
                } else {
                    var owned = rejected;
                    owned.text = try self.gpa.dupe(u8, rejected.text);
                    self.record(owned);
                }
                continue;
            }
            if (!self.options.tools.contains(action)) {
                if (self.script != null) return self.complete(.{ .outcome = .failed, .rejection = .disabled });
                self.record(.{ .outcome = .failed, .rejection = .disabled });
                continue;
            }
            if (self.options.before_tool_call.matches(action)) {
                self.phase = .hook;
                return .{ .run_hook = self.invocation(action) };
            }
            return self.dispatch(action);
        }
        return self.request();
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
        _ = try std.math.add(u64, self.operation, response.calls.len * (1 + @import("codemode.zig").max_calls) + 1);
        var arena = std.heap.ArenaAllocator.init(self.gpa);
        var transferred = false;
        errdefer if (!transferred) arena.deinit();
        const alloc = arena.allocator();
        if (response.origins.len != 0 and response.origins.len != response.calls.len) return error.InvalidOrigin;
        const origins = try alloc.alloc(model.Origin, response.origins.len);
        for (origins, response.origins) |*dst, src| {
            dst.* = try src.copy(alloc);
            dst.binding = self.options.provider_identity;
        }
        const actions = try alloc.alloc(Action, response.calls.len);
        for (response.calls, actions) |call, *action| {
            action.* = try admitCall(alloc, call);
        }
        const concurrent = actions.len > 1 and for (actions) |action| {
            if (!action.parallelSafe() or !self.options.tools.contains(action)) break false;
        } else true;
        const slots = try alloc.alloc(Slot, if (concurrent) actions.len else 0);
        const text = try alloc.dupe(u8, response.text);
        if (response.refused and actions.len != 0) return error.Refused;
        const reply = if (response.items.len == 0) null else try model.Reply.copy(alloc, self.options.provider_identity, text, response.items);
        try self.history.ensureUnusedCapacity(self.gpa, actions.len * 2 + 1 + (self.receipts.items.len - self.consumed));
        try self.batches.append(self.gpa, arena);
        transferred = true;
        self.context_state.observe(self.history.items.len, response);
        self.actions = actions;
        self.origins = origins;
        self.next = 0;
        if (reply) |value| {
            self.history.appendAssumeCapacity(.{ .reply = value });
        } else if (text.len != 0) self.history.appendAssumeCapacity(.{ .assistant = text });
        if (concurrent) {
            for (slots, actions) |*slot, action| slot.* = .{ .ticket = undefined, .stage = .hook, .action = action };
            self.next = actions.len;
            return self.one(self.beginParallel(slots));
        }
        if (actions.len > 0) return self.one(try self.advance());
        if (self.consumed < self.receipts.items.len) return self.one(self.request());
        return self.one(self.finish(.ok, text));
    }
};

/// Only a finalized, syntactically valid call can become a paired rejection.
/// Host hook rewrites use decodeAction directly and can retry the same hook.
pub fn admitCall(arena: Allocator, call: model.Call) !Action {
    return decodeAction(arena, call) catch |err| {
        if (err == error.OutOfMemory or err == error.UnsupportedTool) return err;
        if (!try std.json.validate(arena, call.arguments)) return error.InvalidArguments;
        return invalidCall(arena, call, err);
    };
}

pub fn invalidCall(arena: Allocator, call: model.Call, err: anyerror) !Action {
    if (err == error.OutOfMemory) return error.OutOfMemory;
    return .{ .invalid = .{
        .name = try arena.dupe(u8, call.name),
        .arguments = try arena.dupe(u8, call.arguments),
        .reason = try std.fmt.allocPrint(arena, "Invalid arguments for {s} ({s}). Check the tool schema and retry.", .{ call.name, @errorName(err) }),
    } };
}

// Built-ins have flat object schemas. Reject nested values before allocating
// a JSON tree and prevent implicit string-to-integer and array-to-byte coercions.
fn parseArgs(comptime Args: type, alloc: Allocator, raw: []const u8) !Args {
    var scanner = std.json.Scanner.initCompleteInput(alloc, raw);
    defer scanner.deinit();
    var tokens: usize = 0;
    while (true) {
        switch (try scanner.next()) {
            .end_of_document => break,
            .object_begin, .array_begin => if (scanner.stackHeight() > 1) return error.InvalidArguments,
            .string, .number, .true, .false, .null => tokens += 1,
            else => {},
        }
        if (tokens > 64) return error.InvalidArguments;
    }
    const obj = try std.json.parseFromSliceLeaky(std.json.Value, alloc, raw, .{ .allocate = .alloc_always });
    if (obj != .object) return error.ExpectedObject;
    const fields = @typeInfo(Args).@"struct";
    inline for (fields.field_names, fields.field_types) |key, Field| {
        if (obj.object.get(key)) |v| {
            if (Field == []const u8) {
                if (v != .string) return error.ExpectedString;
            } else if (Field == bool) {
                if (v != .bool) return error.ExpectedBoolean;
            } else if (v != .integer and v != .number_string) return error.ExpectedInteger;
        }
    }
    return std.json.parseFromValueLeaky(Args, alloc, obj, .{});
}

pub fn decodeAction(alloc: Allocator, call: model.Call) !Action {
    var action: Action = undefined;
    inline for (@typeInfo(Action).@"union".field_names, @typeInfo(Action).@"union".field_types) |name, Args| {
        if (comptime !@hasField(ToolSet, name)) continue;
        if (std.mem.eql(u8, call.name, name)) {
            const args = try parseArgs(Args, alloc, call.arguments);
            action = @unionInit(Action, name, args);
            break;
        }
    } else return error.UnsupportedTool;
    switch (action) {
        .external, .invalid => unreachable,
        .execute => |script| if (script.code.len > @import("codemode.zig").max_output) return error.ScriptLimit,
        .shell => |cmd| try cmd.validate(),
        inline else => |args| {
            if (args.path.len == 0 or std.mem.findScalar(u8, args.path, 0) != null) return error.InvalidPath;
            if (@TypeOf(args) == Edit and args.version == 0) return error.InvalidVersion;
            if (@TypeOf(args) == Read and (args.offset == 0 or args.limit == 0 or args.limit > 2000)) return error.InvalidRange;
            if (@TypeOf(args) == Grep or @TypeOf(args) == Glob) {
                if (args.limit == 0 or args.limit > 200 or args.pattern.len == 0 or args.pattern.len > 1024)
                    return error.InvalidSearch;
            }
        },
    }
    return action;
}
