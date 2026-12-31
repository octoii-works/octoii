//! Budget the complete next request. Only a paired prefix is eligible for a summary.
const std = @import("std");
const model = @import("../model.zig");
const ctx = @import("../context.zig");
const msg = @import("../message.zig");
const ids = @import("../ids.zig");
const storage = @import("../storage.zig");
const window = @import("window.zig");
const Change = @import("commit.zig").Change;
const Allocator = std.mem.Allocator;

pub const Limits = struct {
    context_window: ?u32 = null,
    max_output_tokens: ?u32 = null,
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
            if (std.mem.eql(u8, last.model.provider, th.settings.model.provider) and std.mem.eql(u8, last.model.id, th.settings.model.id)) {
                if (ctx.measured(last.usage orelse .{})) |value| {
                    sum = value;
                    start = n;
                }
            }
        }
    }
    if (start == 0) {
        const base: msg.Message = .{ .system = .{ .content = system.rendered orelse th.settings.instructions, .tools_added = th.available().definitions } };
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
        if (change.items[i] == .assistant) return th.store.context.items.len + i + 1;
    }
    return th.measuredAfter();
}

pub fn hardLimit(b: ctx.Budget) u64 {
    return b.window -| @min(256, b.window / 64) -| (b.explicit orelse 1);
}

const preview = @import("preview.zig");

fn projectTools(a: Allocator, items: []const msg.Message, cap: u32) ![]const msg.Message {
    const copy = try a.dupe(msg.Message, items);
    for (copy) |*item| {
        if (item.* == .tool_result) try preview.limit(a, &item.tool_result, cap);
    }
    return copy;
}

// The cap belongs to the frozen request, even if configuration changed during backoff.
pub fn replay(th: anytype, change: *Change) !void {
    const cap = th.phase.active.preview_bytes orelse return;
    change.preview_bytes = cap;
    if (change.retry_at == null) change.request_items = try projectTools(th.runtime.request_arena.allocator(), th.store.context.items, cap);
}

fn fit(th: anytype, change: *Change, system: ctx.System, all: []const msg.Message, measured: ?usize, hard: u64) !u64 {
    var before = try estimate(th, system, all, measured);
    var largest: usize = 0;
    for (all) |item| {
        if (item != .tool_result) continue;
        var size: usize = 0;
        for (item.tool_result.content) |block| {
            if (block == .text) size += block.text.text.len;
        }
        largest = @max(largest, size);
    }
    if (largest <= preview.minimum) return before;
    // A previous usage sample may describe a shortened prefix. Check the
    // original messages before sending them with that sample.
    if (measured != null and before <= hard) {
        const full = try estimate(th, system, all, null);
        if (full > hard) before = full;
    }
    if (before <= hard) return before;
    // The request arena can already own a source-filtered view. Trial
    // previews must not invalidate it when the budget needs another pass.
    var trial = std.heap.ArenaAllocator.init(th.gpa);
    defer trial.deinit();
    var cap: u32 = @intCast(@min(largest, preview.maximum));
    while (cap > preview.minimum) {
        cap = @max(preview.minimum, cap / 2);
        const projected = try projectTools(trial.allocator(), all, cap);
        const after = try estimate(th, system, projected, null);
        if (after <= hard) {
            change.preview_bytes = cap;
            change.request_items = try projectTools(th.runtime.request_arena.allocator(), all, cap);
            return after;
        }
        _ = trial.reset(.free_all);
    }
    return before;
}

