//! Candidate bytes and the continuation withheld until publication.
const std = @import("std");
const ids = @import("../ids.zig");
const storage = @import("../storage.zig");
const msg = @import("../message.zig");
const model = @import("../model.zig");
const Event = @import("../event.zig").Event;
const Arena = std.heap.ArenaAllocator;
const Allocator = std.mem.Allocator;

pub const Change = struct {
    timestamp: u64,
    binding: ?model.Binding = null,
    inherited_options: ?model.ModelOptions = null,
    config: ?storage.ThreadConfig = null,
    filtered: ?@import("../tools.zig").Catalog = null,
    imports: []const storage.outputs.Import = &.{},
    attachments: []const storage.Attachment = &.{},
    code_store: ?[]const u8 = null,
    launch: []const @import("../tools.zig").Frame = &.{},
    entries: []const storage.Entry = &.{},
    public_entries: []const storage.Entry = &.{},
    items: []const msg.Message = &.{},
    tool: ?@import("../tools.zig").Frame = null,
    reads: ?@import("../tools.zig").Reads = null,
    revoke: []const ids.Ticket = &.{},
    system: ?@import("../context.zig").System = null,
    next: ?ids.Ticket = null,
    control: ?storage.Control = null,
    queue_compact: bool = false,
    chunk_items: []const msg.Message = &.{},
    summary: ?storage.SummaryJob = null,
    preparation: ?storage.Preparation = null,
    discover: ?ids.Ticket = null,
    begin_turn: bool = false,
    interrupted: bool = false,
    summary_end: ?storage.TurnStatus = null,
    fork: bool = false,
    receipts: []const @import("window.zig").Receipt = &.{},
    window: ?[]const storage.Entry = null,
    steer: ?storage.Entry = null,
    steer_size: usize = 0,
    end: ?storage.TurnEnd = null,
    retry_at: ?u64 = null,
    resuming: bool = false,
    preview_bytes: ?u32 = null,
    request_items: ?[]const msg.Message = null,
    notices: []const Event = &.{},
    cancel: ?ids.Ticket = null,
};

pub const Pending = struct {
    scratch: Arena,
    payload: Arena,
    change: Change,
    state: storage.State,
    commit: storage.Commit,
    stages: []storage.Commit = &.{},
    intent: ?storage.Commit = null,
    verifying: bool = false,

    pub fn current(self: *const Pending) storage.Commit {
        if (self.stages.len != 0) return self.stages[0];
        return self.intent orelse self.commit;
    }

    pub fn deinit(self: *Pending) void {
        self.scratch.deinit();
        self.payload.deinit();
    }
};

/// An unpublished fork may span several physical segments. Only the final
/// commit owns a state document, with digests covering every preceding part.
pub const Fork = struct {
    stages: []storage.Commit = &.{},
    prefix: []const storage.Blob = &.{},
    tail: []const storage.Entry,
    position: storage.Position,
};

pub fn partition(a: Allocator, id: ids.ThreadId, seq: *ids.IdSequence, rows: []storage.Entry, imports: []const storage.outputs.Import) !Fork {
    var stages: std.ArrayList(storage.Commit) = .empty;
    var prefix: std.ArrayList(storage.Blob) = .empty;
    var pos = storage.Position{ .revision = 1 };
    var total: usize = 0;
    var first: usize = 0;
    for (rows, 0..) |*row, i| {
        const size = try row.lineSize();
        if (size > storage.codec.max_line or size > storage.codec.max_history - total) return error.HistoryLimit;
        total += @intCast(size);
        if (pos.offset + size > storage.codec.max_segment) {
            const bytes = try storage.codec.historyBytes(a, rows[first..i]);
            try stages.append(a, .{
                .id = id,
                .ticket = .{ .id = try seq.take(ids.CallId) },
                .expected = null,
                .position = pos,
                .history = bytes,
                .state = "",
                .stage = true,
                .imports = if (first == 0) imports else &.{},
            });
            try prefix.append(a, storage.Blob.of(bytes).?);
            pos.segment += 1;
            pos.offset = 0;
            first = i;
        }
        row.location = .{ .segment = pos.segment, .offset = pos.offset };
        pos.offset += size;
    }
    return .{ .stages = stages.items, .prefix = prefix.items, .tail = rows[first..], .position = pos };
}

