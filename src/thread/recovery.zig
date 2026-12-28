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
    var calls: [32]@import("../message.zig").ToolCall = undefined;
    var declared: usize = 0;
    var paired: usize = 0;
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
                        if (row.turn != open or (declared != paired and m != .tool_result)) return error.Corrupt;
                        if (m == .assistant) {
                            if (!baseline) return error.Corrupt;
                            declared = 0;
                            paired = 0;
                            for (m.assistant.content) |part| if (part == .tool_call) {
                                const call = part.tool_call;
                                if (declared >= calls.len or @backingInt(call.id) >= state.next_id or
                                    (try index.seen.getOrPut(gpa, @fromBackingInt(@backingInt(call.id)))).found_existing) return error.Corrupt;
                                calls[declared] = call;
                                declared += 1;
                            };
                            if (m.assistant.stop_reason != if (declared != 0) @as(@TypeOf(m.assistant.stop_reason), .tool_calls) else .stop) return error.Corrupt;
                        } else if (m == .tool_result) {
                            if (paired >= declared or calls[paired].id != m.tool_result.call_id or
                                !std.mem.eql(u8, calls[paired].name, m.tool_result.name)) return error.Corrupt;
                            paired += 1;
                        }
                        try thread.context.append(gpa, m);
                    }
                },
                .turn_end => |end| {
                    if (paired != declared or open != end.turn or !baseline or end.unprocessed.len > thread.context.items.len or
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
        var last = thread.entries.items.len;
        while (last > 0 and thread.entries.items[last - 1].data == .usage) last -= 1;
        if (last == 0 or ex.turn != open or ex.cutoff != thread.entries.items[last - 1].id or
            ex.ticket.attempt == 0 or ex.ticket.attempt - 1 > ex.retry_policy.max_retries or @backingInt(ex.ticket.id) >= state.next_id or
            index.seen.contains(@fromBackingInt(@backingInt(ex.ticket.id)))) return error.Corrupt;
        if (ex.retry_at != null and (ex.ticket.attempt < 2 or ex.tool != null)) return error.Corrupt;
        if (!ex.cancelling and (if (ex.source) |source| thread.source == null or !std.mem.eql(u8, source, thread.source.?) else thread.source != null)) return error.BindingMismatch;
        const bound = if (ex.binding) |binding| thread.catalog.binding != null and std.mem.eql(u8, binding, thread.catalog.binding.?) else thread.catalog.binding == null;
        if (ex.tool) |tool| {
            if (paired >= declared or tool.ticket.attempt == 0 or tool.ticket.id != calls[paired].id or
                !std.mem.eql(u8, tool.name, calls[paired].name) or (tool.stage == .after) != (tool.result != null) or tool.cancelling != ex.cancelling) return error.Corrupt;
            if (tool.result) |r| if (r.call_id != tool.ticket.id or !std.mem.eql(u8, r.name, tool.name)) return error.Corrupt;
            if (!bound and tool.stage != .running) return error.BindingMismatch;
            if (bound) {
                const kind = thread.catalog.find(tool.name) orelse return error.BindingMismatch;
                if (kind.replay() != tool.replay or (tool.stage == .before and !thread.hooks.before_tool_call) or
                    (tool.stage == .after and !thread.hooks.after_tool_call)) return error.BindingMismatch;
            }
        } else if (paired != declared or !bound) return error.BindingMismatch;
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
    if (open != null or paired != declared) return error.Corrupt;
    return null;
}
