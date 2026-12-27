//! RFC-0001..0004 Thread runtime entity.
//! One state machine driven by `step(Delivery)` and high-level operations.
//! Normal execution and recovery share the same pure `apply(PersistedEvent)`.
const std = @import("std");
const ids = @import("ids.zig");
const ev = @import("events.zig");
const model_mod = @import("model.zig");
const registry = @import("registry.zig");
const codemode = @import("codemode.zig");
const Script = @import("script.zig").Script;
const history_mod = @import("history.zig");
const blobs_mod = @import("blobs.zig");
const Allocator = std.mem.Allocator;

pub const ThreadId = ids.ThreadId;
pub const InputId = ids.InputId;
pub const TurnId = ids.TurnId;
pub const OperationId = ids.OperationId;
pub const Ticket = ids.Ticket;
pub const FileVersion = ids.FileVersion;
pub const WriteCondition = ids.WriteCondition;
pub const Digest = ids.Digest;
pub const HexDigest = ids.HexDigest;
pub const DecimalU64 = ids.DecimalU64;

pub const Input = ev.Input;
pub const Read = ev.Read;
pub const Write = ev.Write;
pub const Edit = ev.Edit;
pub const Grep = ev.Grep;
pub const Glob = ev.Glob;
pub const Shell = ev.Shell;
pub const Action = ev.Action;
pub const ToolSet = ev.ToolSet;
pub const HookScope = ev.HookScope;
pub const HookStage = ev.HookStage;
pub const HookOutcome = ev.HookOutcome;
pub const Outcome = ev.Outcome;
pub const Rejection = ev.Rejection;
pub const Result = ev.Result;
pub const Message = ev.Message;
pub const Failure = ev.Failure;
pub const Status = ev.Status;
pub const Phase = ev.Phase;
pub const Source = ev.Source;
pub const Receipt = ev.Receipt;
pub const Retry = ev.Retry;
pub const PersistedEvent = ev.PersistedEvent;
pub const EventData = ev.EventData;
pub const PublicEvent = ev.PublicEvent;
pub const Checkpoint = ev.Checkpoint;
pub const ShellLogRecord = ev.ShellLogRecord;

pub const Observer = struct {
    context: ?*anyopaque = null,
    onEvent: *const fn (?*anyopaque, PublicEvent) void,
};

pub const Options = struct {
    /// Required Model carrying its own Provider binding and capabilities.
    model: model_mod.Model = .{},
    /// Optional Workspace capability ceiling. Null hides all workspace tools.
    workspace: ?ToolSet = .{},
    /// Optional Store durability mode. False confirms commits immediately in memory.
    durable: bool = false,
    seed: u32 = 1,
    bindings: []const registry.Binding = &.{},
    /// Immutable host external tool names borrowed for the lifetime of this Thread.
    external: []const []const u8 = &.{},
    before_tool_call: HookScope = .none,
    after_tool_call: HookScope = .none,
    /// Dynamic tool subset enabled at creation (intersected with workspace ceiling).
    tools: ToolSet = .{},
    observer: ?Observer = null,

    pub fn effectiveTools(self: Options) ToolSet {
        if (!self.model.capabilities.tools) return ToolSet.none;
        if (self.workspace) |ceiling| {
            return ceiling.intersect(self.tools);
        }
        // Without a Workspace, hide all six workspace tools; keep execute only
        // if external tools are registered and execute is enabled.
        var t = ToolSet.none;
        t.execute = self.tools.execute and (self.bindings.len > 0 or self.external.len > 0);
        return t;
    }
};

pub const Configuration = struct {
    tools: ?ToolSet = null,
    model: ?model_mod.Model = null,
};

pub const ModelFailure = struct {
    ticket: Ticket,
    reason: Failure,
    usage: model_mod.Usage = .{},
    retry_after_ms: u64 = 0,
};

pub const TimerKind = enum { retry, script };
pub const Timer = struct {
    ticket: Ticket,
    kind: TimerKind,
    due_ms: u64 = 0,
    jobs: u16 = 0,
};

pub const Invocation = struct {
    ticket: Ticket,
    action: Action,
    parent: ?OperationId = null,
    reconcile: bool = false,
};

pub const CommitAck = struct {
    ticket: Ticket,
    expected_seq: u64,
    end_seq: u64,
    digest: Digest,
};

pub const CommitFailure = struct {
    ticket: Ticket,
    outcome: enum { unpublished, unknown },
};

pub const LoadTarget = union(enum) {
    head,
    checkpoint,
    batches: struct { from_seq: u64, up_to_seq: u64 },
    receipt: struct { input: InputId, up_to_seq: u64 },
    blob: Digest,
};

pub const StoreHead = struct {
    seq: u64,
    last_digest: ?Digest = null,
    prefix_digest: Digest = @splat(0),
};

pub const LoadedReceipt = struct {
    input: InputId,
    turn: TurnId,
    text: []const u8,
    pipe_offset: ?u32 = null,
    seq: u64,
};

pub const LoadResult = struct {
    ticket: Ticket,
    result: union(enum) {
        head: StoreHead,
        checkpoint: []const u8,
        batches: struct { head_seq: u64, lines: []const []const u8 },
        receipt: struct { head_seq: u64, entry: ?LoadedReceipt },
        blob: []const u8,
        missing,
        expired,
        failed,
        corrupt,
    },
};

pub const Command = union(enum) {
    prompt: Input,
    cancel: TurnId,
    configure: Configuration,
    compact,
};

pub const HostResult = union(enum) {
    model_stream: struct { ticket: Ticket, sequence: u32, event: model_mod.StreamEvent },
    model_response: struct { ticket: Ticket, value: model_mod.Response },
    model_failed: ModelFailure,
    tool_progress: struct { ticket: Ticket, text: []const u8 },
    tool_result: struct { ticket: Ticket, value: Result, shell_log: ?ShellLogRecord = null },
    hook_resolved: struct { ticket: Ticket, outcome: HookOutcome, arguments: ?[]const u8 = null },
    transformed: struct { ticket: Ticket, text: ?[]const u8 },
    timer_fired: Timer,
    committed: CommitAck,
    commit_failed: CommitFailure,
    loaded: LoadResult,
};

pub const Delivery = struct {
    now_ms: u64,
    data: union(enum) {
        command: Command,
        result: HostResult,
    },
};

pub const ModelRequestEffect = struct {
    ticket: Ticket,
    purpose: model_mod.Purpose = .conversation,
    messages: []const Message,
    tools: ToolSet,
    model: model_mod.Model,
    config_revision: u64,
};

pub const HookEffect = struct {
    call: Invocation,
    stage: HookStage,
    actual: ?Result = null,
};

pub const CommitEffect = struct {
    ticket: Ticket,
    expected_seq: u64,
    end_seq: u64,
    digest: Digest,
    jsonl: []const u8,
    blobs: []const ev.BlobEntry = &.{},
};

pub const LoadEffect = struct {
    ticket: Ticket,
    target: LoadTarget,
};

pub const Effect = union(enum) {
    emit: PublicEvent,
    model: ModelRequestEffect,
    tool: Invocation,
    hook: HookEffect,
    load: LoadEffect,
    commit: CommitEffect,
    timer: Timer,
    cancel: Ticket,
};

pub const max_effects = 256;

pub const Slot = struct {
    result_seq: DecimalU64 = .{ .value = 0 },
    ticket: Ticket,
    action: Action,
    stage: enum { hook, tool, after, done },
    result: ?Result = null,
    pending: ?Script.Pending = null,
};

const PendingCommit = struct {
    ticket: Ticket,
    expected_seq: u64,
    end_seq: u64,
    digest: Digest,
    jsonl: []u8,
    blobs_arena: std.heap.ArenaAllocator,
    blobs: []const ev.BlobEntry,
    events_arena: std.heap.ArenaAllocator,
    /// Events that have NOT yet been applied to `Thread` live state (committed on ack).
    pending_events: []const PersistedEvent,
    /// Public projections to emit once committed.
    public_events: []const PublicEvent,
    /// Cancellations to emit once committed.
    cancels: []const Ticket = &.{},
    /// Count of already-applied uncommitted read-only events included at the start of this batch.
    staged_prefix_count: usize,
    /// Last committed status before this commit started.
    committed_status: Status,
    storage_blocked: bool = false,
    probe_ticket: ?Ticket = null,

    fn deinit(self: *PendingCommit, gpa: Allocator) void {
        gpa.free(self.jsonl);
        self.blobs_arena.deinit();
        self.events_arena.deinit();
    }
};

const PendingLookup = struct {
    ticket: Ticket,
    input: Input,
    text_copy: []u8,
    up_to_seq: u64,

    fn deinit(self: *PendingLookup, gpa: Allocator) void {
        gpa.free(self.text_copy);
    }
};

const StagedEvent = struct {
    arena: std.heap.ArenaAllocator,
    event: PersistedEvent,
};