pub fn encode(arena: Allocator, base: storage.Position, state: storage.State, ticket: ids.Ticket, entries: []const storage.Entry) !storage.Commit {
    // Both writers are memory-only. Their sole WriteFailed cause is OOM.
    return encodeBytes(arena, base, state, ticket, entries) catch |err| switch (err) {
        error.WriteFailed => error.OutOfMemory,
        else => err,
    };
}

fn encodeBytes(arena: Allocator, base: storage.Position, state: storage.State, ticket: ids.Ticket, entries: []const storage.Entry) !storage.Commit {
    const result: storage.Commit = .{
        .ticket = ticket,
        .id = state.id,
        .expected = if (base.revision == 0) null else base,
        .position = state.position,
        .state = try storage.codec.stateBytes(arena, state),
        .history = try storage.codec.historyBytes(arena, entries),
    };
    if (result.start() + result.history.len != result.position.offset) return error.InvalidPosition;
    return result;
}

pub fn accumulate(prior: model.UsageTotals, entries: []const storage.Entry) !model.UsageTotals {
    var total = prior;
    for (entries) |entry| switch (entry.data) {
        .message => |m| if (m == .assistant) try total.add(m.assistant.usage),
        .usage => |attempt| try total.add(attempt.usage),
        .turn_end, .compaction => {},
    };
    return total;
}

/// Only valid before publication. Rebuild the proposal from the completed
/// result, without entering the VM or repeating any external operation.
pub fn dropTranscript(th: anytype, pending: *Pending) !void {
    const a = pending.payload.allocator();
    const scratch = pending.scratch.allocator();
    var change = pending.change;
    var state = pending.state;
    var files: std.ArrayList(storage.Attachment) = .empty;
    var digest: ?[32]u8 = null;
    for (change.attachments) |file| {
        if (file.kind == .output) {
            if (digest != null) return error.InvalidOutput;
            digest = file.digest;
        } else try files.append(a, file);
    }
    const target = digest orelse return error.InvalidOutput;
    const rows = try a.dupe(storage.Entry, change.entries);
    const items = try scratch.dupe(msg.Message, change.items);
    var replaced = false;
    for (rows) |*row| {
        if (row.data != .message or row.data.message != .tool_result) continue;
        const result = try storage.outputs.withoutTranscript(a, row.data.message.tool_result, target) orelse continue;
        row.data.message.tool_result = result;
        for (items) |*item| {
            if (item.* == .tool_result and item.tool_result.call_id == result.call_id) item.tool_result = result;
        }
        replaced = true;
    }
    if (change.tool) |*frame| if (frame.result) |original| {
        if (try storage.outputs.withoutTranscript(a, original, target)) |result| {
            frame.result = result;
            state.execution.?.tool.?.result = result;
            replaced = true;
        }
    };
    if (!replaced) return error.InvalidOutput;
    change.entries = rows;
    change.items = items;
    change.attachments = files.items;
    state.position = try th.store.position.advance(rows);
    var offset: u64 = if (state.position.segment == th.store.position.segment) th.store.position.offset else 0;
    for (rows) |*row| {
        row.location = .{ .segment = state.position.segment, .offset = offset };
        offset += try row.lineSize();
    }
    if (change.summary) |*job| {
        const schedule = @import("schedule.zig");
        job.from = try schedule.boundary(th, rows, job.count, th.store.context.items.len + items.len);
        state.summary = job.*;
        change.chunk_items = try schedule.chunkItems(th, a, job.*, items);
    }
    var proposal = try encode(scratch, th.store.position, state, try pending.commit.ticket.retry(), rows);
    if (proposal.history.len > storage.codec.max_history - th.store.history_bytes) return error.HistoryLimit;
    proposal.attachments = files.items;
    proposal.execution_log = pending.commit.execution_log;
    proposal.code_store = pending.commit.code_store;
    pending.commit = proposal;
    pending.state = state;
    pending.change = change;
}

pub fn activeSnapshot(th: anytype) storage.Execution {
    const active = th.phase.active;
    return .{ .preview_bytes = active.preview_bytes, .config_revision = active.config_revision, .ticket = active.ticket, .turn = active.turn, .model = active.model, .binding = th.caps.catalog.binding, .tool = active.tool, .reads = active.reads, .cancelling = active.cancelling(), .cutoff = @import("prepare.zig").cutoff(th.store.entries.items).?, .source = active.source, .options = active.options, .retry_policy = active.policy, .retry_at = active.retry_at, .steering = th.store.steering.items };
}