pub fn plan(th: anytype, scratch: Allocator, seq: *ids.IdSequence, change: *Change) !void {
    if (change.resuming or th.phase.preparingTurn() != null or change.summary != null or change.summary_end != null) return;
    const ended = change.end != null and change.end.?.status == .completed;
    const requested = th.settings.control.requested;
    if (change.next == null and !(ended and requested != null)) return;
    const budget = th.settings.limits.budget(th.settings.model_options.max_output_tokens);
    if (budget == null and requested == null) return;
    const all = change.request_items orelse try std.mem.concat(scratch, msg.Message, &.{ th.store.context.items, change.items });
    const system = change.system orelse th.caps.system;
    const hard = if (budget) |b| hardLimit(b) else std.math.maxInt(u64);
    const measured = if (change.request_items != null) null else recentMeasurement(th, change.*);
    const before = if (requested == null) try fit(th, change, system, all, measured, hard) else try estimate(th, system, all, measured);
    if (change.preview_bytes != null) return;
    if (requested == null and (!budget.?.needsCompaction(before) or th.settings.control.low_returns >= storage.Control.low_return_limit or before < th.settings.control.pause_until)) {
        if (before > hard) return error.ContextOverflow;
        return;
    }

    const n = if (ended) 0 else th.store.steering.items.len;
    const history = all[0 .. all.len - n];
    const keep = requested orelse th.settings.limits.keep_recent_tokens;
    var count = ctx.cut(history, th.store.compaction != null, keep) catch |err| switch (err) {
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

    const binding = th.summaryBinding();
    const chunk_end = try chunkEnd(th.gpa, binding, history[0..count], 0, null) orelse {
        if (!ended and before > hard) return error.ContextOverflow;
        var control = th.settings.control;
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
        change.begin_turn = th.phase != .active;
        change.preparation = .{ .turn = th.currentTurn() orelse change.entries[0].id, .steering = th.store.steering.items };
    }
    var control = th.settings.control;
    control.requested = null;
    change.control = control;
    const ticket = change.next orelse ids.Ticket{ .id = try seq.take(ids.CallId) };
    change.next = null;
    change.summary = .{
        .ticket = ticket,
        .binding = binding,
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
    if (count < th.store.context.items.len) return window.start(th, count);
    const pos = try th.store.position.advance(rows);
    if (count == total) return .{ .segment = pos.segment, .offset = pos.offset };
    var offset: u64 = if (pos.segment == th.store.position.segment) th.store.position.offset else 0;
    var index = th.store.context.items.len;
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
    var control = th.settings.control;
    if (change.window != null) {
        const after = try estimate(th, th.caps.system, change.items, null);
        if (@as(u128, after) * 10 >= @as(u128, job.before) * 9) {
            control.low_returns +|= 1;
            if (th.settings.limits.budget(th.settings.model_options.max_output_tokens)) |b| control.pause_until = after +| @max(1, hardLimit(b) / 10);
        } else {
            control.low_returns = 0;
            control.pause_until = 0;
        }
    }
    change.control = control;
}

pub fn verifyContinuation(th: anytype, scratch: Allocator, change: *Change) !void {
    if (change.next == null or th.phase.preparingTurn() == null) return;
    const budget = th.settings.limits.budget(th.settings.model_options.max_output_tokens) orelse return;
    const items = change.request_items orelse if (change.window != null) change.items else try std.mem.concat(scratch, msg.Message, &.{ th.store.context.items, change.items });
    const input = try fit(th, change, change.system orelse th.caps.system, items, null, hardLimit(budget));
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
    const n = th.store.steering.items.len;
    const unprocessed = try a.alloc(ids.EntryId, n);
    for (rows.items[rows.items.len - n ..], unprocessed) |item, *id| id.* = item.id;
    const end: storage.TurnEnd = .{ .turn = turn, .status = .failed, .unprocessed = unprocessed };
    try rows.append(a, .{ .id = try seq.take(ids.EntryId), .turn = turn, .timestamp = change.timestamp, .data = .{ .turn_end = end } });
    change.entries = rows.items;
    change.items = change.items[0 .. change.items.len - n];
    change.next = null;
    change.end = end;
}

/// A provider may count more input than our estimate. Reduce the rejected
/// chunk at a complete step, leaving the selected range and prefix intact.
pub fn smallerChunk(items: []const msg.Message, job: storage.SummaryJob) ?u32 {
    const midpoint = job.start + (job.end - job.start) / 2;
    var cursor: usize = job.start;
    var end: ?u32 = null;
    while (nextStep(items[0..job.end], cursor)) |next| {
        if (next >= job.end) break;
        end = @intCast(next);
        if (next >= midpoint) break;
        cursor = next;
    }
    return end;
}

fn content(a: Allocator, blocks: []const msg.Content, accepts_images: bool) ![]const msg.Content {
    if (accepts_images or !@import("../model/images.zig").contains(blocks)) return blocks;
    const copy = try a.dupe(msg.Content, blocks);
    for (copy) |*block| if (block.* == .image) {
        const image = block.image;
        const text = try std.fmt.allocPrint(a, "[Image omitted: {s}, {d}x{d}]", .{ image.mime_type, image.width, image.height });
        block.* = .{ .text = .{ .text = text } };
    };
    return copy;
}

// The summary provider only needs visible transcript data. Keep call IDs,
// arguments and results paired even when the target has no tool support.
fn project(a: Allocator, images: model.ImageInput, item: msg.Message) !msg.Message {
    var result = item;
    switch (result) {
        .system => return error.InvalidMessage,
        .user => |*user| user.content = try content(a, user.content, images != .none),
        .assistant => |*assistant| {
            assistant.source = null;
            assistant.usage = null;
            var parts: std.ArrayList(msg.AssistantContent) = .empty;
            for (assistant.content) |part| switch (part) {
                .reasoning => continue,
                .text => try parts.append(a, part),
                .tool_call => |call| {
                    var visible = call;
                    visible.provider_data = null;
                    try parts.append(a, .{ .tool_call = visible });
                },
            };
            if (parts.items.len == 0) try parts.append(a, .{ .text = .{ .text = "[No visible reply]" } });
            assistant.content = parts.items;
        },
        .tool_result => |*tool| {
            tool.usage = null;
            tool.details = null;
            tool.content = try content(a, tool.content, images == .all);
        },
    }
    return result;
}

/// Each chunk uses the original summary binding, even if the conversation
/// model changes while an earlier chunk is in flight.
pub fn chunkEnd(gpa: Allocator, binding: model.Binding, items: []const msg.Message, start: usize, previous: ?[]const u8) !?u32 {
    const limits: Limits = .{ .context_window = binding.context_window };
    const budget = limits.budget(binding.options.max_output_tokens);
    const hard = if (budget) |b| hardLimit(b) else std.math.maxInt(u64);
    const input_limit = @min(hard, 3 * 1024 * 1024);
    var size: u64 = (@embedFile("summary.txt").len + 3) / 4 + 64;
    var scratch = std.heap.ArenaAllocator.init(gpa);
    defer scratch.deinit();
    const a = scratch.allocator();
    if (previous) |text| size += try ctx.tokens(try ctx.wrap(a, text));
    var i = start;
    while (i < items.len) {
        const next = nextStep(items, i) orelse return error.IncompleteStep;
        for (items[i..next]) |item| {
            defer _ = scratch.reset(.{ .retain_with_limit = 8192 });
            size +|= try ctx.tokens(try project(a, binding.images, item));
            if (size > input_limit) break;
        }
        if (size > input_limit) break;
        i = next;
    }
    if (i == start) return null;
    return std.math.cast(u32, i) orelse error.HistoryLimit;
}

/// A first chunk can include messages in the pending commit. Prepare the
/// entire projection before publishing it or exposing any borrowed slices.
pub fn chunkItems(th: anytype, a: Allocator, job: storage.SummaryJob, pending: []const msg.Message) ![]const msg.Message {
    const prior = th.store.context.items;
    if (job.end > prior.len + pending.len or job.start >= job.end) return error.IncompleteStep;
    const offset: usize = @intFromBool(job.previous != null);
    const result = try a.alloc(msg.Message, (job.end - job.start) + offset);
    if (job.previous) |text| result[0] = try ctx.wrap(a, text);
    for (result[offset..], job.start..) |*out, i| {
        const item = if (i < prior.len) prior[i] else pending[i - prior.len];
        out.* = try project(a, job.binding.images, item);
    }
    return result;
}

test "summary projection retains tool identity and visible text without opaque data or unsupported images" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const id: ids.CallId = @fromBackingInt(9);
    const private = std.json.Value{ .string = "opaque" };
    const media: msg.Content = .{ .image = .{ .blob = "image-ref", .width = 2048, .height = 2048, .mime_type = "image/png" } };
    const items = [_]msg.Message{
        .{ .user = .{ .content = &.{ media, .{ .text = .{ .text = "visible" } } } } },
        .{ .assistant = .{ .model = try model.ModelRef.parse("chat/a"), .stop_reason = .tool_calls, .usage = .{ .input = 10 }, .content = &.{
            .{ .reasoning = .{ .text = "hidden", .provider_data = private } },
            .{ .tool_call = .{ .id = id, .name = "read", .arguments = .{ .object = .empty }, .provider_data = private } },
        } } },
        .{ .tool_result = .{ .call_id = id, .name = "read", .content = &.{media}, .status = .completed, .details = private } },
    };
    var binding: model.Binding = .{ .ref = try model.ModelRef.parse("summary/b"), .context_window = 1024, .images = .none };
    try t.expectEqual(3, (try chunkEnd(t.allocator, binding, &items, 0, null)).?);
    binding.images = .all;
    try t.expectEqual(null, try chunkEnd(t.allocator, binding, &items, 0, null));
    const projected = try project(a, .none, items[0]);
    try t.expect(std.mem.find(u8, projected.user.content[0].text.text, "Image omitted") != null);
    try t.expectEqualStrings("visible", projected.user.content[1].text.text);
    try t.expect((try project(a, .user, items[0])).user.content[0] == .image);
    const reply = (try project(a, .none, items[1])).assistant;
    try t.expect(reply.usage == null and reply.content.len == 1 and reply.content[0].tool_call.provider_data == null);
    const result = (try project(a, .user, items[2])).tool_result;
    try t.expectEqual(reply.content[0].tool_call.id, result.call_id);
    try t.expect(result.details == null and result.content[0] == .text);
    try t.expect(items[1].assistant.content[1].tool_call.provider_data != null and items[2].tool_result.content[0] == .image);
}