pub const Thread = struct {
    gpa: Allocator,
    id: ThreadId,
    options: Options,
    model_arena: std.heap.ArenaAllocator,
    active_model: model_mod.Model,
    next_model: ?model_mod.Model = null,
    active_tools: ToolSet,
    config_revision: u64 = 0,

    // Sequence & durability tracking
    omitted_through: usize = 0,
    committed_seq: u64 = 0,
    applied_seq: u64 = 0,
    prefix_digest: Digest = @splat(0),
    pending_commit: ?PendingCommit = null,
    pending_lookup: ?PendingLookup = null,
    /// Staged uncommitted read-only events already applied to working state.
    staged: std.ArrayList(StagedEvent) = .empty,
    /// In-memory blob cache for binary attachments referenced by current events.
    blob_store: blobs_mod.Store = .{},

    // Execution state
    compacting: bool = false,
    restored: bool = false,
    restore_required: bool = false,
    driving: bool = false,
    cancelling: bool = false,
    retry: Retry = .{},
    attempt: u32 = 1,
    max_input_id: u64 = 0,
    turn: u64 = 0,
    operation: u64 = 0,
    phase: Phase = .idle,
    now_ms: u64 = 0,
    dispatched_mutation: bool = false,
    expected_file_digest: ?Digest = null,

    // Context & History
    context_state: @import("compaction.zig").State = .{},
    history_ids: ev.HistoryIds = .{},
    locations: std.ArrayList(ev.Location) = .empty,
    covered_event: u64 = 0,
    response_seq: u64 = 0,
    history: std.ArrayList(Message) = .empty,
    inherited: std.AutoHashMapUnmanaged(usize, Source) = .empty,
    receipts: std.ArrayList(Receipt) = .empty,
    consumed: usize = 0,
    queued_ids: std.ArrayList(InputId) = .empty,
    batches: std.ArrayList(std.heap.ArenaAllocator) = .empty,
    actions: []const Action = &.{},
    origins: []const model_mod.Origin = &.{},
    next: usize = 0,
    parallel: []Slot = &.{},
    actual: ?Result = null,
    script: ?*Script = null,
    machine: ?*codemode.Machine = null,
    next_fragment: u32 = 0,
    stream_assembler: ?*model_mod.StreamAssembler = null,
    shell_logs: std.ArrayList(ShellLogRecord) = .empty,
    attempts: std.ArrayList(AttemptRecord) = .empty,

    // Scratch output effect buffer borrowed until next step/deinit
    effects: std.ArrayList(Effect) = .empty,
    effect_arena: std.heap.ArenaAllocator,
    /// Internal counter for storage/probe tickets (isolated from business OperationIds).
    internal_op: u64 = 1 << 60,

    pub const AttemptRecord = struct {
        ticket: Ticket,
        purpose: model_mod.Purpose = .conversation,
        chunk: ?usize = null,
        failure: ?Failure = null,
        usage: model_mod.Usage = .{},
    };

    pub fn init(gpa: Allocator, id: ThreadId) !Thread {
        return initWithOptions(gpa, id, .{});
    }

    pub fn initWithOptions(gpa: Allocator, id: ThreadId, options: Options) !Thread {
        try options.model.validate();
        var model_arena = std.heap.ArenaAllocator.init(gpa);
        errdefer model_arena.deinit();
        const copied_model = try options.model.copy(model_arena.allocator());
        var owned_options = options;
        owned_options.model = copied_model;
        return .{
            .gpa = gpa,
            .id = id,
            .options = owned_options,
            .model_arena = model_arena,
            .active_model = copied_model,
            .active_tools = options.effectiveTools(),
            .effect_arena = std.heap.ArenaAllocator.init(gpa),
        };
    }

    pub fn deinit(self: *Thread) void {
        self.dropMachine();
        self.dropAssembler();
        if (self.pending_commit) |*pc| pc.deinit(self.gpa);
        if (self.pending_lookup) |*pl| pl.deinit(self.gpa);
        for (self.staged.items) |*s| s.arena.deinit();
        self.staged.deinit(self.gpa);
        if (self.actual) |value| self.freeResult(value);
        for (self.receipts.items) |r| self.gpa.free(r.input.text);
        for (self.history.items) |m| switch (m) {
            .result => |r| self.freeResult(r.value),
            else => {},
        };
        for (self.batches.items) |batch| batch.deinit();
        self.batches.deinit(self.gpa);
        self.history.deinit(self.gpa);
        self.locations.deinit(self.gpa);
        self.inherited.deinit(self.gpa);
        self.receipts.deinit(self.gpa);
        self.queued_ids.deinit(self.gpa);
        self.shell_logs.deinit(self.gpa);
        self.attempts.deinit(self.gpa);
        self.blob_store.deinit(self.gpa);
        self.model_arena.deinit();
        self.effect_arena.deinit();
    }

    fn dropMachine(self: *Thread) void {
        if (self.machine) |m| m.destroy(self.gpa);
        self.machine = null;
    }

    fn dropAssembler(self: *Thread) void {
        if (self.stream_assembler) |a| {
            a.deinit(self.gpa);
            self.gpa.destroy(a);
        }
        self.stream_assembler = null;
        self.next_fragment = 0;
    }

    fn freeResult(self: *Thread, value: Result) void {
        self.gpa.free(value.text);
        if (value.output_path) |p| self.gpa.free(p);
        if (value.image) |image| self.gpa.free(image.data);
    }

    /// Public Thread status: idle, running, or waiting (RFC-0001).
    pub fn status(self: *const Thread) Status {
        if (self.restore_required) return .waiting;
        if (self.pending_commit) |pc| {
            if (pc.storage_blocked) return .waiting;
            return pc.committed_status;
        }
        if (self.pending_lookup != null) return .running;
        if (self.compacting) return .running;
        return self.liveStatus();
    }

    fn liveStatus(self: *const Thread) Status {
        return switch (self.phase) {
            .idle => .idle,
            .parallel => blk: {
                for (self.parallel) |slot| if (slot.stage == .hook) break :blk .waiting;
                break :blk .running;
            },
            .hook, .uncertain, .resolving_mutation => .waiting,
            .timer => .running,
            else => .running,
        };
    }

    pub fn activeTurn(self: *const Thread) ?TurnId {
        if (self.phase == .idle) return null;
        return TurnId.fromU64(self.turn);
    }

    pub fn ticket(self: *const Thread) Ticket {
        const op: OperationId = if (self.phase == .after and self.actual != null and self.script == null and self.history.items.len > 0 and self.history.getLast() == .call)
            self.history.getLast().call.id
        else
            OperationId.fromU64(self.operation);
        return .{ .thread = self.id, .operation = op, .attempt = self.attempt };
    }

    fn nextInternalTicket(self: *Thread) !Ticket {
        self.internal_op = try std.math.add(u64, self.internal_op, 1);
        return .{ .thread = self.id, .operation = OperationId.fromU64(self.internal_op), .attempt = 1 };
    }

    pub fn isUnprocessed(self: *const Thread, index: usize) bool {
        return index < self.consumed and self.receipts.items[index].position == 0;
    }

    pub fn inputTurn(self: *const Thread, seq: usize, input: InputId, receipt_idx: *usize) !TurnId {
        if (self.inherited.get(seq)) |source| return source.turn;
        while (receipt_idx.* < self.consumed) {
            const r = self.receipts.items[receipt_idx.*];
            receipt_idx.* += 1;
            if (r.position == seq and r.input.id == input) return r.turn;
        }
        return error.MissingReceipt;
    }

    // -------------------------------------------------------------------------
    // High-level RFC-0001 operations (all delegate to unified `step`)
    // -------------------------------------------------------------------------

    pub fn prompt(self: *Thread, now_ms: u64, input: Input) ![]const Effect {
        return self.step(.{ .now_ms = now_ms, .data = .{ .command = .{ .prompt = input } } });
    }

    pub fn cancel(self: *Thread, now_ms: u64, turn_id: TurnId) ![]const Effect {
        return self.step(.{ .now_ms = now_ms, .data = .{ .command = .{ .cancel = turn_id } } });
    }

    pub fn configure(self: *Thread, now_ms: u64, patch: Configuration) ![]const Effect {
        return self.step(.{ .now_ms = now_ms, .data = .{ .command = .{ .configure = patch } } });
    }

    pub fn compact(self: *Thread, now_ms: u64) ![]const Effect {
        return self.step(.{ .now_ms = now_ms, .data = .{ .command = .compact } });
    }

    // -------------------------------------------------------------------------
    // Unified `apply(PersistedEvent)` — shared by live execution and recovery
    // -------------------------------------------------------------------------

    /// Pure deterministic state transition from one persisted Event.
    /// Does NO I/O, NO model calls, NO tool execution, NO recursive events.
    pub fn apply(self: *Thread, event: PersistedEvent) !void {
        const expected = try std.math.add(u64, self.applied_seq, 1);
        if (event.seq.value != expected) return error.InvalidSequence;
        // A direct call may already be staged in history. Its first event
        // supplies its location, just as it does during journal replay.
        const old_len = self.locations.items.len;
        const prior_slots = self.parallel;
        if (old_len > self.history.items.len) return error.Corrupt;
        const reserve: usize = switch (event.data) {
            .request_prepared => |req| req.inputs.len,
            .tool_finished => @max(2, self.parallel.len * 2),
            .model_response, .hook_requested, .tool_intent, .script_checkpoint, .inherited => 1,
            else => 0,
        };
        try self.locations.ensureUnusedCapacity(self.gpa, self.history.items.len - old_len + reserve);
        self.now_ms = event.now_ms.value;
        switch (event.data) {
            .input_accepted => |acc| {
                // A redelivery returns its receipt without appending an event.
                if (acc.input.toU64() <= self.max_input_id) return error.InvalidSequence;
                try self.receipts.ensureUnusedCapacity(self.gpa, 1);
                if (!acc.started_turn) try self.queued_ids.ensureUnusedCapacity(self.gpa, 1);
                const text_copy = try self.gpa.dupe(u8, acc.text);
                self.max_input_id = acc.input.toU64();
                self.receipts.appendAssumeCapacity(.{
                    .input = .{ .id = acc.input, .text = text_copy, .pipe_offset = acc.pipe_offset },
                    .turn = acc.turn,
                    .seq = event.seq.value,
                    .position = 0,
                });
                if (acc.started_turn) {
                    self.turn = acc.turn.toU64();
                    self.retry = .{};
                    self.cancelling = false;
                } else {
                    self.queued_ids.appendAssumeCapacity(acc.input);
                }
            },
            .request_prepared => |req| {
                self.operation = @max(self.operation, req.operation.toU64());
                if (req.purpose == .conversation) {
                    // Full replay starts with today's host options. Historical replies
                    // must instead retain the binding that issued their request.
                    self.activateNextModel();
                    if (!model_mod.Model.sameBinding(self.active_model, req.model)) {
                        self.active_model = try req.model.copy(self.model_arena.allocator());
                        self.context_state.measurement = null;
                    }
                    try self.history.ensureUnusedCapacity(self.gpa, req.inputs.len);
                    for (req.inputs) |in_id| {
                        for (self.receipts.items[self.consumed..]) |*r| {
                            if (r.input.id == in_id and r.position == 0) {
                                self.history.appendAssumeCapacity(.{ .user = r.input });
                                r.position = self.history.items.len;
                                break;
                            }
                        }
                    }
                    // Advance consumed past injected inputs.
                    while (self.consumed < self.receipts.items.len and self.receipts.items[self.consumed].position != 0) {
                        self.consumed += 1;
                    }
                    self.queued_ids.clearRetainingCapacity();
                    for (self.receipts.items[self.consumed..]) |r| {
                        try self.queued_ids.append(self.gpa, r.input.id);
                    }
                    self.phase = .model_request;
                    self.attempt = 1;
                    self.retry.config_revision = req.config_revision;
                    self.retry.tools = req.tools;
                    self.retry.due_ms = null;
                    self.retry.fingerprint = null;
                    self.dispatched_mutation = false;
                    self.expected_file_digest = null;
                }
            },
            .model_attempt => |att| {
                try self.attempts.append(self.gpa, .{
                    .ticket = .{ .thread = self.id, .operation = att.operation, .attempt = att.attempt },
                    .purpose = att.purpose,
                    .chunk = att.chunk,
                    .failure = att.failure,
                    .usage = att.usage,
                });
                if (att.purpose == .conversation and att.operation.toU64() == self.operation) {
                    self.attempt = @max(self.attempt, att.attempt);
                    self.retry.count = att.retry_count;
                    self.retry.spent_ms = att.spent_ms;
                    self.retry.due_ms = att.retry_due_ms;
                }
            },
            .model_response => |resp| {
                self.response_seq = event.seq.value;
                self.dropAssembler();
                var arena = std.heap.ArenaAllocator.init(self.gpa);
                var transferred = false;
                errdefer if (!transferred) arena.deinit();
                const a = arena.allocator();
                const text = try a.dupe(u8, resp.text);
                const actions = try a.alloc(Action, resp.calls.len);
                const origins = try a.alloc(model_mod.Origin, resp.calls.len);
                var has_origins = false;
                for (resp.calls, actions, origins) |call, *dst_act, *dst_orig| {
                    dst_act.* = try copyAction(a, call.action);
                    if (call.origin) |orig| {
                        dst_orig.* = try orig.copy(a);
                        has_origins = true;
                    } else {
                        dst_orig.* = .{ .protocol = self.active_model.provider.protocol, .binding = self.active_model.bindingIdentity() };
                    }
                }
                const reply = if (resp.items.len == 0) null else try model_mod.Reply.copy(a, self.active_model.bindingIdentity(), text, resp.items);
                const concurrent = actions.len > 1 and for (actions) |act| {
                    if (!act.parallelSafe() or !self.active_tools.contains(act)) break false;
                } else true;
                const slots = try a.alloc(Slot, if (concurrent) actions.len else 0);
                try self.history.ensureUnusedCapacity(self.gpa, 1);
                try self.batches.append(self.gpa, arena);
                transferred = true;
                self.context_state.observe(self.history.items.len, .{
                    .text = text,
                    .calls = &.{},
                    .items = if (reply) |r| r.items else &.{},
                    .refused = resp.refused,
                    .usage = resp.usage,
                    .usage_basis = if (resp.usage_basis) |ub| ub.value else null,
                    .context_tokens = resp.context_tokens,
                });
                // Account for calls count in context observation if output covered them.
                if (self.context_state.measurement) |*m| {
                    const output = resp.usage.output orelse 0;
                    const input = resp.usage.input orelse 0;
                    const total = resp.usage.total orelse 0;
                    if (output > 0 or total > input) m.calls = resp.calls.len;
                }
                self.actions = actions;
                self.origins = if (has_origins) origins else &.{};
                self.next = 0;
                self.retry.due_ms = null;
                if (reply) |value| {
                    self.history.appendAssumeCapacity(.{ .reply = value });
                } else if (text.len != 0) {
                    self.history.appendAssumeCapacity(.{ .assistant = text });
                }
                if (concurrent) {
                    for (slots, resp.calls, actions) |*slot, call, act| {
                        self.operation = @max(self.operation, call.id.toU64());
                        const stage: @FieldType(Slot, "stage") = if (self.options.before_tool_call.matches(act)) .hook else .tool;
                        slot.* = .{
                            .ticket = .{ .thread = self.id, .operation = call.id, .attempt = 1 },
                            .action = act,
                            .stage = stage,
                        };
                    }
                    self.parallel = slots;
                    self.next = actions.len;
                    self.phase = .parallel;
                }
            },
            .hook_requested => |h| {
                if (h.shell_log) |entry| try self.shell_logs.append(self.gpa, entry);
                self.operation = @max(self.operation, h.operation.toU64());
                if (h.slot_index) |si| {
                    if (si >= self.parallel.len) return error.Corrupt;
                    const slot = &self.parallel[si];
                    slot.ticket = .{ .thread = self.id, .operation = h.operation, .attempt = h.attempt };
                    slot.action = try copyAction(self.batchArena(), h.action);
                    slot.stage = if (h.stage == .before) .hook else .after;
                    if (h.actual) |act_res| {
                        slot.result = try self.saveSlotResult(act_res);
                    }
                } else {
                    if (h.parent == null) {
                        self.script = null;
                        try self.ensureCallInHistory(h.operation, h.action);
                    }
                    self.attempt = h.attempt;
                    self.phase = if (h.stage == .before) .hook else .after;
                    if (h.stage == .after) {
                        if (self.actual) |old| self.freeResult(old);
                        self.actual = if (h.actual) |v| try self.copyStoredResult(v) else null;
                    }
                }
            },
            .hook_settled => |hs| {
                if (hs.rewritten_action) |new_action| {
                    const dup = try copyAction(self.batchArena(), new_action);
                    if (hs.slot_index) |si| {
                        if (si >= self.parallel.len) return error.Corrupt;
                        self.parallel[si].action = dup;
                        if (self.parallel[si].pending) |*p| p.action = dup;
                        self.parallel[si].ticket.attempt = hs.attempt;
                    } else if (self.script) |script| {
                        if (script.pending) |*p| p.action = dup;
                        self.attempt = hs.attempt;
                    } else if (self.next > 0 and self.next <= self.actions.len) {
                        const actions = try self.batchArena().dupe(Action, self.actions);
                        actions[self.next - 1] = dup;
                        self.actions = actions;
                        self.attempt = hs.attempt;
                    }
                }
            },
            .tool_intent => |ti| {
                self.operation = @max(self.operation, ti.operation.toU64());
                if (ti.slot_index) |si| {
                    if (si >= self.parallel.len) return error.Corrupt;
                    self.parallel[si].ticket = .{ .thread = self.id, .operation = ti.operation, .attempt = ti.attempt };
                    self.parallel[si].action = try copyAction(self.batchArena(), ti.action);
                    self.parallel[si].stage = .tool;
                } else {
                    if (ti.parent == null) {
                        self.script = null;
                        try self.ensureCallInHistory(ti.operation, ti.action);
                    }
                    self.attempt = ti.attempt;
                    self.phase = .tool;
                    self.dispatched_mutation = ti.action.mayMutate();
                    self.expected_file_digest = if (ti.expected_digest) |d| d.bytes else null;
                }
            },
            .tool_finished => |tf| {
                if (self.actual) |old| {
                    self.freeResult(old);
                    self.actual = null;
                }
                self.dispatched_mutation = false;
                self.expected_file_digest = null;
                if (tf.shell_log) |log_rec| {
                    try self.shell_logs.append(self.gpa, log_rec);
                }
                if (tf.slot_index) |si| {
                    if (si >= self.parallel.len) return error.Corrupt;
                    const slot = &self.parallel[si];
                    if (self.script) |script| {
                        try script.deliver(self.batchArena(), slot.pending.?, tf.result, tf.display_text);
                        slot.result = null;
                    } else {
                        var saved = try self.saveSlotResult(tf.result);
                        if (tf.display_text) |txt| saved.text = try self.batchArena().dupe(u8, txt);
                        slot.result = saved;
                    }
                    slot.stage = .done;
                    slot.result_seq = event.seq;
                    const all_done = for (self.parallel) |s| {
                        if (s.stage != .done) break false;
                    } else true;
                    if (all_done) {
                        if (self.script == null) {
                            try self.history.ensureUnusedCapacity(self.gpa, self.parallel.len * 2);
                            for (self.parallel, 0..) |s, idx| {
                                const res = try self.copyStoredResult(s.result orelse Result{ .outcome = .cancelled });
                                self.history.appendAssumeCapacity(.{ .call = .{
                                    .id = s.ticket.operation,
                                    .action = s.action,
                                    .origin = if (idx < self.origins.len) self.origins[idx] else null,
                                } });
                                self.history.appendAssumeCapacity(.{ .result = .{
                                    .id = s.ticket.operation,
                                    .value = res,
                                    .batch_end = idx + 1 == self.parallel.len,
                                } });
                            }
                        }
                        self.parallel = &.{};
                    }
                } else if (tf.parent != null) {
                    if (self.script) |script| {
                        if (script.pending != null) {
                            try script.settle(self.batchArena(), tf.result, tf.display_text);
                        }
                    }
                } else {
                    self.operation = @max(self.operation, tf.operation.toU64());
                    if (self.history.items.len == 0 or self.history.getLast() != .call or self.history.getLast().call.id != tf.operation) {
                        if (self.next < self.actions.len) {
                            const act = self.actions[self.next];
                            self.next += 1;
                            try self.history.append(self.gpa, .{ .call = .{
                                .id = tf.operation,
                                .action = act,
                                .origin = if (self.origins.len >= self.next) self.origins[self.next - 1] else null,
                            } });
                        }
                    }
                    var display = tf.result;
                    if (tf.display_text) |txt| display.text = txt;
                    const owned = try self.copyStoredResult(display);
                    errdefer self.freeResult(owned);
                    try self.history.append(self.gpa, .{ .result = .{
                        .id = tf.operation,
                        .value = owned,
                        .batch_end = tf.batch_end,
                    } });
                    self.script = null;
                    if (self.phase == .hook or self.phase == .after) self.phase = .tool;
                }
            },
            .script_checkpoint => |sc| {
                self.operation = @max(self.operation, sc.parent.operation.toU64());
                for (sc.slots) |sl| self.operation = @max(self.operation, sl.ticket.operation.toU64());
                if (self.next < self.actions.len and (self.history.items.len == 0 or self.history.getLast() != .call or self.history.getLast().call.id != sc.parent.operation)) {
                    try self.ensureCallInHistory(sc.parent.operation, self.actions[self.next]);
                }
                const a = self.batchArena();
                const script = try a.create(Script);
                script.* = .{
                    .parent = sc.parent,
                    .input = try copyScriptInput(a, sc.input),
                    .cursor = sc.cursor,
                };
                for (sc.entries) |entry| {
                    try script.entries.append(a, .{
                        .id = entry.id,
                        .name = try a.dupe(u8, entry.name),
                        .args = try a.dupe(u8, entry.args),
                        .settlement = try a.dupe(u8, entry.settlement),
                    });
                    script.bytes += entry.settlement.len;
                }
                if (sc.pending) |p| {
                    script.pending = .{
                        .id = p.id,
                        .name = try a.dupe(u8, p.name),
                        .args = try a.dupe(u8, p.args),
                        .action = try copyAction(a, p.action),
                    };
                }
                if (sc.images.len > 0) {
                    const imgs = try a.alloc(model_mod.Image, sc.images.len);
                    for (sc.images, imgs) |iref, *dst| {
                        const blob = self.blob_store.blobs.get(iref.digest.bytes) orelse return error.Corrupt;
                        dst.* = .{ .format = iref.format, .width = iref.width, .height = iref.height, .data = try a.dupe(u8, blob.bytes) };
                    }
                    script.images = imgs;
                }
                self.script = script;
                if (sc.slots.len > 0) {
                    const slots = try a.alloc(Slot, sc.slots.len);
                    for (sc.slots, slots) |src, *dst| {
                        self.operation = @max(self.operation, src.ticket.operation.toU64());
                        dst.* = .{
                            .ticket = src.ticket,
                            .action = try copyAction(a, src.action),
                            .stage = switch (src.stage) {
                                .hook => .hook,
                                .tool => .tool,
                                .after => .after,
                                .done => .done,
                            },
                            .result = if (src.result) |r| try self.saveSlotResult(r) else null,
                            .pending = if (src.pending) |p| .{
                                .id = p.id,
                                .name = try a.dupe(u8, p.name),
                                .args = try a.dupe(u8, p.args),
                                .action = try copyAction(a, p.action),
                            } else null,
                        };
                    }
                    self.parallel = slots;
                    self.phase = .parallel;
                } else if (sc.yielded) {
                    self.phase = .timer;
                }
            },
            .configured => |cfg| {
                self.config_revision = cfg.revision;
                self.active_tools = cfg.tools;
                if (cfg.model) |m| {
                    const copied = try m.copy(self.model_arena.allocator());
                    if (cfg.deferred and self.phase != .idle) {
                        self.next_model = copied;
                    } else {
                        if (!model_mod.Model.sameBinding(self.active_model, copied)) {
                            self.context_state.measurement = null;
                        }
                        self.active_model = copied;
                        self.next_model = null;
                    }
                }
            },
            .compacted => |cmp| {
                var arena = std.heap.ArenaAllocator.init(self.gpa);
                errdefer arena.deinit();
                const a = arena.allocator();
                const summary = try a.dupe(u8, cmp.summary);
                const pins = try a.dupe(usize, cmp.pins);
                try self.batches.append(self.gpa, arena);
                if (cmp.through_position > self.history.items.len or cmp.through_seq.value >= event.seq.value) return error.Corrupt;
                self.covered_event = cmp.through_seq.value;
                self.context_state.through_seq = cmp.through_position;
                self.context_state.pins = pins;
                self.context_state.summary = summary;
                self.context_state.guard = cmp.guard;
                self.context_state.instruction_revision = cmp.instruction_revision;
                self.context_state.measurement = null;
                self.context_state.manual_turn = null;
            },
            .cancel_requested => {
                self.cancelling = true;
                if ((self.phase == .tool or self.phase == .uncertain) and self.dispatched_mutation) {
                    self.phase = .resolving_mutation;
                }
            },
            .turn_finished => {
                self.dropMachine();
                self.dropAssembler();
                if (self.actual) |v| {
                    self.freeResult(v);
                    self.actual = null;
                }
                self.script = null;
                self.parallel = &.{};
                self.actions = &.{};
                self.origins = &.{};
                self.next = 0;
                self.cancelling = false;
                self.dispatched_mutation = false;
                self.expected_file_digest = null;
                self.retry.due_ms = null;
                self.queued_ids.clearRetainingCapacity();
                self.consumed = self.receipts.items.len;
                self.activateNextModel();
                self.phase = .idle;
            },
            .forked => |fk| {
                var arena = std.heap.ArenaAllocator.init(self.gpa);
                errdefer arena.deinit();
                const a = arena.allocator();
                if (event.seq.value != 1 or fk.citations > 65536 or fk.source_thread == self.id) return error.Corrupt;
                self.turn = fk.turn.toU64();
                self.history_ids = .{ .boundary = 1 + fk.citations };
                self.context_state.through_seq = fk.pins.len;
                self.covered_event = 1 + fk.citations + fk.pins.len;
                self.context_state.summary = try a.dupe(u8, fk.summary);
                self.context_state.pins = try a.dupe(usize, fk.pins);
                try self.batches.append(self.gpa, arena);
                for (fk.shell_logs) |log_rec| try self.shell_logs.append(self.gpa, log_rec);
            },
            .citation => |origin| {
                if (event.seq.value > self.history_ids.boundary or origin.thread == self.id or origin.reference.value == 0) return error.Corrupt;
            },
            .inherited => |item| {
                if (self.history_ids.boundary == 0 or event.seq.value != self.history_ids.id(old_len + 1) or item.source.thread == self.id) return error.Corrupt;
                try self.inherited.ensureUnusedCapacity(self.gpa, 1);
                try self.history.ensureUnusedCapacity(self.gpa, 1);
                const msg = try self.cloneMessage(self.batchArena(), item.message);
                self.history.appendAssumeCapacity(msg);
                self.inherited.putAssumeCapacity(old_len + 1, item.source);
                switch (msg) {
                    .call => |c| self.operation = @max(self.operation, c.id.toU64()),
                    .result => |r| self.operation = @max(self.operation, r.id.toU64()),
                    else => {},
                }
            },
            .output_expired => |exp| {
                for (self.shell_logs.items) |*log_rec| {
                    if (std.mem.eql(u8, &log_rec.id, &exp.reference) and std.mem.eql(u8, &log_rec.digest.bytes, &exp.digest.bytes)) {
                        log_rec.expired_seq = event.seq.value;
                        if (log_rec.message > 0 and log_rec.message <= self.history.items.len) {
                            const msg = &self.history.items[log_rec.message - 1];
                            if (msg.* == .result) {
                                msg.result.value.output_expired = true;
                                if (msg.result.value.output_path) |p| {
                                    self.gpa.free(p);
                                    msg.result.value.output_path = null;
                                }
                            }
                        }
                    }
                }
            },
        }
        const turn = if (event.data == .inherited) event.data.inherited.source.turn else TurnId.fromU64(self.turn);
        for (self.history.items[old_len..], 0..) |message, offset| {
            // Top-level calls are declared by the complete response. Their
            // dispatch or result can be staged later, in a different batch.
            const origin = if (message == .call and event.data != .inherited)
                self.response_seq
            else if (message == .result and event.data == .tool_finished and event.data.tool_finished.slot_index != null)
                prior_slots[offset / 2].result_seq.value
            else
                event.seq.value;
            self.locations.appendAssumeCapacity(.{ .seq = .{ .value = origin }, .turn = turn });
        }
        self.applied_seq = expected;
    }

    /// Fill only holes. Existing receipts, pins and in-flight tool state remain owned here.
    pub fn hydratePrefix(self: *Thread, full: *const Thread) !void {
        if (full.id != self.id or full.committed_seq != self.committed_seq or full.history.items.len < self.omitted_through or
            !std.mem.eql(u8, &full.prefix_digest, &self.prefix_digest)) return error.Corrupt;
        var arena = std.heap.ArenaAllocator.init(self.gpa);
        errdefer arena.deinit();
        try self.batches.ensureUnusedCapacity(self.gpa, 1);
        const copies = try self.gpa.alloc(Message, self.omitted_through);
        defer self.gpa.free(copies);
        var n: usize = 0;
        errdefer for (copies[0..n]) |m| {
            if (m == .result) self.freeResult(m.result.value);
        };
        for (copies, full.history.items[0..copies.len]) |*dst, src| {
            dst.* = try self.cloneMessage(arena.allocator(), src);
            n += 1;
        }
        @memcpy(self.history.items[0..copies.len], copies);
        @memcpy(self.locations.items[0..copies.len], full.locations.items[0..copies.len]);
        self.batches.appendAssumeCapacity(arena);
        self.omitted_through = 0;
    }

    fn ensureCallInHistory(self: *Thread, op: OperationId, action: Action) !void {
        if (self.history.items.len > 0 and self.history.getLast() == .call and self.history.getLast().call.id == op) return;
        const dup = try copyAction(self.batchArena(), action);
        const orig = if (self.next < self.origins.len) self.origins[self.next] else null;
        if (self.next < self.actions.len) self.next += 1;
        try self.history.append(self.gpa, .{ .call = .{ .id = op, .action = dup, .origin = orig } });
    }

    fn activateNextModel(self: *Thread) void {
        const next_m = self.next_model orelse return;
        self.next_model = null;
        if (!model_mod.Model.sameBinding(self.active_model, next_m)) {
            self.context_state.measurement = null;
        }
        self.active_model = next_m;
    }

    /// Call after folding committed Journal batches on restart.
    /// Marks any in-flight mutation as `.uncertain` so recovery reconciles
    /// instead of re-executing, and validates QuickJS replay prefixes.
    pub fn markRestored(self: *Thread) !void {
        self.committed_seq = self.applied_seq;
        self.restored = true;
        if (self.phase == .tool) {
            self.phase = .uncertain;
        }
        if (self.script) |script| {
            if (self.phase == .hook or self.phase == .uncertain or self.phase == .resolving_mutation or self.phase == .parallel) {
                try script.verifyResume(self.gpa, self.parallel);
            }
        }
    }

    /// Build a rebuildable JSON Checkpoint representing committed state at `committed_seq`.
    pub fn exportCheckpoint(self: *const Thread, gpa: Allocator) ![]u8 {
        if (self.omitted_through != 0) return error.HistoryRequired;
        return self.encodeCheckpoint(gpa, 0);
    }

    pub fn windowCheckpoint(self: *const Thread, gpa: Allocator) ![]u8 {
        return self.encodeCheckpoint(gpa, self.context_state.through_seq);
    }

    fn encodeCheckpoint(self: *const Thread, gpa: Allocator, cut: usize) ![]u8 {
        if (self.pending_commit != null) return error.PendingCommit;
        if (self.staged.items.len != 0) return error.UncommittedState;
        if (cut > self.history.items.len or cut < self.omitted_through) return error.InvalidWindow;
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        const a = scratch.allocator();
        if (self.locations.items.len != self.history.items.len) return error.UncommittedState;

        var inherited_list: std.ArrayList(ev.Checkpoint.InheritedEntry) = .empty;
        var it = self.inherited.iterator();
        while (it.next()) |kv| {
            if (kv.key_ptr.* <= cut and std.mem.findScalar(usize, self.context_state.pins, kv.key_ptr.*) == null) continue;
            try inherited_list.append(a, .{ .seq = kv.key_ptr.*, .source = kv.value_ptr.* });
        }
        var retained: std.ArrayList(Receipt) = .empty;
        for (self.receipts.items[0..self.consumed]) |r| {
            if (r.position != 0 and r.position <= cut and std.mem.findScalar(usize, self.context_state.pins, r.position) == null) continue;
            try retained.append(a, r);
        }
        const consumed = retained.items.len;
        try retained.appendSlice(a, self.receipts.items[self.consumed..]);
        const pins = if (cut == 0) &.{} else self.context_state.pins;
        const suffix = self.history.items[cut..];
        var win_msgs: std.ArrayList(Message) = .empty;
        const locations = try a.alloc(ev.Location, pins.len + suffix.len);
        for (0..pins.len + suffix.len) |i| {
            locations[i] = self.locations.items[if (i < pins.len) pins[i] - 1 else cut + i - pins.len];
            const m = if (i < pins.len) self.history.items[pins[i] - 1] else suffix[i - pins.len];
            var stripped = m;
            if (stripped == .result and stripped.result.value.image != null) {
                const img = stripped.result.value.image.?;
                stripped.result.value.image_ref = .{
                    .format = img.format,
                    .width = img.width,
                    .height = img.height,
                    .digest = .{ .bytes = try blobs_mod.digest(img.data) },
                };
                stripped.result.value.image = null;
            }
            try win_msgs.append(a, stripped);
        }
        var parallel_list: std.ArrayList(ev.ScriptSlotRecord) = .empty;
        for (self.parallel) |slot| {
            var res = slot.result;
            if (res) |*r| if (r.image) |img| {
                r.image_ref = .{
                    .format = img.format,
                    .width = img.width,
                    .height = img.height,
                    .digest = .{ .bytes = try blobs_mod.digest(img.data) },
                };
                r.image = null;
            };
            try parallel_list.append(a, .{
                .result_seq = slot.result_seq,
                .ticket = slot.ticket,
                .action = slot.action,
                .stage = switch (slot.stage) {
                    .hook => .hook,
                    .tool => .tool,
                    .after => .after,
                    .done => .done,
                },
                .result = res,
                .pending = slot.pending,
            });
        }
        var actual_stripped = self.actual;
        if (actual_stripped) |*r| if (r.image) |img| {
            r.image_ref = .{
                .format = img.format,
                .width = img.width,
                .height = img.height,
                .digest = .{ .bytes = try blobs_mod.digest(img.data) },
            };
            r.image = null;
        };

        var cp: Checkpoint = .{
            .threadId = self.id,
            .endSeq = .{ .value = self.committed_seq },
            .prefixDigest = .{ .bytes = self.prefix_digest },
            .nowMs = .{ .value = self.now_ms },
            .maxInputId = .{ .value = self.max_input_id },
            .turn = .{ .value = self.turn },
            .operation = .{ .value = self.operation },
            .attempt = self.attempt,
            .configRevision = .{ .value = self.config_revision },
            .phase = self.phase,
            .cancelling = self.cancelling,
            .model = self.active_model,
            .nextModel = self.next_model,
            .tools = self.active_tools,
            .retry = self.retry,
            .historyIds = self.history_ids,
            .throughSeq = .{ .value = self.covered_event },
            .throughPosition = self.context_state.through_seq,
            .locations = locations,
            .responseSeq = .{ .value = self.response_seq },
            .pins = self.context_state.pins,
            .summary = self.context_state.summary,
            .guard = self.context_state.guard,
            .instructionRevision = self.context_state.instruction_revision,
            .measurement = if (self.context_state.measurement) |m| .{
                .basis = .{ .value = m.basis },
                .inputEnd = m.input_end,
                .tokens = m.tokens,
                .assistant = m.assistant,
                .calls = m.calls,
            } else null,
            .consumed = consumed,
            .omittedThrough = cut,
            .messages = win_msgs.items,
            .inherited = inherited_list.items,
            .receipts = retained.items,
            .queuedIds = self.queued_ids.items,
            .actions = self.actions,
            .origins = self.origins,
            .nextAction = self.next,
            .parallel = parallel_list.items,
            .actual = actual_stripped,
            .shellLogs = self.shell_logs.items,
            .expectedFileDigest = if (self.expected_file_digest) |d| .{ .bytes = d } else null,
        };
        if (self.script) |s| {
            const irefs = try a.alloc(ev.ImageRef, s.images.len);
            for (s.images, irefs) |img, *dst| {
                dst.* = .{
                    .format = img.format,
                    .width = img.width,
                    .height = img.height,
                    .digest = .{ .bytes = try blobs_mod.digest(img.data) },
                };
            }
            cp.script = .{
                .parent = s.parent,
                .input = s.input,
                .entries = s.entries.items,
                .cursor = s.cursor,
                .pending = s.pending,
                .images = irefs,
            };
        }
        return cp.encode(gpa);
    }

    /// Load a validated JSON Checkpoint cache before folding any remaining tail batches.
    pub fn loadCheckpoint(self: *Thread, cp: Checkpoint) !void {
        if (self.applied_seq != 0) return error.AlreadyStarted;
        if (cp.threadId != self.id) return error.WrongThread;
        var arena = std.heap.ArenaAllocator.init(self.gpa);
        errdefer arena.deinit();
        const a = arena.allocator();

        self.committed_seq = cp.endSeq.value;
        self.applied_seq = cp.endSeq.value;
        self.prefix_digest = cp.prefixDigest.bytes;
        self.now_ms = cp.nowMs.value;
        self.max_input_id = cp.maxInputId.value;
        self.turn = cp.turn.value;
        self.operation = cp.operation.value;
        self.attempt = cp.attempt;
        self.config_revision = cp.configRevision.value;
        self.phase = cp.phase;
        self.cancelling = cp.cancelling;
        self.active_model = try cp.model.copy(self.model_arena.allocator());
        self.next_model = if (cp.nextModel) |m| try m.copy(self.model_arena.allocator()) else null;
        self.active_tools = cp.tools;
        self.retry = cp.retry;
        self.history_ids = cp.historyIds;
        self.context_state.through_seq = cp.throughPosition;
        self.covered_event = cp.throughSeq.value;
        self.response_seq = cp.responseSeq.value;
        self.context_state.pins = try a.dupe(usize, cp.pins);
        self.context_state.summary = try a.dupe(u8, cp.summary);
        self.context_state.guard = cp.guard;
        self.context_state.instruction_revision = cp.instructionRevision;
        self.context_state.measurement = if (cp.measurement) |m| .{
            .basis = m.basis.value,
            .input_end = m.inputEnd,
            .tokens = m.tokens,
            .assistant = m.assistant,
            .calls = m.calls,
        } else null;
        self.consumed = cp.consumed;
        self.expected_file_digest = if (cp.expectedFileDigest) |d| d.bytes else null;

        for (cp.receipts) |r| {
            const txt = try self.gpa.dupe(u8, r.input.text);
            try self.receipts.append(self.gpa, .{
                .input = .{ .id = r.input.id, .text = txt, .pipe_offset = r.input.pipe_offset },
                .turn = r.turn,
                .seq = r.seq,
                .position = r.position,
            });
        }
        for (cp.queuedIds) |qid| try self.queued_ids.append(self.gpa, qid);
        if (cp.consumed > cp.receipts.len or cp.throughPosition > 262143) return error.Corrupt;
        const cut = cp.omittedThrough;
        const pins = if (cut == 0) &.{} else cp.pins;
        if (cut != 0 and cut != cp.throughPosition) return error.Corrupt;
        if (pins.len > 2 or cp.messages.len < pins.len or cp.messages.len - pins.len > 262143 - cut) return error.Corrupt;
        var previous: usize = 0;
        for (pins) |pin| {
            if (pin <= previous or pin > cut) return error.Corrupt;
            previous = pin;
        }
        self.omitted_through = cut;
        try self.history.resize(self.gpa, cut + cp.messages.len - pins.len);
        @memset(self.history.items, .{ .assistant = "" });
        if (cp.locations.len != cp.messages.len) return error.Corrupt;
        try self.locations.resize(self.gpa, self.history.items.len);
        @memset(self.locations.items, .{ .turn = TurnId.fromU64(0), .seq = .{ .value = 0 } });
        for (cp.messages, 0..) |m, i| {
            const pos = if (i < pins.len) pins[i] - 1 else cut + i - pins.len;
            self.history.items[pos] = try self.cloneMessage(a, m);
            self.locations.items[pos] = cp.locations[i];
        }
        for (cp.inherited) |ih| try self.inherited.put(self.gpa, ih.seq, ih.source);
        const actions = try a.alloc(Action, cp.actions.len);
        for (cp.actions, actions) |src, *dst| dst.* = try copyAction(a, src);
        self.actions = actions;
        const origins = try a.alloc(model_mod.Origin, cp.origins.len);
        for (cp.origins, origins) |src, *dst| dst.* = try src.copy(a);
        self.origins = origins;
        self.next = cp.nextAction;
        if (cp.parallel.len > 0) {
            const slots = try a.alloc(Slot, cp.parallel.len);
            for (cp.parallel, slots) |src, *dst| {
                dst.* = .{
                    .ticket = src.ticket,
                    .result_seq = src.result_seq,
                    .action = try copyAction(a, src.action),
                    .stage = switch (src.stage) {
                        .hook => .hook,
                        .tool => .tool,
                        .after => .after,
                        .done => .done,
                    },
                    .result = if (src.result) |r| try self.hydrateSlotResult(a, r) else null,
                    .pending = if (src.pending) |p| .{
                        .id = p.id,
                        .name = try a.dupe(u8, p.name),
                        .args = try a.dupe(u8, p.args),
                        .action = try copyAction(a, p.action),
                    } else null,
                };
            }
            self.parallel = slots;
        }
        if (cp.actual) |r| {
            self.actual = try self.hydrateOwnedResult(r);
        }
        if (cp.script) |sc| {
            const script = try a.create(Script);
            script.* = .{
                .parent = sc.parent,
                .input = try copyScriptInput(a, sc.input),
                .cursor = sc.cursor,
            };
            for (sc.entries) |entry| {
                try script.entries.append(a, .{
                    .id = entry.id,
                    .name = try a.dupe(u8, entry.name),
                    .args = try a.dupe(u8, entry.args),
                    .settlement = try a.dupe(u8, entry.settlement),
                });
                script.bytes += entry.settlement.len;
            }
            if (sc.pending) |p| {
                script.pending = .{
                    .id = p.id,
                    .name = try a.dupe(u8, p.name),
                    .args = try a.dupe(u8, p.args),
                    .action = try copyAction(a, p.action),
                };
            }
            if (sc.images.len > 0) {
                const imgs = try a.alloc(model_mod.Image, sc.images.len);
                for (sc.images, imgs) |iref, *dst| {
                    const blob = self.blob_store.blobs.get(iref.digest.bytes) orelse return error.Corrupt;
                    dst.* = .{ .format = iref.format, .width = iref.width, .height = iref.height, .data = try a.dupe(u8, blob.bytes) };
                }
                script.images = imgs;
            }
            self.script = script;
        }
        for (cp.shellLogs) |sl| try self.shell_logs.append(self.gpa, sl);
        try self.batches.append(self.gpa, arena);
    }

    /// After restore, schedule any resumable Effects (model retry, hooks,
    /// replayable reads, script timer, or reconciliation for uncertain mutations).
    pub fn resumePending(self: *Thread) ![]const Effect {
        self.resetEffects();
        if (!self.restored) return &.{};
        switch (self.phase) {
            .idle => {
                self.restored = false;
                return &.{};
            },
            .timer => {
                self.restored = false;
                try self.pushEffect(.{ .timer = .{
                    .ticket = self.script.?.parent,
                    .kind = .script,
                    .jobs = self.script.?.cursor,
                } });
                return self.emittedEffects();
            },
            .model_request => {
                if (self.retry.due_ms) |due| {
                    self.restored = false;
                    try self.pushEffect(.{ .timer = .{
                        .ticket = self.ticket(),
                        .kind = .retry,
                        .due_ms = due,
                    } });
                    return self.emittedEffects();
                }
                if (self.retry.count >= Retry.max_retries or !std.meta.eql(self.retry.tools, self.active_tools)) {
                    self.restored = false;
                    return self.commitTurnFinished(.failed, "RetryUnavailable");
                }
                const next_attempt = try std.math.add(u32, self.attempt, 1);
                self.restored = false;
                const evs = [_]PersistedEvent{.{
                    .seq = .{ .value = self.applied_seq + 1 },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .model_attempt = .{
                        .operation = OperationId.fromU64(self.operation),
                        .attempt = next_attempt,
                        .retry_count = self.retry.count + 1,
                        .spent_ms = self.retry.spent_ms,
                    } },
                }};
                return self.commitEvents(&evs, &.{});
            },
            .hook => {
                self.restored = false;
                try self.pushEffect(.{ .hook = .{
                    .call = self.invocation(self.currentAction(), false),
                    .stage = .before,
                } });
                return self.emittedEffects();
            },
            .after => {
                self.restored = false;
                try self.pushEffect(.{ .hook = .{
                    .call = self.invocation(self.currentAction(), false),
                    .stage = .after,
                    .actual = self.actual,
                } });
                return self.emittedEffects();
            },
            .uncertain => {
                const action = self.currentAction();
                self.restored = false;
                if (action.isReplayableRead() and self.active_tools.contains(action) and (self.script == null or self.active_tools.execute) and !self.cancelling) {
                    const next_attempt = try std.math.add(u32, self.attempt, 1);
                    self.attempt = next_attempt;
                    self.phase = .tool;
                    try self.pushEffect(.{ .tool = self.invocation(action, false) });
                    return self.emittedEffects();
                }
                // Uncertain mutation: emit reconciliation request on ORIGINAL ticket!
                try self.pushEffect(.{ .tool = self.invocation(action, true) });
                return self.emittedEffects();
            },
            .resolving_mutation => {
                self.restored = false;
                try self.pushEffect(.{ .tool = self.invocation(self.currentAction(), true) });
                return self.emittedEffects();
            },
            .tool => {
                self.restored = false;
                return &.{};
            },
            .parallel => {
                if (self.parallel.len == 0 or self.parallel.len > model_mod.Builder.max_calls) return error.Corrupt;
                for (self.parallel) |slot| {
                    if (!slot.action.parallelSafe() or (slot.stage == .after and slot.result == null)) return error.Corrupt;
                    if (slot.stage == .tool) {
                        if (slot.ticket.attempt == std.math.maxInt(u32)) return error.Overflow;
                        if (!self.active_tools.contains(slot.action) or (self.script != null and !self.active_tools.execute)) return error.Disabled;
                    }
                }
                for (self.parallel) |*slot| {
                    if (slot.stage == .done) continue;
                    if (slot.stage == .tool) slot.ticket.attempt += 1;
                    const call = self.parallelCall(slot.*, false);
                    switch (slot.stage) {
                        .hook => try self.pushEffect(.{ .hook = .{ .call = call, .stage = .before } }),
                        .after => try self.pushEffect(.{ .hook = .{ .call = call, .stage = .after, .actual = slot.result } }),
                        .tool => try self.pushEffect(.{ .tool = call }),
                        .done => unreachable,
                    }
                }
                self.restored = false;
                return self.emittedEffects();
            },
        }
    }

    // -------------------------------------------------------------------------
    // Main `step(Delivery)` entry point
    // -------------------------------------------------------------------------

    pub fn step(self: *Thread, delivery: Delivery) ![]const Effect {
        if (self.restore_required) return error.RestoreRequired;
        if (self.driving) return error.Busy;
        self.driving = true;
        defer self.driving = false;
        self.resetEffects();

        // 1. Handle in-flight durable commit gate first.
        if (self.pending_commit != null) {
            return self.handleCommitGate(delivery);
        }

        // 2. Handle in-flight receipt lookup gate.
        if (self.pending_lookup != null) {
            return self.handleLookupGate(delivery);
        }

        self.now_ms = delivery.now_ms;
        return switch (delivery.data) {
            .command => |cmd| self.handleCommand(cmd),
            .result => |res| self.handleResult(res),
        };
    }

    fn handleCommitGate(self: *Thread, delivery: Delivery) ![]const Effect {
        const pc = &self.pending_commit.?;
        if (delivery.data != .result) return error.Busy;
        switch (delivery.data.result) {
            .committed => |ack| {
                if (!std.meta.eql(ack.ticket, pc.ticket)) return &.{}; // Ignore duplicate/stale acks
                if (ack.expected_seq != pc.expected_seq or ack.end_seq != pc.end_seq or
                    !std.mem.eql(u8, &ack.digest, &pc.digest)) return error.CommitConflict;
                return self.finalizeCommit();
            },
            .commit_failed => |cf| {
                if (!std.meta.eql(cf.ticket, pc.ticket)) return &.{};
                switch (cf.outcome) {
                    .unpublished => {
                        pc.ticket.attempt = try std.math.add(u32, pc.ticket.attempt, 1);
                        pc.storage_blocked = false;
                        try self.pushEffect(.{ .commit = .{
                            .ticket = pc.ticket,
                            .expected_seq = pc.expected_seq,
                            .end_seq = pc.end_seq,
                            .digest = pc.digest,
                            .jsonl = pc.jsonl,
                            .blobs = pc.blobs,
                        } });
                        return self.emittedEffects();
                    },
                    .unknown => {
                        pc.storage_blocked = true;
                        const probe = try self.nextInternalTicket();
                        pc.probe_ticket = probe;
                        try self.pushEffect(.{ .load = .{ .ticket = probe, .target = .head } });
                        return self.emittedEffects();
                    },
                }
            },
            .loaded => |ld| {
                if (!pc.storage_blocked or pc.probe_ticket == null or !std.meta.eql(ld.ticket, pc.probe_ticket.?))
                    return error.Busy;

                switch (ld.result) {
                    .head => |head| {
                        if (head.seq == pc.end_seq) {
                            const digest = head.last_digest orelse return error.CommitConflict;
                            if (!std.mem.eql(u8, &digest, &pc.digest)) return error.CommitConflict;
                            return self.finalizeCommit();
                        }
                        if (head.seq == pc.expected_seq) {
                            if (!std.mem.eql(u8, &head.prefix_digest, &self.prefix_digest)) return error.CommitConflict;
                            pc.probe_ticket = null;
                            pc.storage_blocked = false;
                            pc.ticket.attempt = try std.math.add(u32, pc.ticket.attempt, 1);
                            try self.pushEffect(.{ .commit = .{
                                .ticket = pc.ticket,
                                .expected_seq = pc.expected_seq,
                                .end_seq = pc.end_seq,
                                .digest = pc.digest,
                                .jsonl = pc.jsonl,
                                .blobs = pc.blobs,
                            } });
                            return self.emittedEffects();
                        }
                        return error.CommitConflict;
                    },
                    else => return error.StorageFailed,
                }
            },
            else => return error.Busy,
        }
    }

    fn finalizeCommit(self: *Thread) ![]const Effect {
        const pc = &self.pending_commit.?;
        // Reserve publication buffers before folding. An allocation failure here
        // leaves the acknowledgement retryable and observers see no partial batch.
        const a = self.effect_arena.allocator();
        try self.effects.ensureTotalCapacity(a, pc.cancels.len + pc.public_events.len + 1);
        for (pc.cancels) |c| try self.pushEffect(.{ .cancel = c });
        for (pc.public_events) |event| try self.pushEffect(.{ .emit = try clonePublicEvent(a, event) });
        // A failure within apply may leave mutable tool state partially changed.
        // Fence this instance until the authoritative log is restored.
        errdefer self.restore_required = true;
        for (pc.pending_events) |event| try self.apply(event);
        try self.schedulePostCommitEffects(pc.pending_events);
        for (self.staged.items[0..pc.staged_prefix_count]) |*st| st.arena.deinit();
        self.staged.replaceRangeAssumeCapacity(0, pc.staged_prefix_count, &.{});
        self.committed_seq = pc.end_seq;
        self.prefix_digest = ev.advancePrefixDigest(self.prefix_digest, pc.digest);
        pc.deinit(self.gpa);
        self.pending_commit = null;
        for (self.effects.items) |effect| if (effect == .emit) self.notifyObserver(effect.emit);
        return self.emittedEffects();
    }

    fn handleLookupGate(self: *Thread, delivery: Delivery) ![]const Effect {
        const pl = &self.pending_lookup.?;
        if (delivery.data == .command and delivery.data.command == .prompt) {
            const incoming = delivery.data.command.prompt;
            if (incoming.id == pl.input.id) {
                if (incoming.pipe_offset != pl.input.pipe_offset or !std.mem.eql(u8, incoming.text, pl.text_copy))
                    return error.InputConflict;
                return error.Busy;
            }
            return error.Busy;
        }
        if (delivery.data != .result or delivery.data.result != .loaded) return error.Busy;
        const ld = delivery.data.result.loaded;
        if (!std.meta.eql(ld.ticket, pl.ticket)) return &.{};
        switch (ld.result) {
            .receipt => |found| {
                if (found.head_seq > pl.up_to_seq and found.entry == null) {
                    // Commit head moved during lookup; re-query the updated range!
                    pl.up_to_seq = found.head_seq;
                    pl.ticket = try self.nextInternalTicket();
                    try self.pushEffect(.{ .load = .{
                        .ticket = pl.ticket,
                        .target = .{ .receipt = .{ .input = pl.input.id, .up_to_seq = pl.up_to_seq } },
                    } });
                    return self.emittedEffects();
                }
                var saved = self.pending_lookup.?;
                self.pending_lookup = null;
                defer saved.deinit(self.gpa);
                if (found.entry) |entry| {
                    if (entry.pipe_offset != saved.input.pipe_offset or !std.mem.eql(u8, entry.text, saved.text_copy))
                        return error.InputConflict;
                    // Looking up an old receipt cannot enqueue it as fresh guidance.
                    if (entry.input != saved.input.id or entry.seq == 0 or entry.seq > saved.up_to_seq) return error.Corrupt;
                    const pub_ev: PublicEvent = .{ .input_accepted = .{
                        .input = entry.input,
                        .turn = entry.turn,
                        .started_turn = entry.turn.toU64() == entry.input.toU64(),
                    } };
                    self.notifyObserver(pub_ev);
                    try self.pushEffect(.{ .emit = pub_ev });
                    return self.emittedEffects();
                }
                return error.InputNotFound;
            },
            else => {
                var saved = self.pending_lookup.?;
                self.pending_lookup = null;
                saved.deinit(self.gpa);
                return error.StorageFailed;
            },
        }
    }

    // -------------------------------------------------------------------------
    // Command handling
    // -------------------------------------------------------------------------

    fn handleCommand(self: *Thread, cmd: Command) ![]const Effect {
        switch (cmd) {
            .prompt => |input| {
                if (input.id.toU64() == 0) return error.InvalidInput;
                if (input.pipe_offset) |offset| {
                    if (offset >= input.text.len or input.text[offset] != '\n') return error.InvalidPipeOffset;
                }
                if (input.id.toU64() <= self.max_input_id) {
                    for (self.receipts.items) |r| {
                        if (r.input.id == input.id) {
                            if (r.input.pipe_offset != input.pipe_offset or !std.mem.eql(u8, r.input.text, input.text))
                                return error.InputConflict;
                            const pub_ev: PublicEvent = .{ .input_accepted = .{
                                .input = r.input.id,
                                .turn = r.turn,
                                .started_turn = r.turn.toU64() == r.input.id.toU64(),
                            } };
                            self.notifyObserver(pub_ev);
                            try self.pushEffect(.{ .emit = pub_ev });
                            return self.emittedEffects();
                        }
                    }
                }
                // InputId <= max_input_id is NOT a new input; must check committed log.
                if (input.id.toU64() <= self.max_input_id) {
                    if (!self.options.durable) return error.InputNotFound;
                    const tkt = try self.nextInternalTicket();
                    const copy = try self.gpa.dupe(u8, input.text);
                    self.pending_lookup = .{
                        .ticket = tkt,
                        .input = input,
                        .text_copy = copy,
                        .up_to_seq = self.committed_seq,
                    };
                    try self.pushEffect(.{ .load = .{
                        .ticket = tkt,
                        .target = .{ .receipt = .{ .input = input.id, .up_to_seq = self.committed_seq } },
                    } });
                    return self.emittedEffects();
                }
                if (self.cancelling or self.phase == .resolving_mutation) return error.Cancelling;
                const start_turn = self.phase == .idle;
                // RFC-0001: TurnId equals the InputId that created the Turn!
                const turn_id = if (start_turn) TurnId.fromInput(input.id) else TurnId.fromU64(self.turn);
                if (start_turn and self.operation == std.math.maxInt(u64)) return error.Overflow;

                const next_seq = self.applied_seq + 1;
                const pub_acc: PublicEvent = .{ .input_accepted = .{
                    .input = input.id,
                    .turn = turn_id,
                    .started_turn = start_turn,
                } };
                if (!start_turn) {
                    const evs = [_]PersistedEvent{.{
                        .seq = .{ .value = next_seq },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .input_accepted = .{
                            .input = input.id,
                            .turn = turn_id,
                            .text = input.text,
                            .pipe_offset = input.pipe_offset,
                            .started_turn = false,
                        } },
                    }};
                    return self.commitEvents(&evs, &.{pub_acc});
                }

                const next_op = OperationId.fromU64(try std.math.add(u64, self.operation, 1));
                const req_model = self.next_model orelse self.active_model;
                const evs = [_]PersistedEvent{
                    .{
                        .seq = .{ .value = next_seq },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .input_accepted = .{
                            .input = input.id,
                            .turn = turn_id,
                            .text = input.text,
                            .pipe_offset = input.pipe_offset,
                            .started_turn = true,
                        } },
                    },
                    .{
                        .seq = .{ .value = next_seq + 1 },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .request_prepared = .{
                            .operation = next_op,
                            .turn = turn_id,
                            .purpose = .conversation,
                            .inputs = &.{input.id},
                            .config_revision = self.config_revision,
                            .tools = self.active_tools,
                            .model = req_model,
                        } },
                    },
                };
                return self.commitEvents(&evs, &.{pub_acc});
            },
            .configure => |patch| {
                if (patch.model) |m| try m.validate();
                const next_rev = try std.math.add(u64, self.config_revision, 1);
                var next_tools = self.active_tools;
                if (patch.tools) |req_tools| {
                    if (self.options.workspace) |ceiling| {
                        // Never exceed workspace capability ceiling.
                        inline for (@typeInfo(ToolSet).@"struct".field_names) |k| {
                            if (@field(req_tools, k) and !@field(ceiling, k)) return error.UnsupportedCapability;
                        }
                        next_tools = ceiling.intersect(req_tools);
                    } else {
                        if (req_tools.read or req_tools.write or req_tools.edit or req_tools.grep or req_tools.glob or req_tools.shell)
                            return error.UnsupportedCapability;
                        next_tools = ToolSet.none;
                        next_tools.execute = req_tools.execute and (self.options.bindings.len > 0 or self.options.external.len > 0);
                    }
                }
                const eff_model = patch.model orelse self.active_model;
                if (!eff_model.capabilities.tools) next_tools = ToolSet.none;
                const deferred = self.phase != .idle;

                var ev_list: std.ArrayList(PersistedEvent) = .empty;
                var scratch = std.heap.ArenaAllocator.init(self.gpa);
                defer scratch.deinit();
                const sa = scratch.allocator();
                var seq = self.applied_seq + 1;
                try ev_list.append(sa, .{
                    .seq = .{ .value = seq },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .configured = .{
                        .revision = next_rev,
                        .tools = next_tools,
                        .model = patch.model,
                        .deferred = deferred,
                    } },
                });
                seq += 1;

                var pub_list: std.ArrayList(PublicEvent) = .empty;
                try pub_list.append(sa, .{ .configured = .{ .revision = next_rev } });

                // If a tool currently suspended at a before-hook was disabled, invalidate it immediately!
                var cancelled_tickets: std.ArrayList(Ticket) = .empty;
                if (self.phase == .hook and (!next_tools.contains(self.currentAction()) or (self.script != null and !next_tools.execute))) {
                    try cancelled_tickets.append(sa, self.ticket());
                    const res: Result = .{ .outcome = .failed, .rejection = .disabled };
                    try ev_list.append(sa, .{
                        .seq = .{ .value = seq },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .tool_finished = .{
                            .operation = self.ticket().operation,
                            .attempt = self.ticket().attempt,
                            .parent = if (self.script) |s| s.parent.operation else null,
                            .result = res,
                            .batch_end = self.script == null and self.next == self.actions.len,
                        } },
                    });
                    seq += 1;
                    if (self.script == null and self.next == self.actions.len) {
                        var pending_ids: std.ArrayList(InputId) = .empty;
                        for (self.receipts.items[self.consumed..]) |r| try pending_ids.append(sa, r.input.id);
                        try ev_list.append(sa, .{
                            .seq = .{ .value = seq },
                            .now_ms = .{ .value = self.now_ms },
                            .data = .{ .request_prepared = .{
                                .operation = OperationId.fromU64(try std.math.add(u64, self.operation, 1)),
                                .turn = TurnId.fromU64(self.turn),
                                .purpose = .conversation,
                                .inputs = pending_ids.items,
                                .config_revision = next_rev,
                                .tools = next_tools,
                                .model = self.next_model orelse self.active_model,
                            } },
                        });
                        seq += 1;
                    }
                } else if (self.phase == .parallel) {
                    for (self.parallel, 0..) |slot, si| {
                        if (slot.stage != .hook) continue;
                        if (next_tools.contains(slot.action) and (self.script == null or next_tools.execute)) continue;
                        try cancelled_tickets.append(sa, slot.ticket);
                        try ev_list.append(sa, .{
                            .seq = .{ .value = seq },
                            .now_ms = .{ .value = self.now_ms },
                            .data = .{ .tool_finished = .{
                                .operation = slot.ticket.operation,
                                .attempt = slot.ticket.attempt,
                                .parent = if (self.script) |s| s.parent.operation else null,
                                .result = .{ .outcome = .failed, .rejection = .disabled },
                                .slot_index = @intCast(si),
                            } },
                        });
                        seq += 1;
                    }
                }

                // Commit configuration + any hook invalidations; emit cancel effects for invalidated hooks.
                const effects = try self.commitEventsWithCancels(ev_list.items, pub_list.items, cancelled_tickets.items);
                return effects;
            },
            .compact => {
                if (self.phase != .idle) {
                    self.context_state.manual_turn = self.turn;
                }
                return &.{};
            },
            .cancel => |turn_id| {
                if (self.phase == .idle or self.cancelling or self.phase == .resolving_mutation or turn_id.toU64() != self.turn)
                    return &.{};
                var scratch = std.heap.ArenaAllocator.init(self.gpa);
                defer scratch.deinit();
                const sa = scratch.allocator();
                var ev_list: std.ArrayList(PersistedEvent) = .empty;
                var cancels: std.ArrayList(Ticket) = .empty;
                var seq = self.applied_seq + 1;

                try ev_list.append(sa, .{
                    .seq = .{ .value = seq },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .cancel_requested = .{ .turn = turn_id } },
                });
                seq += 1;

                if (self.phase == .parallel) {
                    for (self.parallel, 0..) |slot, si| {
                        if (slot.stage == .done) continue;
                        try cancels.append(sa, slot.ticket);
                        const val: Result = if (slot.stage == .after) cancelledDisplay(slot.result.?) else .{ .outcome = .cancelled };
                        try ev_list.append(sa, .{
                            .seq = .{ .value = seq },
                            .now_ms = .{ .value = self.now_ms },
                            .data = .{ .tool_finished = .{
                                .operation = slot.ticket.operation,
                                .attempt = slot.ticket.attempt,
                                .parent = if (self.script) |s| s.parent.operation else null,
                                .result = val,
                                .slot_index = @intCast(si),
                            } },
                        });
                        seq += 1;
                    }
                    if (self.script) |s| {
                        try ev_list.append(sa, .{
                            .seq = .{ .value = seq },
                            .now_ms = .{ .value = self.now_ms },
                            .data = .{ .tool_finished = .{
                                .operation = s.parent.operation,
                                .attempt = s.parent.attempt,
                                .result = .{ .outcome = .cancelled },
                                .batch_end = self.next == self.actions.len,
                            } },
                        });
                        seq += 1;
                    }
                    try self.appendCancelRemaining(sa, &ev_list, &seq);
                    return self.appendAndCommitTurnFinish(sa, &ev_list, &seq, cancels.items, .cancelled, "");
                }

                // Single in-flight phase
                if (self.phase == .timer) {
                    try cancels.append(sa, self.script.?.parent);
                    try ev_list.append(sa, .{
                        .seq = .{ .value = seq },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .tool_finished = .{
                            .operation = self.script.?.parent.operation,
                            .attempt = self.script.?.parent.attempt,
                            .result = .{ .outcome = .cancelled },
                            .batch_end = self.next == self.actions.len,
                        } },
                    });
                    seq += 1;
                    try self.appendCancelRemaining(sa, &ev_list, &seq);
                    return self.appendAndCommitTurnFinish(sa, &ev_list, &seq, cancels.items, .cancelled, "");
                }

                if ((self.phase == .tool or self.phase == .uncertain) and self.currentAction().mayMutate()) {
                    // RFC-0001 / RFC-0004: Wait for reconciliation on unknown mutation outcome!
                    return self.commitEventsWithCancels(ev_list.items, &.{}, &.{});
                }
                try cancels.append(sa, self.ticket());

                if (self.phase == .after) {
                    const val = cancelledDisplay(self.actual.?);
                    if (self.script) |s| {
                        try ev_list.append(sa, .{
                            .seq = .{ .value = seq },
                            .now_ms = .{ .value = self.now_ms },
                            .data = .{ .tool_finished = .{
                                .operation = s.parent.operation,
                                .attempt = s.parent.attempt,
                                .result = .{ .outcome = .cancelled },
                                .batch_end = self.next == self.actions.len,
                            } },
                        });
                    } else {
                        try ev_list.append(sa, .{
                            .seq = .{ .value = seq },
                            .now_ms = .{ .value = self.now_ms },
                            .data = .{ .tool_finished = .{
                                .operation = self.ticket().operation,
                                .attempt = self.ticket().attempt,
                                .result = val,
                                .batch_end = self.next == self.actions.len,
                            } },
                        });
                    }
                    seq += 1;
                    try self.appendCancelRemaining(sa, &ev_list, &seq);
                } else if (self.phase == .hook or self.phase == .tool or self.phase == .uncertain) {
                    const op = if (self.script) |s| s.parent.operation else self.ticket().operation;
                    const att = if (self.script) |s| s.parent.attempt else self.ticket().attempt;
                    try ev_list.append(sa, .{
                        .seq = .{ .value = seq },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .tool_finished = .{
                            .operation = op,
                            .attempt = att,
                            .result = .{ .outcome = .cancelled },
                            .batch_end = self.next == self.actions.len,
                        } },
                    });
                    seq += 1;
                    try self.appendCancelRemaining(sa, &ev_list, &seq);
                }
                return self.appendAndCommitTurnFinish(sa, &ev_list, &seq, cancels.items, .cancelled, "");
            },
        }
    }

    // -------------------------------------------------------------------------
    // HostResult handling
    // -------------------------------------------------------------------------

    fn handleResult(self: *Thread, res: HostResult) ![]const Effect {
        switch (res) {
            .committed, .commit_failed, .loaded => return &.{}, // Stale or duplicate storage reply
            .tool_progress => |prog| {
                if (self.phase == .parallel) {
                    for (self.parallel) |slot| {
                        if (slot.stage == .tool and std.meta.eql(slot.ticket, prog.ticket)) break;
                    } else return &.{};
                } else if (self.phase != .tool or !std.meta.eql(self.ticket(), prog.ticket)) return &.{};
                // Ephemeral progress — no Seq, immediate emit.
                const pub_ev: PublicEvent = .{ .tool_progress = .{ .ticket = prog.ticket, .text = prog.text } };
                self.notifyObserver(pub_ev);
                try self.pushEffect(.{ .emit = pub_ev });
                return self.emittedEffects();
            },
            .model_stream => |ms| {
                if (self.phase != .model_request or self.retry.due_ms != null or !std.meta.eql(ms.ticket, self.ticket()))
                    return &.{};
                if (ms.sequence < self.next_fragment) return &.{};
                if (ms.sequence != self.next_fragment or ms.sequence == std.math.maxInt(u32)) {
                    return self.handleModelFailure(.{
                        .ticket = ms.ticket,
                        .reason = .interrupted,
                        .usage = if (self.stream_assembler) |a| a.usage else .{},
                    });
                }
                if (self.stream_assembler == null) {
                    const sa_ptr = try self.gpa.create(model_mod.StreamAssembler);
                    sa_ptr.* = .{};
                    self.stream_assembler = sa_ptr;
                }
                const maybe_resp = self.stream_assembler.?.push(self.gpa, ms.event) catch |err| switch (err) {
                    error.OutOfMemory => return error.OutOfMemory,
                    else => {
                        const known_usage = self.stream_assembler.?.usage;
                        self.dropAssembler();
                        return self.handleModelFailure(.{
                            .ticket = ms.ticket,
                            .reason = if (err == error.Interrupted) .interrupted else .invalid,
                            .usage = known_usage,
                        });
                    },
                };
                self.next_fragment += 1;
                // Emit ephemeral deltas immediately (no Seq).
                if (ms.event == .delta) {
                    const d = ms.event.delta;
                    if (d.part.kind == .text) {
                        const pub_ev: PublicEvent = .{ .text_delta = .{ .turn = TurnId.fromU64(self.turn), .text = d.text } };
                        self.notifyObserver(pub_ev);
                        try self.pushEffect(.{ .emit = pub_ev });
                    } else if (d.part.kind == .summary) {
                        const pub_ev: PublicEvent = .{ .reasoning_delta = .{ .turn = TurnId.fromU64(self.turn), .text = d.text } };
                        self.notifyObserver(pub_ev);
                        try self.pushEffect(.{ .emit = pub_ev });
                    }
                }
                if (maybe_resp) |response| {
                    defer self.dropAssembler();
                    return self.handleModelResponse(ms.ticket, response);
                }
                return self.emittedEffects();
            },
            .model_response => |mr| {
                if (self.phase != .model_request or self.retry.due_ms != null or !std.meta.eql(mr.ticket, self.ticket()))
                    return &.{};
                return self.handleModelResponse(mr.ticket, mr.value);
            },
            .model_failed => |mf| return self.handleModelFailure(mf),
            .timer_fired => |wake| {
                if (wake.kind == .retry) {
                    const due = self.retry.due_ms orelse return &.{};
                    if (self.phase != .model_request or !std.meta.eql(wake.ticket, self.ticket()) or self.now_ms < due)
                        return &.{};
                    if (!std.meta.eql(self.active_tools, self.retry.tools))
                        return self.commitTurnFinished(.failed, "ToolPolicyChanged");
                    self.retry.due_ms = null;
                    try self.pushEffect(self.modelEffect());
                    return self.emittedEffects();
                }
                // Script yield continuation
                if (self.phase != .timer or self.script == null or
                    !std.meta.eql(wake.ticket, self.script.?.parent) or wake.jobs != self.script.?.cursor)
                    return &.{};
                return self.advanceExecution();
            },
            .hook_resolved => |hr| return self.handleHookResolved(hr.ticket, hr.outcome, hr.arguments),
            .transformed => |tr| return self.handleTransformed(tr.ticket, tr.text),
            .tool_result => |tr| return self.handleToolResult(tr.ticket, tr.value, tr.shell_log),
        }
    }

    fn handleModelFailure(self: *Thread, failure: ModelFailure) ![]const Effect {
        if (self.phase != .model_request or self.retry.due_ms != null or !std.meta.eql(failure.ticket, self.ticket()))
            return &.{};
        self.dropAssembler();
        var scratch = std.heap.ArenaAllocator.init(self.gpa);
        defer scratch.deinit();
        const sa = scratch.allocator();
        var ev_list: std.ArrayList(PersistedEvent) = .empty;
        var seq = self.applied_seq + 1;

        switch (failure.reason) {
            .transport, .rate_limit, .temporary => {
                if (self.retry.count >= Retry.max_retries or !std.meta.eql(self.retry.tools, self.active_tools)) {
                    try ev_list.append(sa, .{
                        .seq = .{ .value = seq },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .model_attempt = .{
                            .operation = failure.ticket.operation,
                            .attempt = failure.ticket.attempt,
                            .failure = failure.reason,
                            .usage = failure.usage,
                            .retry_count = self.retry.count,
                            .spent_ms = self.retry.spent_ms,
                        } },
                    });
                    seq += 1;
                    return self.appendAndCommitTurnFinish(sa, &ev_list, &seq, &.{}, .failed, "RetryUnavailable");
                }
                const delay = @max(failure.retry_after_ms, @as(u64, 200) << @intCast(self.retry.count));
                if (delay > Retry.max_wait_ms - self.retry.spent_ms) {
                    try ev_list.append(sa, .{
                        .seq = .{ .value = seq },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .model_attempt = .{
                            .operation = failure.ticket.operation,
                            .attempt = failure.ticket.attempt,
                            .failure = failure.reason,
                            .usage = failure.usage,
                            .retry_count = self.retry.count,
                            .spent_ms = self.retry.spent_ms,
                        } },
                    });
                    seq += 1;
                    return self.appendAndCommitTurnFinish(sa, &ev_list, &seq, &.{}, .failed, "RetryBudgetExceeded");
                }
                const due = try std.math.add(u64, self.now_ms, delay);
                const next_attempt = try std.math.add(u32, self.attempt, 1);
                try ev_list.append(sa, .{
                    .seq = .{ .value = seq },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .model_attempt = .{
                        .operation = failure.ticket.operation,
                        .attempt = next_attempt,
                        .failure = failure.reason,
                        .usage = failure.usage,
                        .retry_due_ms = due,
                        .retry_count = self.retry.count + 1,
                        .spent_ms = self.retry.spent_ms + delay,
                    } },
                });
                return self.commitEvents(ev_list.items, &.{});
            },
            .cancelled => {
                return self.commitTurnFinished(.cancelled, "");
            },
            else => {
                try ev_list.append(sa, .{
                    .seq = .{ .value = seq },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .model_attempt = .{
                        .operation = failure.ticket.operation,
                        .attempt = failure.ticket.attempt,
                        .failure = failure.reason,
                        .usage = failure.usage,
                        .retry_count = self.retry.count,
                        .spent_ms = self.retry.spent_ms,
                    } },
                });
                seq += 1;
                return self.appendAndCommitTurnFinish(sa, &ev_list, &seq, &.{}, .failed, @tagName(failure.reason));
            },
        }
    }

    fn handleModelResponse(self: *Thread, tkt: Ticket, response: model_mod.Response) ![]const Effect {
        if (response.calls.len > model_mod.Builder.max_calls) return self.commitTurnFinished(.failed, "BatchTooLarge");
        if (response.text.len > model_mod.Builder.max_bytes) return self.commitTurnFinished(.failed, "ResponseTooLarge");
        if (response.refused and response.calls.len != 0) return self.commitTurnFinished(.failed, "Refused");

        var remaining = model_mod.Builder.max_bytes - response.text.len;
        for (response.calls) |call| {
            if (call.name.len > model_mod.Builder.max_name or call.arguments.len > model_mod.Builder.max_arguments or
                call.name.len + call.arguments.len > remaining) return self.commitTurnFinished(.failed, "ResponseTooLarge");
            remaining -= call.name.len + call.arguments.len;
        }
        _ = try std.math.add(u64, self.operation, response.calls.len * (1 + codemode.max_calls) + 1);
        if (response.origins.len != 0 and response.origins.len != response.calls.len)
            return self.commitTurnFinished(.failed, "InvalidOrigin");

        var scratch = std.heap.ArenaAllocator.init(self.gpa);
        defer scratch.deinit();
        const sa = scratch.allocator();

        const calls = try sa.alloc(ev.CallRecord, response.calls.len);
        var next_op = self.operation;
        for (response.calls, calls, 0..) |call, *dst, i| {
            next_op += 1;
            const admitted = admitCall(sa, call) catch |err| switch (err) {
                error.OutOfMemory => return error.OutOfMemory,
                else => return self.commitTurnFinished(.failed, @errorName(err)),
            };
            var origin: ?model_mod.Origin = null;
            if (response.origins.len != 0) {
                var o = try response.origins[i].copy(sa);
                o.binding = self.active_model.bindingIdentity();
                o.provider = self.active_model.provider.name;
                o.binding_version = self.active_model.provider.version;
                o.model = self.active_model.name;
                origin = o;
            }
            dst.* = .{ .id = OperationId.fromU64(next_op), .action = admitted, .origin = origin };
        }

        const resp_event: PersistedEvent = .{
            .seq = .{ .value = self.applied_seq + 1 },
            .now_ms = .{ .value = self.now_ms },
            .data = .{ .model_response = .{
                .operation = tkt.operation,
                .attempt = tkt.attempt,
                .text = response.text,
                .calls = calls,
                .items = response.items,
                .refused = response.refused,
                .usage = response.usage,
                .usage_basis = if (response.usage_basis) |ub| .{ .value = ub } else null,
                .context_tokens = response.context_tokens,
            } },
        };

        var pub_evs: [2]PublicEvent = undefined;
        var pub_count: usize = 0;
        if (response.usage.input != null or response.usage.output != null or response.usage.total != null) {
            pub_evs[pub_count] = .{ .usage = .{ .ticket = tkt, .usage = response.usage } };
            pub_count += 1;
        }

        // No tool calls: either inject queued steering or complete Turn!
        if (calls.len == 0) {
            if (self.consumed < self.receipts.items.len) {
                var pending_ids: std.ArrayList(InputId) = .empty;
                for (self.receipts.items[self.consumed..]) |r| try pending_ids.append(sa, r.input.id);
                const req_op = OperationId.fromU64(try std.math.add(u64, self.operation, 1));
                const req_model = self.next_model orelse self.active_model;
                const evs = [_]PersistedEvent{
                    resp_event,
                    .{
                        .seq = .{ .value = self.applied_seq + 2 },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .request_prepared = .{
                            .operation = req_op,
                            .turn = TurnId.fromU64(self.turn),
                            .purpose = .conversation,
                            .inputs = pending_ids.items,
                            .config_revision = self.config_revision,
                            .tools = self.active_tools,
                            .model = req_model,
                        } },
                    },
                };
                return self.commitEvents(&evs, pub_evs[0..pub_count]);
            }
            const fin_ev: PersistedEvent = .{
                .seq = .{ .value = self.applied_seq + 2 },
                .now_ms = .{ .value = self.now_ms },
                .data = .{ .turn_finished = .{
                    .turn = TurnId.fromU64(self.turn),
                    .outcome = .ok,
                    .text = response.text,
                } },
            };
            pub_evs[pub_count] = .{ .turn_finished = .{
                .turn = TurnId.fromU64(self.turn),
                .outcome = .ok,
                .text = response.text,
            } };
            pub_count += 1;
            return self.commitEvents(&.{ resp_event, fin_ev }, pub_evs[0..pub_count]);
        }

        // Check if this is a pure uncommitted read-only batch (RFC-0004):
        // Replayable reads with no matching before_tool_call hook execute in memory
        // and commit at Step end or before any dependent mutation/hook!
        const all_uncommitted_reads = for (calls) |c| {
            if (!c.action.isReplayableRead() or !self.active_tools.contains(c.action) or
                self.options.before_tool_call.matches(c.action)) break false;
        } else true;

        if (all_uncommitted_reads) {
            try self.stageAndApply(resp_event);
            if (calls.len > 1 and self.phase == .parallel) {
                for (self.parallel) |slot| {
                    try self.pushEffect(.{ .tool = self.parallelCall(slot, false) });
                }
                return self.emittedEffects();
            }
            // Single replayable read
            const first = calls[0];
            try self.stageAndApply(.{
                .seq = .{ .value = self.applied_seq + 1 },
                .now_ms = .{ .value = self.now_ms },
                .data = .{ .tool_intent = .{
                    .operation = first.id,
                    .attempt = 1,
                    .action = first.action,
                } },
            });
            try self.pushEffect(.{ .tool = self.invocation(self.currentAction(), false) });
            return self.emittedEffects();
        }

        // Parallel reads where before_tool_call matched: commit model_response before emitting hooks!
        const concurrent_reads = calls.len > 1 and for (calls) |c| {
            if (!c.action.parallelSafe() or !self.active_tools.contains(c.action)) break false;
        } else true;
        if (concurrent_reads) {
            return self.commitEvents(&.{resp_event}, pub_evs[0..pub_count]);
        }

        // Batch includes mutation, execute, hook, disabled, or invalid call:
        // Stage model_response in memory first (or commit together with first boundary).
        try self.stageAndApply(resp_event);
        return self.advanceExecution();
    }

    fn handleHookResolved(self: *Thread, tkt: Ticket, outcome: HookOutcome, arguments: ?[]const u8) ![]const Effect {
        if (self.phase == .parallel) {
            for (self.parallel, 0..) |slot, si| {
                if (slot.stage != .hook or !std.meta.eql(slot.ticket, tkt)) continue;
                var scratch = std.heap.ArenaAllocator.init(self.gpa);
                defer scratch.deinit();
                const sa = scratch.allocator();
                const seq = self.applied_seq + 1;
                if (outcome == .proceed and self.active_tools.contains(slot.action)) {
                    if (arguments) |args| {
                        if (slot.ticket.attempt >= 16) return error.RewriteLimit;
                        const replacement = try self.rewritten(sa, slot.action, args);
                        if (!replacement.parallelSafe()) return error.UnsupportedRewrite;
                        const evs = [_]PersistedEvent{
                            .{
                                .seq = .{ .value = seq },
                                .now_ms = .{ .value = self.now_ms },
                                .data = .{ .hook_settled = .{
                                    .operation = tkt.operation,
                                    .attempt = tkt.attempt + 1,
                                    .parent = if (self.script) |s| s.parent.operation else null,
                                    .outcome = .proceed,
                                    .rewritten_action = replacement,
                                    .slot_index = @intCast(si),
                                } },
                            },
                            .{
                                .seq = .{ .value = seq + 1 },
                                .now_ms = .{ .value = self.now_ms },
                                .data = .{ .hook_requested = .{
                                    .operation = tkt.operation,
                                    .attempt = tkt.attempt + 1,
                                    .parent = if (self.script) |s| s.parent.operation else null,
                                    .stage = .before,
                                    .action = replacement,
                                    .slot_index = @intCast(si),
                                } },
                            },
                        };
                        return self.commitEvents(&evs, &.{});
                    }
                    const evs = [_]PersistedEvent{.{
                        .seq = .{ .value = seq },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .tool_intent = .{
                            .operation = tkt.operation,
                            .attempt = tkt.attempt,
                            .parent = if (self.script) |s| s.parent.operation else null,
                            .action = slot.action,
                            .slot_index = @intCast(si),
                        } },
                    }};
                    return self.commitEvents(&evs, &.{});
                }
                const evs = [_]PersistedEvent{.{
                    .seq = .{ .value = seq },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .tool_finished = .{
                        .operation = tkt.operation,
                        .attempt = tkt.attempt,
                        .parent = if (self.script) |s| s.parent.operation else null,
                        .result = .{ .outcome = .failed, .rejection = if (outcome == .failed) .hook_failed else .skipped },
                        .slot_index = @intCast(si),
                    } },
                }};
                return self.commitEvents(&evs, &.{});
            }
            return &.{};
        }

        if (self.phase != .hook or !std.meta.eql(self.ticket(), tkt)) return &.{};
        const action = self.currentAction();
        var scratch = std.heap.ArenaAllocator.init(self.gpa);
        defer scratch.deinit();
        const sa = scratch.allocator();
        const seq = self.applied_seq + 1;
        const parent = if (self.script) |s| s.parent.operation else null;

        if (outcome == .proceed and self.active_tools.contains(action)) {
            if (arguments) |args| {
                if (self.attempt >= 16) return error.RewriteLimit;
                const replacement = try self.rewritten(sa, action, args);
                const evs = [_]PersistedEvent{
                    .{
                        .seq = .{ .value = seq },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .hook_settled = .{
                            .operation = tkt.operation,
                            .attempt = tkt.attempt + 1,
                            .parent = parent,
                            .outcome = .proceed,
                            .rewritten_action = replacement,
                        } },
                    },
                    .{
                        .seq = .{ .value = seq + 1 },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .hook_requested = .{
                            .operation = tkt.operation,
                            .attempt = tkt.attempt + 1,
                            .parent = parent,
                            .stage = .before,
                            .action = replacement,
                        } },
                    },
                };
                return self.commitEvents(&evs, &.{});
            }
            return self.dispatchAction(sa, tkt, parent, action);
        }
        const rej: Rejection = switch (outcome) {
            .skip => .skipped,
            .failed => .hook_failed,
            .proceed => .disabled,
        };
        try self.stageAndApply(.{
            .seq = .{ .value = seq },
            .now_ms = .{ .value = self.now_ms },
            .data = .{ .tool_finished = .{
                .operation = tkt.operation,
                .attempt = tkt.attempt,
                .parent = parent,
                .result = .{ .outcome = .failed, .rejection = rej },
                .batch_end = parent == null and self.next == self.actions.len,
            } },
        });
        return self.advanceExecution();
    }

    fn handleTransformed(self: *Thread, tkt: Ticket, text_opt: ?[]const u8) ![]const Effect {
        const text = text_opt orelse "Result transformation failed";
        if (text.len > codemode.max_output) return error.OutputLimit;

        if (self.phase == .parallel) {
            for (self.parallel, 0..) |slot, si| {
                if (slot.stage != .after or !std.meta.eql(slot.ticket, tkt)) continue;
                try self.stageAndApply(.{
                    .seq = .{ .value = self.applied_seq + 1 },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .tool_finished = .{
                        .operation = tkt.operation,
                        .attempt = tkt.attempt,
                        .parent = if (self.script) |s| s.parent.operation else null,
                        .result = slot.result.?,
                        .display_text = text,
                        .slot_index = @intCast(si),
                    } },
                });
                if (self.parallel.len == 0) return self.advanceExecution();
                return self.commitEvents(&.{}, &.{});
            }
            return &.{};
        }

        if (self.phase != .after or !std.meta.eql(self.ticket(), tkt)) return &.{};
        const parent = if (self.script) |s| s.parent.operation else null;
        try self.stageAndApply(.{
            .seq = .{ .value = self.applied_seq + 1 },
            .now_ms = .{ .value = self.now_ms },
            .data = .{ .tool_finished = .{
                .operation = tkt.operation,
                .attempt = tkt.attempt,
                .parent = parent,
                .result = self.actual.?,
                .display_text = text,
                .batch_end = parent == null and self.next == self.actions.len,
            } },
        });
        return self.advanceExecution();
    }

    fn handleToolResult(self: *Thread, tkt: Ticket, raw_value: Result, log: ?ShellLogRecord) ![]const Effect {
        if (self.phase == .parallel) {
            for (self.parallel, 0..) |slot, si| {
                if (slot.stage != .tool or !std.meta.eql(slot.ticket, tkt)) continue;
                const checked = try self.validateIncomingResult(raw_value);
                if (self.options.after_tool_call.matches(slot.action)) {
                    // RFC-0003: Commit actual result BEFORE emitting after_tool_call hook!
                    const evs = [_]PersistedEvent{.{
                        .seq = .{ .value = self.applied_seq + 1 },
                        .now_ms = .{ .value = self.now_ms },
                        .data = .{ .hook_requested = .{
                            .operation = tkt.operation,
                            .attempt = tkt.attempt,
                            .parent = if (self.script) |s| s.parent.operation else null,
                            .stage = .after,
                            .action = slot.action,
                            .actual = checked,
                            .slot_index = @intCast(si),
                        } },
                    }};
                    return self.commitEvents(&evs, &.{});
                }
                try self.stageAndApply(.{
                    .seq = .{ .value = self.applied_seq + 1 },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .tool_finished = .{
                        .operation = tkt.operation,
                        .attempt = tkt.attempt,
                        .parent = if (self.script) |s| s.parent.operation else null,
                        .result = checked,
                        .slot_index = @intCast(si),
                    } },
                });
                if (self.parallel.len == 0) return self.advanceExecution();
                // Still waiting for sibling parallel reads — no forced commit yet!
                return &.{};
            }
            return &.{};
        }

        if ((self.phase != .tool and self.phase != .uncertain and self.phase != .resolving_mutation) or
            !std.meta.eql(self.ticket(), tkt)) return &.{};
        const checked = try self.validateIncomingResult(raw_value);
        const parent = if (self.script) |s| s.parent.operation else null;
        const action = self.currentAction();

        if (log) |entry| {
            if (action != .shell or entry.message != self.history.items.len + 1 or entry.record_seq != self.applied_seq + 1 or entry.expired_seq != 0)
                return error.InvalidShellLog;
        }
        if (self.phase == .resolving_mutation) {
            var scratch = std.heap.ArenaAllocator.init(self.gpa);
            defer scratch.deinit();
            const sa = scratch.allocator();
            var ev_list: std.ArrayList(PersistedEvent) = .empty;
            var seq = self.applied_seq + 1;
            if (self.script) |s| {
                try ev_list.append(sa, .{
                    .seq = .{ .value = seq },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .tool_finished = .{
                        .operation = tkt.operation,
                        .attempt = tkt.attempt,
                        .parent = s.parent.operation,
                        .result = checked,
                        .shell_log = log,
                    } },
                });
                seq += 1;
                try ev_list.append(sa, .{
                    .seq = .{ .value = seq },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .tool_finished = .{
                        .operation = s.parent.operation,
                        .attempt = s.parent.attempt,
                        .result = .{ .outcome = .cancelled },
                        .batch_end = self.next == self.actions.len,
                    } },
                });
                seq += 1;
            } else {
                try ev_list.append(sa, .{
                    .seq = .{ .value = seq },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .tool_finished = .{
                        .operation = tkt.operation,
                        .attempt = tkt.attempt,
                        .result = checked,
                        .shell_log = log,
                        .batch_end = self.next == self.actions.len,
                    } },
                });
                seq += 1;
            }
            try self.appendCancelRemaining(sa, &ev_list, &seq);
            return self.appendAndCommitTurnFinish(sa, &ev_list, &seq, &.{}, .cancelled, "");
        }

        if (self.options.after_tool_call.matches(action)) {
            // RFC-0003: Commit actual result BEFORE emitting after_tool_call hook!
            const evs = [_]PersistedEvent{.{
                .seq = .{ .value = self.applied_seq + 1 },
                .now_ms = .{ .value = self.now_ms },
                .data = .{ .hook_requested = .{
                    .operation = tkt.operation,
                    .attempt = tkt.attempt,
                    .parent = parent,
                    .stage = .after,
                    .action = action,
                    .actual = checked,
                    .shell_log = log,
                } },
            }};
            return self.commitEvents(&evs, &.{});
        }

        try self.stageAndApply(.{
            .seq = .{ .value = self.applied_seq + 1 },
            .now_ms = .{ .value = self.now_ms },
            .data = .{ .tool_finished = .{
                .operation = tkt.operation,
                .attempt = tkt.attempt,
                .parent = parent,
                .result = checked,
                .shell_log = log,
                .batch_end = parent == null and self.next == self.actions.len,
            } },
        });
        return self.advanceExecution();
    }

    // -------------------------------------------------------------------------
    // Core execution loop (advances script / tool batch -> commit or read)
    // -------------------------------------------------------------------------

    const ExecError = error{
        OutOfMemory,
        Corrupt,
        InvalidState,
        InvalidSequence,
        UnsupportedVersion,
        TooLarge,
        InvalidPath,
        InvalidImage,
        ImageTooLarge,
        InvalidArguments,
        RewriteLimit,
        UnsupportedRewrite,
        DuplicateInput,
        UnknownTicket,
        StorageBlocked,
        WriteFailed,
        Overflow,
        InvalidModel,
        InvalidBinding,
        InvalidModelLimit,
        InvalidReasoning,
        BatchTooLarge,
        EmptyBatch,
        InvalidIdentifier,
        TooManyItems,
        InvalidPosition,
        InvalidContinuation,
        InvalidPart,
        SnapshotMismatch,
        OutputLimit,
        ImageLimit,
        JournalLimit,
        NoPendingCall,
        BlobTooLarge,
        ReferenceLimit,
    };

    fn advanceExecution(self: *Thread) ExecError![]const Effect {
        var scratch = std.heap.ArenaAllocator.init(self.gpa);
        defer scratch.deinit();
        const sa = scratch.allocator();

        while (self.script != null or self.next < self.actions.len) {
            var parent: ?OperationId = null;
            var action: Action = undefined;
            var op_id: OperationId = undefined;

            if (self.script) |script| {
                parent = script.parent.operation;
                if (!self.active_tools.execute) {
                    self.dropMachine();
                    if (try self.finishScriptStage(.{ .outcome = .failed, .rejection = .script_failed, .text = "ScriptDisabled" })) |eff|
                        return eff;
                    continue;
                }
                const suspended = self.phase == .timer;
                if (suspended) self.phase = .tool;
                const progress = script.next(self.gpa, self.batchArena(), suspended, &self.machine) catch |err| {
                    if (err == error.OutOfMemory) return error.OutOfMemory;
                    if (try self.finishScriptStage(.{ .outcome = .failed, .rejection = .script_failed, .text = @errorName(err) })) |eff|
                        return eff;
                    continue;
                };
                switch (progress) {
                    .yielded => {
                        const sc_ev = try self.makeScriptCheckpointEvent(sa, script, true, &.{});
                        return self.commitEvents(&.{sc_ev}, &.{});
                    },
                    .end => |owned_res| {
                        defer self.freeResult(owned_res);
                        if (try self.finishScriptStage(owned_res)) |eff| return eff;
                        continue;
                    },
                    .batch => |children| {
                        const slots = try sa.alloc(ev.ScriptSlotRecord, children.len);
                        var any_hook = false;
                        for (children, slots) |pending_call, *slot| {
                            if (!self.active_tools.contains(pending_call.action)) {
                                if (try self.finishScriptStage(.{ .outcome = .failed, .rejection = .script_failed, .text = "ToolDisabled" })) |eff|
                                    return eff;
                                continue;
                            }
                            self.operation += 1;
                            const need_hook = self.options.before_tool_call.matches(pending_call.action);
                            if (need_hook) any_hook = true;
                            slot.* = .{
                                .ticket = .{ .thread = self.id, .operation = OperationId.fromU64(self.operation), .attempt = 1 },
                                .action = pending_call.action,
                                .stage = if (need_hook) .hook else .tool,
                                .pending = pending_call,
                            };
                        }
                        const sc_ev = try self.makeScriptCheckpointEvent(sa, script, false, slots);
                        if (any_hook) {
                            return self.commitEvents(&.{sc_ev}, &.{});
                        }
                        // Uncommitted parallel reads inside script!
                        try self.stageAndApply(sc_ev);
                        for (self.parallel) |slot| {
                            try self.pushEffect(.{ .tool = self.parallelCall(slot, false) });
                        }
                        return self.emittedEffects();
                    },
                    .child => |child_action| {
                        self.operation += 1;
                        self.attempt = 1;
                        op_id = OperationId.fromU64(self.operation);
                        action = child_action;
                    },
                }
            } else {
                action = self.actions[self.next];
                self.operation += 1;
                self.attempt = 1;
                op_id = OperationId.fromU64(self.operation);
                // Record the direct call in history via next event.
                try self.ensureCallInHistory(op_id, action);
            }

            if (action == .invalid) {
                try self.stageAndApply(.{
                    .seq = .{ .value = self.applied_seq + 1 },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .tool_finished = .{
                        .operation = op_id,
                        .attempt = 1,
                        .parent = parent,
                        .result = .{ .outcome = .failed, .rejection = .invalid_arguments, .text = action.invalid.reason },
                        .batch_end = parent == null and self.next == self.actions.len,
                    } },
                });
                continue;
            }
            if (!self.active_tools.contains(action)) {
                try self.stageAndApply(.{
                    .seq = .{ .value = self.applied_seq + 1 },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .tool_finished = .{
                        .operation = op_id,
                        .attempt = 1,
                        .parent = parent,
                        .result = .{ .outcome = .failed, .rejection = .disabled },
                        .batch_end = parent == null and self.next == self.actions.len,
                    } },
                });
                continue;
            }
            const tkt: Ticket = .{ .thread = self.id, .operation = op_id, .attempt = 1 };
            if (self.options.before_tool_call.matches(action)) {
                // RFC-0003 / RFC-0004: Commit dependencies + script delivery prefix + hook_requested before emitting hook!
                var ev_list: std.ArrayList(PersistedEvent) = .empty;
                var seq = self.applied_seq + 1;
                if (self.script) |script| {
                    var sc = try self.makeScriptCheckpointEvent(sa, script, false, &.{});
                    sc.seq = .{ .value = seq };
                    try ev_list.append(sa, sc);
                    seq += 1;
                }
                try ev_list.append(sa, .{
                    .seq = .{ .value = seq },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .hook_requested = .{
                        .operation = op_id,
                        .attempt = 1,
                        .parent = parent,
                        .stage = .before,
                        .action = action,
                    } },
                });
                return self.commitEvents(ev_list.items, &.{});
            }
            return self.dispatchAction(sa, tkt, parent, action);
        }

        // All calls in this step settled — prepare next model request and flush commit!
        var pending_ids: std.ArrayList(InputId) = .empty;
        for (self.receipts.items[self.consumed..]) |r| try pending_ids.append(sa, r.input.id);
        const req_op = OperationId.fromU64(try std.math.add(u64, self.operation, 1));
        const req_model = self.next_model orelse self.active_model;
        const req_ev: PersistedEvent = .{
            .seq = .{ .value = self.applied_seq + 1 },
            .now_ms = .{ .value = self.now_ms },
            .data = .{ .request_prepared = .{
                .operation = req_op,
                .turn = TurnId.fromU64(self.turn),
                .purpose = .conversation,
                .inputs = pending_ids.items,
                .config_revision = self.config_revision,
                .tools = self.active_tools,
                .model = req_model,
            } },
        };
        return self.commitEvents(&.{req_ev}, &.{});
    }

    fn dispatchAction(self: *Thread, sa: Allocator, tkt: Ticket, parent: ?OperationId, action: Action) ![]const Effect {
        // Internal history:// / blob:// reads and history.search execute in-core.
        if ((action == .read and history_mod.internal(action.read.path)) or
            (action == .external and std.mem.eql(u8, action.external.name, "history.search")))
        {
            const value = self.lookupHistory(sa, action) catch |err| blk: {
                if (err == error.OutOfMemory) return error.OutOfMemory;
                break :blk Result{ .outcome = .failed, .text = @errorName(err) };
            };
            if (self.options.after_tool_call.matches(action)) {
                var ev_list: std.ArrayList(PersistedEvent) = .empty;
                var seq = self.applied_seq + 1;
                if (self.script) |script| {
                    var sc = try self.makeScriptCheckpointEvent(sa, script, false, &.{});
                    sc.seq = .{ .value = seq };
                    try ev_list.append(sa, sc);
                    seq += 1;
                }
                try ev_list.append(sa, .{
                    .seq = .{ .value = seq },
                    .now_ms = .{ .value = self.now_ms },
                    .data = .{ .hook_requested = .{
                        .operation = tkt.operation,
                        .attempt = tkt.attempt,
                        .parent = parent,
                        .stage = .after,
                        .action = action,
                        .actual = value,
                    } },
                });
                return self.commitEvents(ev_list.items, &.{});
            }
            try self.stageAndApply(.{
                .seq = .{ .value = self.applied_seq + 1 },
                .now_ms = .{ .value = self.now_ms },
                .data = .{ .tool_finished = .{
                    .operation = tkt.operation,
                    .attempt = tkt.attempt,
                    .parent = parent,
                    .result = value,
                    .batch_end = parent == null and self.next == self.actions.len,
                } },
            });
            return self.advanceExecution();
        }

        if (action == .execute) {
            self.script = Script.start(
                self.batchArena(),
                tkt,
                self.active_tools,
                self.options.seed,
                self.options.bindings,
                self.options.external,
                action.execute.code,
                self.now_ms,
            ) catch |err| {
                if (err == error.OutOfMemory) return error.OutOfMemory;
                if (try self.finishScriptStage(.{ .outcome = .failed, .rejection = .script_failed, .text = @errorName(err) })) |eff|
                    return eff;
                return self.advanceExecution();
            };
            return self.advanceExecution();
        }

        // Side-effecting action: MUST commit dependencies + script delivery prefix + tool_intent BEFORE dispatch!
        if (action.mayMutate()) {
            var ev_list: std.ArrayList(PersistedEvent) = .empty;
            var seq = self.applied_seq + 1;
            if (self.script) |script| {
                var sc = try self.makeScriptCheckpointEvent(sa, script, false, &.{});
                sc.seq = .{ .value = seq };
                try ev_list.append(sa, sc);
                seq += 1;
            }
            try ev_list.append(sa, .{
                .seq = .{ .value = seq },
                .now_ms = .{ .value = self.now_ms },
                .data = .{ .tool_intent = .{
                    .operation = tkt.operation,
                    .attempt = tkt.attempt,
                    .parent = parent,
                    .action = action,
                    .expected_digest = if (self.expected_file_digest) |d| .{ .bytes = d } else null,
                } },
            });
            return self.commitEvents(ev_list.items, &.{});
        }

        // Replayable read-only tool: execute without waiting for a commit!
        try self.stageAndApply(.{
            .seq = .{ .value = self.applied_seq + 1 },
            .now_ms = .{ .value = self.now_ms },
            .data = .{ .tool_intent = .{
                .operation = tkt.operation,
                .attempt = tkt.attempt,
                .parent = parent,
                .action = action,
            } },
        });
        try self.pushEffect(.{ .tool = self.invocation(action, false) });
        return self.emittedEffects();
    }

    fn finishScriptStage(self: *Thread, result: Result) !?[]const Effect {
        const parent = if (self.script) |s| s.parent else self.ticket();
        const parent_action = self.actions[self.next - 1];
        if (self.options.after_tool_call.matches(parent_action)) {
            self.script = null;
            const evs = [_]PersistedEvent{.{
                .seq = .{ .value = self.applied_seq + 1 },
                .now_ms = .{ .value = self.now_ms },
                .data = .{ .hook_requested = .{
                    .operation = parent.operation,
                    .attempt = parent.attempt,
                    .stage = .after,
                    .action = parent_action,
                    .actual = result,
                } },
            }};
            return try self.commitEvents(&evs, &.{});
        }
        try self.stageAndApply(.{
            .seq = .{ .value = self.applied_seq + 1 },
            .now_ms = .{ .value = self.now_ms },
            .data = .{ .tool_finished = .{
                .operation = parent.operation,
                .attempt = parent.attempt,
                .result = result,
                .batch_end = self.next == self.actions.len,
            } },
        });
        return null;
    }

    fn makeScriptCheckpointEvent(self: *Thread, sa: Allocator, script: *const Script, yielded: bool, slots: []const ev.ScriptSlotRecord) !PersistedEvent {
        const irefs = try sa.alloc(ev.ImageRef, script.images.len);
        for (script.images, irefs) |img, *dst| {
            const ref = try self.blob_store.put(self.gpa, img.data);
            dst.* = .{
                .format = img.format,
                .width = img.width,
                .height = img.height,
                .digest = .{ .bytes = ref.digest },
            };
        }
        return .{
            .seq = .{ .value = self.applied_seq + 1 },
            .now_ms = .{ .value = self.now_ms },
            .data = .{ .script_checkpoint = .{
                .parent = script.parent,
                .input = script.input,
                .entries = script.entries.items,
                .cursor = script.cursor,
                .pending = script.pending,
                .yielded = yielded,
                .images = irefs,
                .slots = slots,
            } },
        };
    }

    // -------------------------------------------------------------------------
    // Commit pipeline (memory immediate vs durable commit-gated)
    // -------------------------------------------------------------------------

    fn stageAndApply(self: *Thread, event: PersistedEvent) !void {
        var arena = std.heap.ArenaAllocator.init(self.gpa);
        errdefer arena.deinit();
        const cloned = try cloneEvent(arena.allocator(), event);
        try self.staged.ensureUnusedCapacity(self.gpa, 1);
        try self.apply(cloned);
        self.staged.appendAssumeCapacity(.{ .arena = arena, .event = cloned });
    }

    fn commitTurnFinished(self: *Thread, outcome: Outcome, text: []const u8) ![]const Effect {
        var scratch = std.heap.ArenaAllocator.init(self.gpa);
        defer scratch.deinit();
        const sa = scratch.allocator();
        var ev_list: std.ArrayList(PersistedEvent) = .empty;
        var seq = self.applied_seq + 1;
        return self.appendAndCommitTurnFinish(sa, &ev_list, &seq, &.{}, outcome, text);
    }

    fn appendCancelRemaining(self: *const Thread, sa: Allocator, ev_list: *std.ArrayList(PersistedEvent), seq: *u64) !void {
        var idx = self.next;
        var op = self.operation;
        while (idx < self.actions.len) : (idx += 1) {
            op += 1;
            try ev_list.append(sa, .{
                .seq = .{ .value = seq.* },
                .now_ms = .{ .value = self.now_ms },
                .data = .{ .tool_finished = .{
                    .operation = OperationId.fromU64(op),
                    .attempt = 1,
                    .result = .{ .outcome = .cancelled },
                    .batch_end = idx + 1 == self.actions.len,
                } },
            });
            seq.* += 1;
        }
    }

    fn appendAndCommitTurnFinish(
        self: *Thread,
        sa: Allocator,
        ev_list: *std.ArrayList(PersistedEvent),
        seq: *u64,
        cancels: []const Ticket,
        outcome: Outcome,
        text: []const u8,
    ) ![]const Effect {
        const unprocessed = try sa.dupe(InputId, self.queued_ids.items);
        try ev_list.append(sa, .{
            .seq = .{ .value = seq.* },
            .now_ms = .{ .value = self.now_ms },
            .data = .{ .turn_finished = .{
                .turn = TurnId.fromU64(self.turn),
                .outcome = outcome,
                .text = text,
                .unprocessed = unprocessed,
            } },
        });
        seq.* += 1;
        const pub_fin: PublicEvent = .{ .turn_finished = .{
            .turn = TurnId.fromU64(self.turn),
            .outcome = outcome,
            .text = text,
            .unprocessed = unprocessed,
        } };
        return self.commitEventsWithCancels(ev_list.items, &.{pub_fin}, cancels);
    }

    fn commitEvents(self: *Thread, new_events: []const PersistedEvent, pub_events: []const PublicEvent) ![]const Effect {
        return self.commitEventsWithCancels(new_events, pub_events, &.{});
    }

    fn commitEventsWithCancels(
        self: *Thread,
        new_events: []const PersistedEvent,
        pub_events: []const PublicEvent,
        cancels: []const Ticket,
    ) ![]const Effect {
        // Combine any uncommitted staged prefix + new_events into one atomic batch.
        const total = self.staged.items.len + new_events.len;
        if (total == 0) {
            for (cancels) |c| try self.pushEffect(.{ .cancel = c });
            return self.emittedEffects();
        }

        var blobs_arena = std.heap.ArenaAllocator.init(self.gpa);
        var transfer_owned = false;
        errdefer if (!transfer_owned) blobs_arena.deinit();
        var events_arena = std.heap.ArenaAllocator.init(self.gpa);
        errdefer if (!transfer_owned) events_arena.deinit();

        const ea = events_arena.allocator();
        const ba = blobs_arena.allocator();

        var all_wire = try ea.alloc(PersistedEvent, total);
        var pending_clone = try ea.alloc(PersistedEvent, new_events.len);
        var blob_digests: std.ArrayList(HexDigest) = .empty;
        var blob_entries: std.ArrayList(ev.BlobEntry) = .empty;

        for (self.staged.items, 0..) |st, i| {
            all_wire[i] = try self.externalizeEventBlobs(ea, ba, st.event, &blob_digests, &blob_entries);
        }
        for (new_events, 0..) |ne, i| {
            pending_clone[i] = try cloneEvent(ea, ne);
            all_wire[self.staged.items.len + i] = try self.externalizeEventBlobs(ea, ba, pending_clone[i], &blob_digests, &blob_entries);
        }

        const encoded = try ev.encodeBatch(self.gpa, self.prefix_digest, self.committed_seq, all_wire, blob_digests.items);
        errdefer if (!transfer_owned) self.gpa.free(encoded.jsonl);

        // Clone public events into events_arena so they survive across durable ack.
        const pub_clone = try ea.alloc(PublicEvent, pub_events.len);
        for (pub_events, pub_clone) |pe, *dst| dst.* = try clonePublicEvent(ea, pe);

        // Both storage modes share the publication path. An in-memory
        // transition acknowledges its candidate without crossing the host ABI.
        const cancel_clone = try ea.dupe(Ticket, cancels);
        try self.effects.ensureUnusedCapacity(self.effect_arena.allocator(), 1);
        if (self.effects.items.len >= max_effects) return error.BatchTooLarge;
        const commit_ticket = try self.nextInternalTicket();
        transfer_owned = true;
        self.pending_commit = .{
            .ticket = commit_ticket,
            .expected_seq = encoded.expected_seq,
            .end_seq = encoded.end_seq,
            .digest = encoded.digest,
            .jsonl = encoded.jsonl,
            .blobs_arena = blobs_arena,
            .blobs = blob_entries.items,
            .events_arena = events_arena,
            .pending_events = pending_clone,
            .public_events = pub_clone,
            .cancels = cancel_clone,
            .staged_prefix_count = self.staged.items.len,
            .committed_status = self.liveStatus(),
        };
        if (!self.options.durable) {
            errdefer if (!self.restore_required) {
                self.pending_commit.?.deinit(self.gpa);
                self.pending_commit = null;
            };
            return self.finalizeCommit();
        }
        const pc = &self.pending_commit.?;
        try self.pushEffect(.{ .commit = .{
            .ticket = pc.ticket,
            .expected_seq = pc.expected_seq,
            .end_seq = pc.end_seq,
            .digest = pc.digest,
            .jsonl = pc.jsonl,
            .blobs = pc.blobs,
        } });
        return self.emittedEffects();
    }

    fn schedulePostCommitEffects(self: *Thread, committed_events: []const PersistedEvent) !void {
        // Check for any cancel_requested or hook invalidations in committed_events.
        for (committed_events) |ce| {
            if (ce.data == .cancel_requested) {
                if (self.phase == .resolving_mutation) {
                    try self.pushEffect(.{ .cancel = self.ticket() });
                    return;
                }
            }
        }
        // Inspect the newly committed state and schedule the next operational Effect(s)!
        switch (self.phase) {
            .idle => {},
            .model_request => {
                if (self.retry.due_ms) |due| {
                    for (committed_events) |ce| {
                        if (ce.data == .model_attempt and ce.data.model_attempt.retry_due_ms != null) {
                            try self.pushEffect(.{ .timer = .{
                                .ticket = self.ticket(),
                                .kind = .retry,
                                .due_ms = due,
                            } });
                            break;
                        }
                    }
                } else {
                    // Only emit model request if this batch prepared/retried a request or finished a turn-opening prompt!
                    for (committed_events) |ce| {
                        if (ce.data == .request_prepared or (ce.data == .model_attempt and ce.data.model_attempt.retry_due_ms == null)) {
                            try self.pushEffect(self.modelEffect());
                            break;
                        }
                    }
                }
            },
            .hook => {
                for (committed_events) |ce| {
                    if (ce.data == .hook_requested and ce.data.hook_requested.stage == .before) {
                        try self.pushEffect(.{ .hook = .{
                            .call = self.invocation(self.currentAction(), false),
                            .stage = .before,
                        } });
                        break;
                    }
                }
            },
            .after => {
                for (committed_events) |ce| {
                    if (ce.data == .hook_requested and ce.data.hook_requested.stage == .after) {
                        try self.pushEffect(.{ .hook = .{
                            .call = self.invocation(self.currentAction(), false),
                            .stage = .after,
                            .actual = self.actual,
                        } });
                        break;
                    }
                }
            },
            .tool => {
                for (committed_events) |ce| {
                    if (ce.data == .tool_intent) {
                        try self.pushEffect(.{ .tool = self.invocation(self.currentAction(), false) });
                        break;
                    }
                }
            },
            .timer => {
                if (self.script) |s| {
                    try self.pushEffect(.{ .timer = .{
                        .ticket = s.parent,
                        .kind = .script,
                        .jobs = s.cursor,
                    } });
                }
            },
            .parallel => {
                // Emit effects for slots touched by this batch.
                for (committed_events) |ce| switch (ce.data) {
                    .model_response, .script_checkpoint => {
                        for (self.parallel) |slot| {
                            if (slot.stage == .done) continue;
                            const call = self.parallelCall(slot, false);
                            switch (slot.stage) {
                                .hook => try self.pushEffect(.{ .hook = .{ .call = call, .stage = .before } }),
                                .tool => try self.pushEffect(.{ .tool = call }),
                                .after => try self.pushEffect(.{ .hook = .{ .call = call, .stage = .after, .actual = slot.result } }),
                                .done => unreachable,
                            }
                        }
                    },
                    .hook_requested => |hr| if (hr.slot_index) |si| {
                        const slot = self.parallel[si];
                        try self.pushEffect(.{ .hook = .{
                            .call = self.parallelCall(slot, false),
                            .stage = hr.stage,
                            .actual = if (hr.stage == .after) slot.result else null,
                        } });
                    },
                    .tool_intent => |ti| if (ti.slot_index) |si| {
                        try self.pushEffect(.{ .tool = self.parallelCall(self.parallel[si], false) });
                    },
                    else => {},
                };
            },
            .uncertain, .resolving_mutation => {},
        }
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    fn externalizeEventBlobs(
        self: *Thread,
        ea: Allocator,
        ba: Allocator,
        event: PersistedEvent,
        digests: *std.ArrayList(HexDigest),
        entries: *std.ArrayList(ev.BlobEntry),
    ) !PersistedEvent {
        var out = event;
        switch (out.data) {
            .tool_finished => |*tf| {
                if (tf.result.image) |img| {
                    const ref = try self.blob_store.put(self.gpa, img.data);
                    const copy = try ba.dupe(u8, img.data);
                    try digests.append(ba, .{ .bytes = ref.digest });
                    try entries.append(ba, .{ .digest = ref.digest, .bytes = copy });
                    tf.result.image_ref = .{
                        .format = img.format,
                        .width = img.width,
                        .height = img.height,
                        .digest = .{ .bytes = ref.digest },
                    };
                    tf.result.image = null;
                }
            },
            .hook_requested => |*hr| {
                if (hr.actual) |*act| if (act.image) |img| {
                    const ref = try self.blob_store.put(self.gpa, img.data);
                    const copy = try ba.dupe(u8, img.data);
                    try digests.append(ba, .{ .bytes = ref.digest });
                    try entries.append(ba, .{ .digest = ref.digest, .bytes = copy });
                    act.image_ref = .{
                        .format = img.format,
                        .width = img.width,
                        .height = img.height,
                        .digest = .{ .bytes = ref.digest },
                    };
                    act.image = null;
                };
            },
            .script_checkpoint => |sc| {
                for (sc.images) |iref| {
                    if (self.blob_store.blobs.get(iref.digest.bytes)) |blob| {
                        const copy = try ba.dupe(u8, blob.bytes);
                        try digests.append(ba, iref.digest);
                        try entries.append(ba, .{ .digest = iref.digest.bytes, .bytes = copy });
                    }
                }
            },
            else => {},
        }
        _ = ea;
        return out;
    }

    fn validateIncomingResult(self: *const Thread, value: Result) !Result {
        if (value.image) |supplied| {
            if (!self.active_model.capabilities.image_input) {
                return .{ .outcome = .failed, .text = "ImageInputUnsupported", .version = value.version };
            }
            const img = try model_mod.Image.inspect(supplied.data) orelse return error.InvalidImage;
            if (img.format != supplied.format or img.width != supplied.width or img.height != supplied.height)
                return error.InvalidImage;
        }
        return value;
    }

    pub fn copyStoredResult(self: *Thread, value: Result) !Result {
        var result = value;
        if (result.image == null) if (result.image_ref) |iref| {
            if (self.blob_store.blobs.get(iref.digest.bytes)) |blob| {
                result.image = .{ .format = iref.format, .width = iref.width, .height = iref.height, .data = blob.bytes };
            }
        };
        if (result.image) |supplied| {
            const image = try model_mod.Image.inspect(supplied.data) orelse return error.InvalidImage;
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

    fn hydrateOwnedResult(self: *Thread, value: Result) !Result {
        return self.copyStoredResult(value);
    }

    fn hydrateSlotResult(self: *Thread, a: Allocator, value: Result) !Result {
        var res = value;
        if (res.image == null) if (res.image_ref) |iref| {
            if (self.blob_store.blobs.get(iref.digest.bytes)) |blob| {
                res.image = .{ .format = iref.format, .width = iref.width, .height = iref.height, .data = try a.dupe(u8, blob.bytes) };
            }
        };
        res.text = try a.dupe(u8, res.text);
        if (res.output_path) |p| res.output_path = try copyOutputPath(a, p);
        return res;
    }

    fn saveSlotResult(self: *Thread, value: Result) !Result {
        if (value.text.len > 1024 * 1024) return error.OutputLimit;
        var result = value;
        if (result.image == null) if (result.image_ref) |iref| {
            if (self.blob_store.blobs.get(iref.digest.bytes)) |blob| {
                result.image = .{ .format = iref.format, .width = iref.width, .height = iref.height, .data = blob.bytes };
            }
        };
        if (result.image) |image| {
            if (!self.active_model.capabilities.image_input) return .{ .outcome = .failed, .rejection = .disabled };
            const checked = try model_mod.Image.inspect(image.data) orelse return error.InvalidImage;
            result.image = checked;
            result.image.?.data = try self.batchArena().dupe(u8, image.data);
        }
        if (result.output_path) |p| result.output_path = try copyOutputPath(self.batchArena(), p);
        result.text = try self.batchArena().dupe(u8, result.text);
        return result;
    }

    fn cloneMessage(self: *Thread, a: Allocator, msg: Message) !Message {
        return switch (msg) {
            .user => |u| .{ .user = .{ .id = u.id, .text = try a.dupe(u8, u.text), .pipe_offset = u.pipe_offset } },
            .assistant => |t| .{ .assistant = try a.dupe(u8, t) },
            .call => |c| .{ .call = .{
                .id = c.id,
                .action = try copyAction(a, c.action),
                .origin = if (c.origin) |o| try o.copy(a) else null,
            } },
            .result => |r| .{ .result = .{
                .id = r.id,
                .value = try self.copyStoredResult(r.value),
                .batch_end = r.batch_end,
            } },
            .reply => |rep| .{ .reply = try model_mod.Reply.copy(a, rep.binding, try a.dupe(u8, rep.text), rep.items) },
        };
    }

    fn lookupHistory(self: *Thread, arena: Allocator, action: Action) !Result {
        const messages = if (self.history.items.len > 0) self.history.items[0 .. self.history.items.len - 1] else &.{};
        if (action == .read) {
            const r = action.read;
            if (std.mem.startsWith(u8, r.path, "blob://")) {
                if (!self.active_model.capabilities.image_input) return error.ImageInputUnsupported;
                if (r.offset != 1 or r.limit != 2000) return error.ImageRangeUnsupported;
                return .{ .outcome = .ok, .image = try history_mod.attachmentWithIds(self.history_ids, messages, r.path) };
            }
            return .{ .outcome = .ok, .text = try history_mod.readWithIds(self.history_ids, arena, messages, r.path) };
        }
        const query = try std.json.parseFromSliceLeaky(struct { query: []const u8, offset: u64 = 0, limit: usize = 10 }, arena, action.external.arguments, .{});
        return .{ .outcome = .ok, .text = try history_mod.searchWithIds(self.history_ids, arena, messages, query.query, query.offset, query.limit) };
    }

    fn rewritten(self: *Thread, arena: Allocator, action: Action, args: []const u8) !Action {
        if (args.len > model_mod.Builder.max_arguments) return error.ResponseTooLarge;
        if (action == .external) {
            const ext = action.external;
            if (std.mem.eql(u8, ext.name, "history.search")) return error.UnsupportedRewrite;
            if (self.script) |script| {
                for (script.input.bindings) |binding| {
                    if (!std.mem.eql(u8, binding.name, ext.name)) continue;
                    try binding.validate(arena, args);
                    break;
                } else try (registry.Binding{ .name = ext.name, .version = ext.version }).validate(arena, args);
            }
            var replacement = action;
            replacement.external.arguments = try arena.dupe(u8, args);
            return replacement;
        }
        return decodeAction(arena, .{ .name = @tagName(action), .arguments = args });
    }

    fn currentAction(self: *const Thread) Action {
        if (self.script) |script| return script.pending.?.action;
        return self.actions[self.next - 1];
    }

    fn invocation(self: *const Thread, action: Action, reconcile: bool) Invocation {
        return .{
            .ticket = self.ticket(),
            .action = action,
            .parent = if (self.script) |script| script.parent.operation else null,
            .reconcile = reconcile,
        };
    }

    fn parallelCall(self: *const Thread, slot: Slot, reconcile: bool) Invocation {
        return .{
            .ticket = slot.ticket,
            .action = slot.action,
            .parent = if (self.script) |script| script.parent.operation else null,
            .reconcile = reconcile,
        };
    }

    pub fn pending(self: *const Thread) ?Invocation {
        if (self.pending_commit != null and self.pending_commit.?.storage_blocked) return null;
        return switch (self.phase) {
            .hook => self.invocation(self.currentAction(), false),
            .uncertain, .resolving_mutation => self.invocation(self.currentAction(), true),
            else => null,
        };
    }

    pub fn modelEffect(self: *const Thread) Effect {
        return .{ .model = .{
            .ticket = self.ticket(),
            .purpose = .conversation,
            .messages = self.history.items,
            .tools = self.retry.tools,
            .model = self.active_model,
            .config_revision = self.retry.config_revision,
        } };
    }

    /// Reissue a logical model request after compaction or projection rebuild.
    pub fn reissue(self: *Thread) ![]const Effect {
        if (self.pending_commit != null) return error.PendingCommit;
        if (self.phase != .model_request) return error.NoModelRequest;
        if (self.operation == std.math.maxInt(u64)) return error.Overflow;
        self.resetEffects();
        var scratch = std.heap.ArenaAllocator.init(self.gpa);
        defer scratch.deinit();
        const sa = scratch.allocator();
        var pending_ids: std.ArrayList(InputId) = .empty;
        for (self.receipts.items[self.consumed..]) |r| try pending_ids.append(sa, r.input.id);
        const req_ev: PersistedEvent = .{
            .seq = .{ .value = self.applied_seq + 1 },
            .now_ms = .{ .value = self.now_ms },
            .data = .{ .request_prepared = .{
                .operation = OperationId.fromU64(try std.math.add(u64, self.operation, 1)),
                .turn = TurnId.fromU64(self.turn),
                .purpose = .conversation,
                .inputs = pending_ids.items,
                .config_revision = self.retry.config_revision,
                .tools = self.active_tools,
                .model = self.active_model,
            } },
        };
        return self.commitEvents(&.{req_ev}, &.{});
    }

    /// Replace an undispatched model request when a staged model switch invalidated its summary.
    pub fn replaceModelRequest(self: *Thread) ![]const Effect {
        if (self.pending_commit != null) return error.PendingCommit;
        if (self.phase != .model_request or self.next_model == null or self.compacting or self.retry.due_ms != null)
            return error.NoModelRequest;
        if (self.operation == std.math.maxInt(u64)) return error.Overflow;
        self.resetEffects();
        var scratch = std.heap.ArenaAllocator.init(self.gpa);
        defer scratch.deinit();
        const sa = scratch.allocator();
        var pending_ids: std.ArrayList(InputId) = .empty;
        for (self.receipts.items[self.consumed..]) |r| try pending_ids.append(sa, r.input.id);
        const req_ev: PersistedEvent = .{
            .seq = .{ .value = self.applied_seq + 1 },
            .now_ms = .{ .value = self.now_ms },
            .data = .{ .request_prepared = .{
                .operation = OperationId.fromU64(try std.math.add(u64, self.operation, 1)),
                .turn = TurnId.fromU64(self.turn),
                .purpose = .conversation,
                .inputs = pending_ids.items,
                .config_revision = self.config_revision,
                .tools = self.active_tools,
                .model = self.next_model.?,
            } },
        };
        return self.commitEvents(&.{req_ev}, &.{});
    }

    fn batchArena(self: *Thread) Allocator {
        if (self.batches.items.len == 0) {
            self.batches.append(self.gpa, std.heap.ArenaAllocator.init(self.gpa)) catch unreachable;
        }
        return self.batches.items[self.batches.items.len - 1].allocator();
    }

    fn resetEffects(self: *Thread) void {
        self.effects = .empty;
        _ = self.effect_arena.reset(.retain_capacity);
    }

    fn pushEffect(self: *Thread, effect: Effect) !void {
        if (self.effects.items.len >= max_effects) return error.BatchTooLarge;
        try self.effects.append(self.effect_arena.allocator(), effect);
    }

    fn emittedEffects(self: *const Thread) []const Effect {
        return self.effects.items;
    }

    fn notifyObserver(self: *const Thread, pub_ev: PublicEvent) void {
        if (self.options.observer) |obs| obs.onEvent(obs.context, pub_ev);
    }
};

fn cancelledDisplay(value: Result) Result {
    return .{
        .outcome = value.outcome,
        .version = value.version,
        .rejection = value.rejection,
        .exit_code = value.exit_code,
    };
}

fn copyOutputPath(a: Allocator, path: []const u8) ![]const u8 {
    if (path.len == 0 or path.len > 4096 or std.mem.findScalar(u8, path, 0) != null or !std.unicode.utf8ValidateSlice(path))
        return error.InvalidPath;
    return a.dupe(u8, path);
}

fn copyAction(a: Allocator, act: Action) !Action {
    return switch (act) {
        .read => |r| .{ .read = .{ .path = try a.dupe(u8, r.path), .offset = r.offset, .limit = r.limit } },
        .write => |w| .{ .write = .{ .path = try a.dupe(u8, w.path), .condition = w.condition, .version = w.version, .content = try a.dupe(u8, w.content) } },
        .edit => |e| .{ .edit = .{ .path = try a.dupe(u8, e.path), .version = e.version, .old = try a.dupe(u8, e.old), .new = try a.dupe(u8, e.new) } },
        .grep => |g| .{ .grep = .{ .pattern = try a.dupe(u8, g.pattern), .path = try a.dupe(u8, g.path), .include = try a.dupe(u8, g.include), .literal = g.literal, .ignoreCase = g.ignoreCase, .hidden = g.hidden, .offset = g.offset, .limit = g.limit } },
        .glob => |g| .{ .glob = .{ .pattern = try a.dupe(u8, g.pattern), .path = try a.dupe(u8, g.path), .hidden = g.hidden, .offset = g.offset, .limit = g.limit } },
        .shell => |s| .{ .shell = .{ .command = try a.dupe(u8, s.command), .timeoutMs = s.timeoutMs } },
        .execute => |x| .{ .execute = .{ .code = try a.dupe(u8, x.code) } },
        .external => |e| .{ .external = .{ .name = try a.dupe(u8, e.name), .arguments = try a.dupe(u8, e.arguments), .version = e.version, .read_only = e.read_only, .parallel = e.parallel } },
        .invalid => |inv| .{ .invalid = .{ .name = try a.dupe(u8, inv.name), .arguments = try a.dupe(u8, inv.arguments), .reason = try a.dupe(u8, inv.reason) } },
    };
}

fn copyScriptInput(a: Allocator, input: codemode.Input) !codemode.Input {
    const names = try a.alloc([]const u8, input.names.len);
    for (input.names, names) |n, *dst| dst.* = try a.dupe(u8, n);
    const bindings = try a.alloc(registry.Binding, input.bindings.len);
    for (input.bindings, bindings) |b, *dst| dst.* = .{
        .name = try a.dupe(u8, b.name),
        .version = b.version,
        .description = try a.dupe(u8, b.description),
        .input_schema = try a.dupe(u8, b.input_schema),
        .output_schema = if (b.output_schema) |o| try a.dupe(u8, o) else null,
        .read_only = b.read_only,
        .parallel = b.parallel,
    };
    return .{
        .code = try a.dupe(u8, input.code),
        .now = input.now,
        .seed = input.seed,
        .names = names,
        .maxCalls = input.maxCalls,
        .bindings = bindings,
        .engine_version = try a.dupe(u8, input.engine_version),
    };
}

fn cloneResult(a: Allocator, r: Result) !Result {
    var out = r;
    out.text = try a.dupe(u8, r.text);
    if (r.output_path) |p| out.output_path = try a.dupe(u8, p);
    if (r.image) |img| out.image = .{ .format = img.format, .width = img.width, .height = img.height, .data = try a.dupe(u8, img.data) };
    return out;
}

fn cloneEvent(a: Allocator, event: PersistedEvent) !PersistedEvent {
    var out = event;
    switch (out.data) {
        .input_accepted => |*x| x.text = try a.dupe(u8, x.text),
        .request_prepared => |*x| {
            x.inputs = try a.dupe(InputId, x.inputs);
            x.model = try x.model.copy(a);
        },
        .model_attempt => {},
        .model_response => |*x| {
            x.text = try a.dupe(u8, x.text);
            const calls = try a.alloc(ev.CallRecord, x.calls.len);
            for (x.calls, calls) |c, *dst| dst.* = .{
                .id = c.id,
                .action = try copyAction(a, c.action),
                .origin = if (c.origin) |o| try o.copy(a) else null,
            };
            x.calls = calls;
            if (x.items.len > 0) {
                const items = try a.alloc(model_mod.Item, x.items.len);
                for (x.items, items) |it, *dst| {
                    dst.* = it;
                    if (it.id) |id| dst.id = try a.dupe(u8, id);
                    if (it.encrypted_content) |ec| dst.encrypted_content = try a.dupe(u8, ec);
                    const parts = try a.alloc(model_mod.Part, it.parts.len);
                    for (it.parts, parts) |p, *pdst| pdst.* = .{ .kind = p.kind, .text = try a.dupe(u8, p.text) };
                    dst.parts = parts;
                }
                x.items = items;
            }
        },
        .hook_requested => |*x| {
            x.action = try copyAction(a, x.action);
            if (x.actual) |r| x.actual = try cloneResult(a, r);
        },
        .hook_settled => |*x| {
            if (x.rewritten_action) |act| x.rewritten_action = try copyAction(a, act);
        },
        .tool_intent => |*x| x.action = try copyAction(a, x.action),
        .tool_finished => |*x| {
            x.result = try cloneResult(a, x.result);
            if (x.display_text) |t| x.display_text = try a.dupe(u8, t);
        },
        .script_checkpoint => |*x| {
            x.input = try copyScriptInput(a, x.input);
            const entries = try a.alloc(codemode.Entry, x.entries.len);
            for (x.entries, entries) |en, *dst| dst.* = .{
                .id = en.id,
                .name = try a.dupe(u8, en.name),
                .args = try a.dupe(u8, en.args),
                .settlement = try a.dupe(u8, en.settlement),
            };
            x.entries = entries;
            if (x.pending) |p| x.pending = .{
                .id = p.id,
                .name = try a.dupe(u8, p.name),
                .args = try a.dupe(u8, p.args),
                .action = try copyAction(a, p.action),
            };
            x.images = try a.dupe(ev.ImageRef, x.images);
            const slots = try a.alloc(ev.ScriptSlotRecord, x.slots.len);
            for (x.slots, slots) |s, *dst| dst.* = .{
                .ticket = s.ticket,
                .action = try copyAction(a, s.action),
                .stage = s.stage,
                .result = if (s.result) |r| try cloneResult(a, r) else null,
                .pending = if (s.pending) |p| .{
                    .id = p.id,
                    .name = try a.dupe(u8, p.name),
                    .args = try a.dupe(u8, p.args),
                    .action = try copyAction(a, p.action),
                } else null,
            };
            x.slots = slots;
        },
        .configured => |*x| {
            if (x.model) |m| x.model = try m.copy(a);
        },
        .compacted => |*x| {
            x.pins = try a.dupe(usize, x.pins);
            x.summary = try a.dupe(u8, x.summary);
        },
        .cancel_requested => {},
        .turn_finished => |*x| {
            x.text = try a.dupe(u8, x.text);
            x.unprocessed = try a.dupe(InputId, x.unprocessed);
        },
        .forked => |*x| {
            x.summary = try a.dupe(u8, x.summary);
            x.pins = try a.dupe(usize, x.pins);
            x.shell_logs = try a.dupe(ShellLogRecord, x.shell_logs);
        },
        .citation => {},
        .inherited => |*fm| {
            fm.message = switch (fm.message) {
                .user => |u| .{ .user = .{ .id = u.id, .text = try a.dupe(u8, u.text), .pipe_offset = u.pipe_offset } },
                .assistant => |t| .{ .assistant = try a.dupe(u8, t) },
                .call => |c| .{ .call = .{ .id = c.id, .action = try copyAction(a, c.action), .origin = if (c.origin) |o| try o.copy(a) else null } },
                .result => |r| .{ .result = .{ .id = r.id, .value = try cloneResult(a, r.value), .batch_end = r.batch_end } },
                .reply => |rep| .{ .reply = try model_mod.Reply.copy(a, rep.binding, try a.dupe(u8, rep.text), rep.items) },
            };
        },
        .output_expired => {},
    }
    return out;
}

fn clonePublicEvent(a: Allocator, pe: PublicEvent) !PublicEvent {
    return switch (pe) {
        .text_delta => |d| .{ .text_delta = .{ .turn = d.turn, .text = try a.dupe(u8, d.text) } },
        .reasoning_delta => |d| .{ .reasoning_delta = .{ .turn = d.turn, .text = try a.dupe(u8, d.text) } },
        .tool_progress => |p| .{ .tool_progress = .{ .ticket = p.ticket, .text = try a.dupe(u8, p.text) } },
        .tool_started => |s| .{ .tool_started = .{ .ticket = s.ticket, .name = try a.dupe(u8, s.name), .parent = s.parent } },
        .turn_finished => |f| .{ .turn_finished = .{ .turn = f.turn, .outcome = f.outcome, .text = try a.dupe(u8, f.text), .unprocessed = try a.dupe(InputId, f.unprocessed) } },
        else => pe,
    };
}

/// Only a finalized, syntactically valid call can become a paired rejection.
pub fn admitCall(arena: Allocator, call: model_mod.Call) !Action {
    return decodeAction(arena, call) catch |err| {
        if (err == error.OutOfMemory or err == error.UnsupportedTool) return err;
        if (!try std.json.validate(arena, call.arguments)) return error.InvalidArguments;
        return invalidCall(arena, call, err);
    };
}

pub fn invalidCall(arena: Allocator, call: model_mod.Call, err: anyerror) !Action {
    if (err == error.OutOfMemory) return error.OutOfMemory;
    return .{ .invalid = .{
        .name = try arena.dupe(u8, call.name),
        .arguments = try arena.dupe(u8, call.arguments),
        .reason = try std.fmt.allocPrint(arena, "Invalid arguments for {s} ({s}). Check the tool schema and retry.", .{ call.name, @errorName(err) }),
    } };
}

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
            if (Field == []const u8 or Field == FileVersion or Field == WriteCondition) {
                if (v != .string) return error.ExpectedString;
            } else if (Field == ?FileVersion) {
                if (v != .null and v != .string) return error.ExpectedString;
            } else if (Field == bool) {
                if (v != .bool) return error.ExpectedBoolean;
            } else if (v != .integer and v != .number_string) return error.ExpectedInteger;
        }
    }
    return std.json.parseFromValueLeaky(Args, alloc, obj, .{});
}

