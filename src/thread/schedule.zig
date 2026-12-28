//! Budget the complete next request. Only a paired prefix is eligible for a summary.
const std = @import("std");
const ctx = @import("../context.zig");
const msg = @import("../message.zig");
const ids = @import("../ids.zig");
const storage = @import("../storage.zig");
const window = @import("window.zig");
const Change = @import("commit.zig").Change;
const Allocator = std.mem.Allocator;

pub const Limits = struct {
    context_window: ?u32 = null,
    reserve_tokens: u32 = 16384,
    keep_recent_tokens: u32 = 20000,

    pub fn budget(self: Limits, explicit: ?u32) ?ctx.Budget {
        return .{ .window = self.context_window orelse return null, .reserve = self.reserve_tokens, .explicit = explicit };
    }
};

pub fn estimate(th: anytype, system: ctx.System, items: []const msg.Message, measured_after: ?usize) !u64 {
    var sum: u64 = 0;
    var start: usize = 0;
    if (measured_after) |n| {
        if (n > 0 and n <= items.len and items[n - 1] == .assistant) {
            const last = items[n - 1].assistant;
            if (std.mem.eql(u8, last.model.provider, th.model.provider) and std.mem.eql(u8, last.model.id, th.model.id)) {
                if (ctx.measured(last.usage orelse .{})) |value| {
                    sum = value;
                    start = n;
                }
            }
        }
    }
    if (start == 0) {
        const base: msg.Message = .{ .system = .{ .content = system.rendered orelse th.instructions, .tools_added = th.catalog.definitions } };
        sum = try ctx.tokens(base);
    }
    for (items[start..]) |item| sum +|= try ctx.tokens(item);
    return sum;
}

fn recentMeasurement(th: anytype, change: Change) ?usize {
    if (change.system != null) return null;
    var i = change.items.len;
    while (i > 0) {
        i -= 1;
        if (change.items[i] == .assistant) return th.context.items.len + i + 1;
    }
    return th.measuredAfter();
}

pub fn hardLimit(b: ctx.Budget) u64 {
    return b.window -| @min(256, b.window / 64) -| (b.explicit orelse 1);
}

pub fn plan(th: anytype, scratch: Allocator, seq: *ids.IdSequence, change: *Change) !void {
    if (change.resuming or th.preparing != null or change.summary != null or change.summary_end != null) return;
    const ended = change.end != null and change.end.?.status == .completed;
    const requested = th.control.requested;
    if (change.next == null and !(ended and requested != null)) return;
    const budget = th.limits.budget(th.model_options.max_output_tokens);
    if (budget == null and requested == null) return;
    const all = try std.mem.concat(scratch, msg.Message, &.{ th.context.items, change.items });
    const system = change.system orelse th.system;
    const before = try estimate(th, system, all, recentMeasurement(th, change.*));
    const hard = if (budget) |b| hardLimit(b) else std.math.maxInt(u64);
    if (requested == null and (!budget.?.needsCompaction(before) or th.control.low_returns >= 3 or before < th.control.pause_until)) {
        if (before > hard) return error.ContextOverflow;
        return;
    }

    const n = if (ended) 0 else th.steering.items.len;
    const history = all[0 .. all.len - n];
    const keep = requested orelse th.limits.keep_recent_tokens;
    var count = ctx.cut(history, th.compaction != null, keep) catch |err| switch (err) {
        error.NothingToCompact => {
            if (before > hard) return error.ContextOverflow;
            return;
        },
        else => return err,
    };
    if (budget != null and !ended) {
        const minimum = try estimate(th, system, all[history.len..], null);
        if (minimum > hard) return error.ContextOverflow;
        var tail = try estimate(th, system, all[count..], null);
        const room = hard -| @min(1024, hard / 8);
        while (tail > room and count < history.len) {
            const next = nextStep(history, count) orelse break;
            for (history[count..next]) |m| tail -|= try ctx.tokens(m);
            count = next;
        }
        if (tail > hard) return error.ContextOverflow;
    }

    const chunk_end = try chunkEnd(th, history[0..count], 0, null) orelse {
        if (!ended and before > hard) return error.ContextOverflow;
        var control = th.control;
        control.requested = null;
        change.control = control;
        return;
    };
    // The final system delta and queued guidance belong to the next conversation,
    // never to the summary. A newly accepted task stays in the suffix.
    if (!ended) {
        var len = change.entries.len;
        if (len > 0 and change.entries[len - 1].data == .message and change.entries[len - 1].data.message == .system) len -= 1;
        change.entries = change.entries[0 .. len - n];
        change.items = change.items[0 .. change.items.len - n];
        change.system = null;
        change.begin_turn = th.active == null;
        change.preparation = .{ .turn = th.currentTurn() orelse change.entries[0].id, .steering = th.steering.items };
    }
    var control = th.control;
    control.requested = null;
    change.control = control;
    const ticket = change.next orelse ids.Ticket{ .id = try seq.take(ids.CallId) };
    change.next = null;
    change.summary = .{
        .ticket = ticket,
        .model = th.model,
        .source = th.source,
        .options = th.model_options,
        .from = try boundary(th, change.entries, count, history.len),
        .end = chunk_end,
        .count = std.math.cast(u32, count) orelse return error.HistoryLimit,
        .reason = if (ended) .standalone else if (requested != null) .manual else .automatic,
        .before = try estimate(th, system, history, null),
    };
}

