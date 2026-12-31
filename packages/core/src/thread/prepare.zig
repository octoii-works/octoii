//! Continue a turn accepted while a standalone summary was running.
//! Build the entire transition before releasing the old window.
const std = @import("std");
const ids = @import("../ids.zig");
const environment = @import("environment.zig");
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
    const turn = th.phase.preparingTurn() orelse return;
    const replacing = change.window != null;
    // A new window retires every previous payload arena, including guidance.
    var pending: []const Entry = th.store.steering.items;
    if (replacing) {
        const copies = try a.alloc(Entry, pending.len);
        for (pending, copies) |item, *copy| copy.* = try window.clone(a, item);
        pending = copies;
    }
    if (action == .start and th.caps.env != null) {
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
        const first = replacing or !th.caps.baseline;
        const system = if (action == .discovered) try projection.System.initial(a, th.caps.env.?, th.available(), action.discovered) else if (first) projection.System{ .codemode = th.available().code_prompt } else th.caps.system;
        if (try environment.declaration(th, a, system, first)) |declaration| {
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

/// Keep committed section bytes independent of the replaceable catalog arena.
/// Reuse the last declaration when the namespace list did not change.
pub fn refreshDirectory(th: anytype, a: Allocator, seq: *ids.IdSequence, change: *Change) !void {
    const catalog = th.available();
    const first = change.window != null or !th.caps.baseline;
    const changed = first or !projection.same(catalog.code_prompt, th.caps.system.codemode);
    var system = change.system orelse th.caps.system;
    system.codemode = if (catalog.code_prompt) |prompt| if (changed) try a.dupe(u8, prompt) else th.caps.system.codemode else null;
    if (changed) system.rendered = null;
    if (th.caps.env != null) {
        const guidelines = try projection.System.guidance(a, catalog);
        if (!projection.same(system.guidelines, guidelines)) {
            system.guidelines = guidelines;
            system.rendered = null;
        }
    }
    const declaration = try environment.declaration(th, a, system, first) orelse {
        if (change.system != null) change.system = system;
        return;
    };
    const n = change.entries.len;
    const declared = n > 0 and change.entries[n - 1].data == .message and change.entries[n - 1].data.message == .system;
    const rows = try a.alloc(Entry, n + @as(usize, @intFromBool(!declared)));
    @memcpy(rows[0..n], change.entries);
    if (!declared) rows[n] = .{ .id = try seq.take(ids.EntryId), .timestamp = change.timestamp, .turn = null, .data = .{ .message = declaration } };
    rows[rows.len - 1].data.message = declaration;
    _ = try wire.encodedSize(declaration);
    change.entries = rows;
    change.system = system;
}