pub fn decodeAction(alloc: Allocator, call: model_mod.Call) !Action {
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
        .execute => |script| if (script.code.len > codemode.max_output) return error.ScriptLimit,
        .shell => |cmd| try cmd.validate(),
        .write => |w| try w.validate(),
        .edit => |e| try e.validate(),
        inline .read, .grep, .glob => |args| {
            if (args.path.len == 0 or std.mem.findScalar(u8, args.path, 0) != null) return error.InvalidPath;
            if (@TypeOf(args) == Read and (args.offset == 0 or args.limit == 0 or args.limit > 2000)) return error.InvalidRange;
            if (@TypeOf(args) == Grep or @TypeOf(args) == Glob) {
                if (args.limit == 0 or args.limit > 200 or args.pattern.len == 0 or args.pattern.len > 1024)
                    return error.InvalidSearch;
            }
        },
    }
    return action;
}

const testing = std.testing;

test "pure conversation works with only Model and hides workspace tools" {
    const gpa = testing.allocator;
    var t = try Thread.initWithOptions(gpa, ThreadId.fromU128(1), .{
        .model = .{ .name = "local/chat", .provider = .{ .name = "local", .version = 1, .protocol = .external } },
        .workspace = null,
        .durable = false,
    });
    defer t.deinit();
    try testing.expect(!t.active_tools.any());

    const eff1 = try t.prompt(1, .{ .id = InputId.fromU64(1), .text = "hi" });
    try testing.expectEqual(2, eff1.len);
    try testing.expectEqual(TurnId.fromU64(1), eff1[0].emit.input_accepted.turn);
    try testing.expect(!eff1[1].model.tools.any());
    const req1 = eff1[1].model.ticket;

    // Steering during Turn 1 keeps TurnId = 1, then Turn 2 starts with TurnId = 3!
    const steer = try t.prompt(2, .{ .id = InputId.fromU64(2), .text = "more" });
    try testing.expectEqual(TurnId.fromU64(1), steer[0].emit.input_accepted.turn);
    try testing.expect(!steer[0].emit.input_accepted.started_turn);

    const eff2 = try t.step(.{ .now_ms = 3, .data = .{ .result = .{ .model_response = .{ .ticket = req1, .value = .{ .text = "part1" } } } } });
    // Steering was pending so it triggers a second model request in Turn 1!
    try testing.expectEqual(1, eff2.len);
    const req2 = eff2[0].model.ticket;
    const eff3 = try t.step(.{ .now_ms = 4, .data = .{ .result = .{ .model_response = .{ .ticket = req2, .value = .{ .text = "done" } } } } });
    try testing.expectEqual(Status.idle, t.status());
    try testing.expectEqual(Outcome.ok, eff3[0].emit.turn_finished.outcome);

    const next_turn = try t.prompt(5, .{ .id = InputId.fromU64(3), .text = "second task" });
    try testing.expectEqual(TurnId.fromU64(3), next_turn[0].emit.input_accepted.turn);
    try testing.expect(next_turn[0].emit.input_accepted.started_turn);
}

