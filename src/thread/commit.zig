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
    intent: ?storage.Commit = null,
    verifying: bool = false,

    pub fn current(self: *const Pending) storage.Commit {
        return self.intent orelse self.commit;
    }

    pub fn deinit(self: *Pending) void {
        self.scratch.deinit();
        self.payload.deinit();
    }
};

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
