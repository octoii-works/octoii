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
    config: ?storage.ThreadConfig = null,
    imports: []const storage.outputs.Import = &.{},
    attachments: []const storage.Attachment = &.{},
    code_store: ?[]const u8 = null,
    launch: []const @import("../tools.zig").Frame = &.{},
    entries: []const storage.Entry = &.{},
    items: []const msg.Message = &.{},
    tool: ?@import("../tools.zig").Frame = null,
    reads: ?@import("../tools.zig").Reads = null,
    provisional: bool = false,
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