test "durable mode gates side effects on commit confirmation while allowing uncommitted reads" {
    const gpa = testing.allocator;
    const tid = ThreadId.fromU128(42);
    var t = try Thread.initWithOptions(gpa, tid, .{
        .model = .{ .name = "local/demo", .provider = .{ .name = "local", .version = 1, .protocol = .external } },
        .workspace = .{},
        .durable = true,
    });
    defer t.deinit();

    // 1. Prompt emits commit BEFORE releasing model request.
    const c1 = try t.prompt(1, .{ .id = InputId.fromU64(1), .text = "read then edit" });
    try testing.expectEqual(1, c1.len);
    try testing.expect(c1[0] == .commit);
    try testing.expectEqual(Status.idle, t.status()); // Still reflects last committed status!
    try testing.expectError(error.Busy, t.prompt(2, .{ .id = InputId.fromU64(2), .text = "too early" }));

    const commit1 = c1[0].commit;
    const after1 = try t.step(.{ .now_ms = 2, .data = .{ .result = .{ .committed = .{
        .ticket = commit1.ticket,
        .expected_seq = commit1.expected_seq,
        .end_seq = commit1.end_seq,
        .digest = commit1.digest,
    } } } });
    try testing.expectEqual(Status.running, t.status());
    try testing.expectEqual(2, after1.len);
    const req1 = after1[1].model.ticket;

    // Duplicate commit ack does not re-dispatch!
    const dup_ack = try t.step(.{ .now_ms = 2, .data = .{ .result = .{ .committed = .{
        .ticket = commit1.ticket,
        .expected_seq = commit1.expected_seq,
        .end_seq = commit1.end_seq,
        .digest = commit1.digest,
    } } } });
    try testing.expectEqual(0, dup_ack.len);

    // 2. Model returns a replayable read -> executes immediately WITHOUT a commit!
    const read_eff = try t.step(.{ .now_ms = 3, .data = .{ .result = .{ .model_response = .{
        .ticket = req1,
        .value = .{ .calls = &.{.{ .name = "read", .arguments = "{\"path\":\"a.txt\"}" }} },
    } } } });
    try testing.expectEqual(1, read_eff.len);
    try testing.expect(read_eff[0] == .tool);
    try testing.expectEqual(commit1.end_seq, t.committed_seq); // Still uncommitted!

    // 3. Read finishes -> step completes -> flushes model_response + read + next request in ONE commit!
    const fv = FileVersion.fromU128(1);
    const c2 = try t.step(.{ .now_ms = 4, .data = .{ .result = .{ .tool_result = .{
        .ticket = read_eff[0].tool.ticket,
        .value = .{ .outcome = .ok, .text = "old", .version = fv },
    } } } });
    try testing.expectEqual(1, c2.len);
    try testing.expect(c2[0] == .commit);
    const commit2 = c2[0].commit;
    const after2 = try t.step(.{ .now_ms = 5, .data = .{ .result = .{ .committed = .{
        .ticket = commit2.ticket,
        .expected_seq = commit2.expected_seq,
        .end_seq = commit2.end_seq,
        .digest = commit2.digest,
    } } } });
    const req2 = after2[0].model.ticket;

    // 4. Model returns an edit (mutation!) -> MUST commit tool_intent BEFORE emitting tool!
    const edit_args = try std.fmt.allocPrint(gpa, "{{\"path\":\"a.txt\",\"version\":\"{s}\",\"old\":\"old\",\"new\":\"new\"}}", .{fv.formatHex()});
    defer gpa.free(edit_args);
    const c3 = try t.step(.{ .now_ms = 6, .data = .{ .result = .{ .model_response = .{
        .ticket = req2,
        .value = .{ .calls = &.{.{ .name = "edit", .arguments = edit_args }} },
    } } } });
    try testing.expectEqual(1, c3.len);
    try testing.expect(c3[0] == .commit);
    const commit3 = c3[0].commit;

    // Simulate unknown commit failure -> status becomes waiting, emits load(head)!
    const probe = try t.step(.{ .now_ms = 7, .data = .{ .result = .{ .commit_failed = .{
        .ticket = commit3.ticket,
        .outcome = .unknown,
    } } } });
    try testing.expectEqual(Status.waiting, t.status());
    try testing.expectEqual(1, probe.len);
    try testing.expect(probe[0] == .load);

    const probe_ticket = probe[0].load.ticket;
    try testing.expectError(error.CommitConflict, t.step(.{ .now_ms = 8, .data = .{ .result = .{ .loaded = .{ .ticket = probe_ticket, .result = .{ .head = .{ .seq = commit3.end_seq } } } } } }));
    try testing.expectEqual(Status.waiting, t.status());
    // Head confirms commit3 WAS published -> releases edit tool Effect ONCE!
    const released = try t.step(.{ .now_ms = 8, .data = .{ .result = .{ .loaded = .{
        .ticket = probe_ticket,
        .result = .{ .head = .{ .seq = commit3.end_seq, .last_digest = commit3.digest } },
    } } } });
    try testing.expectEqual(1, released.len);
    try testing.expect(released[0] == .tool);
    try testing.expectEqual(.edit, std.meta.activeTag(released[0].tool.action));
}