/// Build the durable commit payload (state snapshot, fork prefix, execution log
/// append, and encoded commit frame) without mutating live Thread state.
pub fn buildPending(th: anytype, owner: Arena, scratch: *Arena, seq: *ids.IdSequence, base: storage.Position, state_in: storage.State, change_in: Change, fork: ?Fork, intent: ?storage.Commit) !Pending {
    const a = scratch.allocator();
    var state = state_in;
    var change = change_in;
    const store_ticket: ids.Ticket = .{ .id = try seq.take(ids.CallId) };
    state.next_id = seq.next;
    if (change.queue_compact) {
        state.execution = activeSnapshot(th);
    } else if (change.steer) |user| {
        const pending = try a.alloc(storage.Entry, th.store.steering.items.len + 1);
        @memcpy(pending[0..th.store.steering.items.len], th.store.steering.items);
        pending[pending.len - 1] = user;
        if (th.phase.preparingTurn()) |turn| {
            state.summary = th.phase.summaryJob();
            state.preparation = .{ .turn = turn, .steering = pending };
        } else {
            var execution = activeSnapshot(th);
            execution.steering = pending;
            state.execution = execution;
        }
    } else if (change.reads) |batch| {
        var ex = activeSnapshot(th);
        if (change.entries.len != 0) ex.cutoff = change.entries[change.entries.len - 1].id;
        ex.reads = batch;
        ex.cancelling = batch.cancelling;
        state.execution = ex;
    } else if (change.tool) |f| {
        var ex = activeSnapshot(th);
        if (change.entries.len != 0) ex.cutoff = change.entries[change.entries.len - 1].id;
        ex.tool = f;
        ex.cancelling = f.cancelling;
        state.execution = ex;
    } else if (change.next) |ticket| {
        const prepare = @import("prepare.zig");
        const cutoff = if (change.resuming) prepare.cutoff(th.store.entries.items).? else prepare.cutoff(change.entries) orelse prepare.cutoff(th.store.entries.items).?;
        state.execution = .{
            .preview_bytes = change.preview_bytes,
            .ticket = ticket,
            .turn = th.currentTurn() orelse change.entries[0].id,
            .binding = th.caps.catalog.binding,
            .cutoff = cutoff,
            .config_revision = if (change.resuming) th.phase.active.config_revision else th.settings.config.revision,
            .retry_policy = if (change.resuming) th.phase.active.policy else th.settings.retry_policy,
            .options = if (change.resuming) th.phase.active.options else th.settings.model_options,
            .source = if (change.resuming) th.phase.active.source else th.settings.source,
            .retry_at = change.retry_at,
            .model = if (change.resuming) th.phase.active.model else th.settings.model,
            .steering = if (change.resuming) th.store.steering.items else &.{},
        };
    }

    var log: ?storage.Append = null;
    if (state.execution) |*ex| if (ex.tool) |*tool| if (tool.script != null) {
        if (change.tool != null) {
            log = try @import("../codemode/log.zig").append(a, tool, th.phase.active.tool, th.caps.catalog.binding.?, state.code_store);
            change.tool = tool.*;
        }
        tool.script.?.directory = null;
        tool.script.?.deliveries = &.{};
    };
    var saved = change;
    saved.items = try a.dupe(msg.Message, change.items);
    saved.notices = try a.dupe(Event, change.notices);
    var candidate = try encode(a, base, state, store_ticket, if (fork) |f| f.tail else change.entries);
    if (fork) |f| candidate.fork_prefix = f.prefix;
    candidate.execution_log = log;
    candidate.imports = change.imports;
    candidate.attachments = change.attachments;
    if (change.code_store) |bytes| if (state.code_store != null and !std.mem.eql(u8, bytes, th.store.code_store)) {
        candidate.code_store = bytes;
    };
    if (candidate.history.len > storage.codec.max_history - th.store.history_bytes or
        change.entries.len > storage.codec.max_rows - th.store.entries.items.len) return error.HistoryLimit;
    return .{ .payload = owner, .scratch = scratch.*, .change = saved, .state = state, .commit = candidate, .stages = if (fork) |f| f.stages else &.{}, .intent = intent };
}