fn nextStep(items: []const msg.Message, first: usize) ?usize {
    var i = first;
    while (i < items.len and items[i] == .user) i += 1;
    if (i == items.len or items[i] != .assistant) return null;
    i += 1;
    while (i < items.len and items[i] == .tool_result) i += 1;
    return i;
}

pub fn boundary(th: anytype, rows: []const storage.Entry, count: usize, total: usize) !storage.Location {
    if (count < th.context.items.len) return window.start(th, count);
    const pos = try th.position.advance(rows);
    if (count == total) return .{ .segment = pos.segment, .offset = pos.offset };
    var offset: u64 = if (pos.segment == th.position.segment) th.position.offset else 0;
    var index = th.context.items.len;
    for (rows, 0..) |row, i| {
        if (window.visible(rows, i)) {
            if (index == count) return .{ .segment = pos.segment, .offset = offset };
            index += 1;
        }
        offset += try row.lineSize();
    }
    return error.Corrupt;
}

pub fn feedback(th: anytype, job: storage.SummaryJob, change: *Change) !void {
    if (job.reason == .standalone) return;
    var control = th.control;
    if (change.window != null) {
        const after = try estimate(th, th.system, change.items, null);
        if (@as(u128, after) * 10 >= @as(u128, job.before) * 9) {
            control.low_returns +|= 1;
            if (th.limits.budget(th.model_options.max_output_tokens)) |b| control.pause_until = after +| @max(1, hardLimit(b) / 10);
        } else {
            control.low_returns = 0;
            control.pause_until = 0;
        }
    }
    change.control = control;
}

pub fn verifyContinuation(th: anytype, scratch: Allocator, change: Change) !void {
    if (change.next == null or th.preparing == null) return;
    const budget = th.limits.budget(th.model_options.max_output_tokens) orelse return;
    const items = if (change.window != null) change.items else try std.mem.concat(scratch, msg.Message, &.{ th.context.items, change.items });
    const input = try estimate(th, change.system orelse th.system, items, null);
    if (input > hardLimit(budget)) return error.ContextOverflow;
}

pub fn failTurn(th: anytype, a: Allocator, seq: *ids.IdSequence, change: *Change) !void {
    const turn = th.currentTurn().?;
    var rows: std.ArrayList(storage.Entry) = .empty;
    try rows.appendSlice(a, change.entries);
    if (change.system != null and rows.items.len > 0 and rows.items[rows.items.len - 1].data == .message and rows.items[rows.items.len - 1].data.message == .system) {
        _ = rows.pop();
        change.system = null;
    }
    const n = th.steering.items.len;
    const unprocessed = try a.alloc(ids.EntryId, n);
    for (rows.items[rows.items.len - n ..], unprocessed) |item, *id| id.* = item.id;
    const end: storage.TurnEnd = .{ .turn = turn, .status = .failed, .unprocessed = unprocessed };
    try rows.append(a, .{ .id = try seq.take(ids.EntryId), .turn = turn, .timestamp = change.timestamp, .data = .{ .turn_end = end } });
    change.entries = rows.items;
    change.items = change.items[0 .. change.items.len - n];
    change.next = null;
    change.end = end;
}

/// One provider attempt covers as many complete steps as will fit. The
/// preceding candidate replaces earlier chunks and never joins the transcript.
pub fn chunkEnd(th: anytype, items: []const msg.Message, start: usize, previous: ?[]const u8) !?u32 {
    const budget = th.limits.budget(th.model_options.max_output_tokens);
    const hard = if (budget) |b| hardLimit(b) else std.math.maxInt(u64);
    const input_limit = @min(hard, 3 * 1024 * 1024);
    var size: u64 = (@embedFile("summary.txt").len + 3) / 4 + 64;
    if (previous) |text| size += (text.len + 3) / 4 + 24;
    var i = start;
    while (i < items.len) {
        const next = nextStep(items, i) orelse return error.IncompleteStep;
        for (items[i..next]) |item| size +|= try ctx.tokens(item);
        if (size > input_limit) break;
        i = next;
    }
    if (i == start) return null;
    return std.math.cast(u32, i) orelse error.HistoryLimit;
}

pub fn chunkItems(th: anytype, a: Allocator, job: storage.SummaryJob) ![]const msg.Message {
    const previous = job.previous orelse return &.{};
    const prefix = try ctx.wrap(a, previous);
    return std.mem.concat(a, msg.Message, &.{ &.{prefix}, th.context.items[job.start..job.end] });
}
