//! Rebuild the committed conversation without replaying lifecycle events.
const std = @import("std");
const ids = @import("../ids.zig");
const storage = @import("../storage.zig");
const codec = storage.codec;
const wire = @import("../message/wire.zig");

const Index = struct {
    seen: std.AutoHashMapUnmanaged(ids.EntryId, void) = .empty,
    keys: std.StringHashMapUnmanaged(void) = .empty,
    limit: u64,

    fn check(self: *Index, gpa: std.mem.Allocator, row: storage.Entry) !void {
        if (@backingInt(row.id) >= self.limit or self.seen.count() >= codec.max_rows) return error.Corrupt;
        if ((try self.seen.getOrPut(gpa, row.id)).found_existing) return error.Corrupt;
        if (row.request_id) |key| if ((try self.keys.getOrPut(gpa, key)).found_existing) return error.Corrupt;
    }
};

pub fn load(thread: anytype, snapshot: storage.Snapshot) !?storage.Execution {
    const gpa = thread.gpa;
    var owner = std.heap.ArenaAllocator.init(gpa);
    defer owner.deinit();
    const state = try codec.decodeState(owner.allocator(), snapshot.state);
    if (state.id != thread.id) return error.WrongThread;
    if (snapshot.segments.len != state.position.segment) return error.Corrupt;
    var index: Index = .{ .limit = state.next_id };
    defer index.seen.deinit(gpa);
    defer index.keys.deinit(gpa);

    var open: ?ids.EntryId = null;
    var baseline = false;
    var total: usize = 0;
    for (snapshot.segments, 1..) |segment, number| {
        if (segment.len > codec.max_segment or segment.len == 0 or segment[segment.len - 1] != '\n') return error.Corrupt;
        if (number == state.position.segment and segment.len != state.position.offset) return error.Corrupt;
        if (segment.len > codec.max_history - total) return error.HistoryLimit;
        total += segment.len;
        var arena = std.heap.ArenaAllocator.init(gpa);
        errdefer arena.deinit();
        var lines = std.mem.splitScalar(u8, segment[0 .. segment.len - 1], '\n');
        while (lines.next()) |line| {
            if (line.len == 0) return error.Corrupt;
            const row = try codec.decodeLine(arena.allocator(), line);
            try index.check(gpa, row);
            switch (row.data) {
                .message => |m| {
                    if (m == .system) {
                        if (baseline or open == null) return error.Corrupt;
                        const instructions = m.system.content orelse return error.Corrupt;
                        if (!std.mem.eql(u8, instructions, thread.instructions)) return error.BindingMismatch;
                        baseline = true;
                    } else {
                        if (open == null) {
                            if (m != .user or row.turn != row.id) return error.Corrupt;
                            open = row.id;
                        }
                        if (row.turn != open or m == .tool_result) return error.Corrupt;
                        if (m == .assistant) {
                            if (!baseline or m.assistant.stop_reason != .stop) return error.Corrupt;
                            for (m.assistant.content) |part| if (part == .tool_call) return error.Corrupt;
                        }
                        try thread.context.append(gpa, m);
                    }
                },
                .turn_end => |end| {
                    if (open != end.turn or !baseline or end.unprocessed.len > thread.context.items.len or
                        end.unprocessed.len > thread.entries.items.len) return error.Corrupt;
                    const tail = thread.entries.items[thread.entries.items.len - end.unprocessed.len ..];
                    for (end.unprocessed, tail) |id, pending| {
                        if (pending.id != id or id == open or pending.turn != open or pending.data != .message or
                            pending.data.message != .user) return error.Corrupt;
                    }
                    thread.context.items.len -= end.unprocessed.len;
                    open = null;
                },
                .usage => |u| if (open == null or row.turn != open or u.ticket.attempt == 0 or
                    @backingInt(u.ticket.id) >= state.next_id) return error.Corrupt,
            }
            try thread.entries.append(gpa, row);
        }
        try thread.owners.append(gpa, arena);
    }
    if (!baseline) return error.Corrupt;
    thread.history_bytes = total;
    thread.position = state.position;
    thread.sequence.next = state.next_id;
    const totals = try @import("commit.zig").accumulate(.{}, thread.entries.items);
    if (!std.meta.eql(totals, state.usage)) return error.Corrupt;
    thread.usage = state.usage;
    if (state.execution) |ex| {
        if (ex.turn != open or ex.cutoff != thread.entries.getLast().id or
            ex.ticket.attempt == 0 or ex.ticket.attempt > 6 or @backingInt(ex.ticket.id) >= state.next_id or
            index.seen.contains(@fromBackingInt(@backingInt(ex.ticket.id)))) return error.Corrupt;
        if (!ex.cancelling and (!std.mem.eql(u8, thread.model.provider, ex.model.provider) or
            !std.mem.eql(u8, thread.model.id, ex.model.id))) return error.BindingMismatch;
        for (ex.steering) |item| {
            if (@backingInt(item.id) == @backingInt(ex.ticket.id) or item.turn != open or item.data != .message or item.data.message != .user) return error.Corrupt;
            try index.check(gpa, item);
            thread.steering_bytes += try wire.encodedSize(item.data.message);
            if (thread.steering_bytes > 4 * 1024 * 1024) return error.Corrupt;
            try thread.steering.append(gpa, item);
        }
        try thread.owners.append(gpa, owner);
        owner = std.heap.ArenaAllocator.init(gpa);
        return ex;
    }
    if (open != null) return error.Corrupt;
    return null;
}
