//! Continue a turn accepted while a standalone summary was running.
//! Build the entire transition before releasing the old window.
const std = @import("std");
const ids = @import("../ids.zig");
const storage = @import("../storage.zig");
const projection = @import("../context.zig");
const discovery = @import("../env/discovery.zig");
const window = @import("window.zig");
const msg = @import("../message.zig");
const wire = @import("../message/wire.zig");
const Change = @import("commit.zig").Change;
const Allocator = std.mem.Allocator;
const Entry = storage.Entry;

pub const Action = union(enum) {
    start,
    discovered: discovery.Materials,
    failed,
    cancelled,
};

pub fn advance(th: anytype, a: Allocator, seq: *ids.IdSequence, change: *Change, action: Action) !void {
    const turn = th.preparing orelse return;
    const replacing = change.window != null;
    // A new window retires every previous payload arena, including guidance.
    var pending: []const Entry = th.steering.items;
    if (replacing) {
        const copies = try a.alloc(Entry, pending.len);
        for (pending, copies) |item, *copy| copy.* = try window.clone(a, item);
        pending = copies;
    }
    if (action == .start and th.env != null) {
        change.preparation = .{ .turn = turn, .steering = pending };
        change.discover = .{ .id = try seq.take(ids.CallId) };
        return;
    }
    var entries: std.ArrayList(Entry) = .empty;
    try entries.appendSlice(a, change.entries);
    try entries.appendSlice(a, pending);
    if (action == .failed or action == .cancelled) {
        const unprocessed = try a.alloc(ids.EntryId, pending.len);
        for (pending, unprocessed) |item, *id| id.* = item.id;
        const end: storage.TurnEnd = .{ .turn = turn, .status = if (action == .cancelled) .cancelled else .failed, .unprocessed = unprocessed };
        try entries.append(a, .{ .id = try seq.take(ids.EntryId), .timestamp = change.timestamp, .turn = turn, .data = .{ .turn_end = end } });
        change.end = end;
    } else {
        const first = replacing or !th.baseline;
        const system = if (action == .discovered) try projection.System.initial(a, th.env.?, th.catalog, action.discovered) else if (first) projection.System{ .codemode = th.catalog.code_prompt } else th.system;
        const sections = try system.delta(a, th.system, first);
        if (first or sections.len != 0) {
            const declaration: msg.Message = .{ .system = .{
                .content = if (first) th.instructions else null,
                .sections = sections,
                .tools_added = if (first) th.catalog.definitions else &.{},
            } };
            _ = try wire.encodedSize(declaration);
            try entries.append(a, .{ .id = try seq.take(ids.EntryId), .timestamp = change.timestamp, .turn = null, .data = .{ .message = declaration } });
            change.system = system;
        }
        var items: std.ArrayList(msg.Message) = .empty;
        try items.appendSlice(a, change.items);
        for (pending) |entry| try items.append(a, entry.data.message);
        change.items = items.items;
        change.next = .{ .id = try seq.take(ids.CallId) };
    }
    change.entries = entries.items;
}

pub fn cutoff(rows: []const Entry) ?ids.EntryId {
    var n = rows.len;
    while (n > 0) {
        n -= 1;
        if (rows[n].data == .message) return rows[n].id;
    }
    return null;
}
