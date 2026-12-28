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
    entries: []const storage.Entry = &.{},
    items: []const msg.Message = &.{},
    tool: ?@import("../tools.zig").Frame = null,
    next: ?ids.Ticket = null,
    steer: ?storage.Entry = null,
    steer_size: usize = 0,
    end: ?storage.TurnEnd = null,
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

pub fn accumulate(prior: model.Usage, entries: []const storage.Entry) !model.Usage {
    var total = prior;
    for (entries) |entry| {
        const usage = switch (entry.data) {
            .message => |m| if (m == .assistant) m.assistant.usage orelse continue else continue,
            .usage => |attempt| attempt.usage,
            .turn_end => continue,
        };
        inline for (.{ "input", "output", "cache_read", "cache_write", "reasoning", "total" }) |name| {
            if (@field(usage, name)) |amount| @field(total, name) = try std.math.add(u64, @field(total, name) orelse 0, amount);
        }
    }
    return total;
}