fn streamFragment(t: *Thread, ticket_value: Ticket, sequence: u32, event: model_mod.StreamEvent) ![]const Effect {
    return t.step(.{ .now_ms = 2, .data = .{ .result = .{ .model_stream = .{ .ticket = ticket_value, .sequence = sequence, .event = event } } } });
}

test "stream sequence deduplicates deliveries without dropping repeated text" {
    var t = try Thread.initWithOptions(testing.allocator, ThreadId.fromU128(7), .{});
    defer t.deinit();
    const req = (try t.prompt(1, .{ .id = InputId.fromU64(1), .text = "echo" }))[1].model.ticket;
    const delta: model_mod.StreamEvent = .{ .delta = .{ .index = 0, .part = .{ .kind = .text }, .text = "abc" } };
    _ = try streamFragment(&t, req, 0, .{ .began = .{ .index = 0, .item = .{ .kind = .message } } });
    try testing.expectEqual(1, (try streamFragment(&t, req, 1, delta)).len);
    try testing.expectEqual(0, (try streamFragment(&t, req, 1, delta)).len);
    try testing.expectEqual(1, (try streamFragment(&t, req, 2, delta)).len);
    _ = try streamFragment(&t, req, 3, .{ .ended = .{ .index = 0 } });
    const end = try streamFragment(&t, req, 4, .{ .finished = .{} });
    try testing.expectEqualStrings("abcabc", end[0].emit.turn_finished.text);
}

test "a gap interrupts the attempt before emitting text" {
    var t = try Thread.initWithOptions(testing.allocator, ThreadId.fromU128(7), .{});
    defer t.deinit();
    const req = (try t.prompt(1, .{ .id = InputId.fromU64(1), .text = "echo" }))[1].model.ticket;
    const end = try streamFragment(&t, req, 1, .{ .delta = .{ .index = 0, .part = .{ .kind = .text }, .text = "bad" } });
    try testing.expectEqual(1, end.len);
    try testing.expectEqual(Outcome.failed, end[0].emit.turn_finished.outcome);
}
