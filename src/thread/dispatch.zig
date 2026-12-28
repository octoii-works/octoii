//! A serial batch cursor. Each transition is prepared before dispatch, including
//! hook boundaries and the real result required for a post-call transformation.
const std = @import("std");
const tools = @import("../tools.zig");
const ids = @import("../ids.zig");
const msg = @import("../message.zig");
const wire = @import("../message/wire.zig");
const storage = @import("../storage.zig");
const Event = @import("../event.zig").Event;
const Change = @import("commit.zig").Change;
const Allocator = std.mem.Allocator;
const Frame = tools.Frame;
const Result = msg.ToolResultMessage;

pub const Action = union(enum) {
    start: storage.Entry,
    before: tools.HookAction,
    result: tools.ToolResult,
    after: tools.ToolResultPatch,
    cancel,
    recover: bool,
};

fn diagnostic(a: Allocator, f: Frame, status: tools.ToolStatus, code: []const u8, text: []const u8) !Result {
    const message = if (text.len <= 4096 and std.unicode.utf8ValidateSlice(text)) try a.dupe(u8, text) else code;
    return .{ .call_id = f.ticket.id, .name = f.name, .status = status, .content = &.{}, .diagnostics = try a.dupe(msg.Diagnostic, &.{.{ .severity = .@"error", .code = code, .message = message }}) };
}

fn owned(a: Allocator, result: Result) !Result {
    const value: msg.Message = .{ .tool_result = result };
    const bytes = try value.encode(a);
    const json = try std.json.parseFromSliceLeaky(std.json.Value, a, bytes, .{ .parse_numbers = false });
    return (try wire.tagged(msg.Message, a, json, "role")).tool_result;
}

fn valid(a: Allocator, f: Frame) !bool {
    _ = tools.decode(a, f.name, f.arguments) catch |err| switch (err) {
        error.OutOfMemory => return err,
        else => return false,
    };
    return true;
}

pub fn assistant(items: []const msg.Message) ![]const msg.AssistantContent {
    var i = items.len;
    while (i > 0) {
        i -= 1;
        if (items[i] == .assistant) return items[i].assistant.content;
        if (items[i] != .tool_result) break;
    }
    return error.Corrupt;
}

pub fn prepare(th: anytype, a: Allocator, seq: *ids.IdSequence, timestamp: u64, action: Action) !Change {
    const active = th.active.?;
    var rows: std.ArrayList(storage.Entry) = .empty;
    var items: std.ArrayList(msg.Message) = .empty;
    var notices: std.ArrayList(Event) = .empty;
    const blocks = if (action == .start) action.start.data.message.assistant.content else try assistant(th.context.items);
    const frame = active.tool;
    var final: ?Result = null;
    var cancel = false;
    const lost = action == .recover and !action.recover;
    var cursor: usize = 0;
    if (action == .start) {
        if (active.ticket.attempt > 1) try notices.append(a, .{ .retry_end = active.ticket });
        const entry = action.start;
        try rows.append(a, entry);
        try items.append(a, entry.data.message);
        if (active.assistant == null) try notices.append(a, .{ .message_start = .{ .id = entry.id, .ticket = active.ticket, .role = .assistant } });
        try notices.append(a, .{ .message_end = .{ .id = entry.id, .ticket = active.ticket, .message = entry.data.message } });
    } else {
        var f = frame.?;
        while (cursor < blocks.len) : (cursor += 1) {
            if (blocks[cursor] == .tool_call and blocks[cursor].tool_call.id == f.ticket.id) break;
        }
        if (cursor == blocks.len) return error.Corrupt;
        cursor += 1;
        cancel = f.cancelling;
        switch (action) {
            .start => unreachable,
            .before => |decision| switch (decision) {
                .proceed => |replacement| {
                    if (replacement) |value| {
                        f.arguments = tools.cloneJson(a, value) catch |err| switch (err) {
                            error.OutOfMemory => return err,
                            else => .null,
                        };
                    }
                    if (try valid(a, f)) f.stage = .running else final = try diagnostic(a, f, .failed, "invalid_arguments", "Invalid tool arguments.");
                },
                .skip => |reason| final = try diagnostic(a, f, .failed, "skipped", reason),
                .failed => |reason| final = try diagnostic(a, f, .failed, "hook_failed", reason),
            },
            .result => |r| {
                const result = owned(a, .{ .call_id = f.ticket.id, .name = f.name, .content = r.output, .status = r.status, .details = r.details, .diagnostics = r.diagnostics, .usage = r.usage }) catch |err| switch (err) {
                    error.OutOfMemory => return err,
                    else => try diagnostic(a, f, r.status, "invalid_output", "Invalid tool output."),
                };
                try notices.append(a, .{ .tool_end = .{ .ticket = f.ticket, .status = r.status } });
                if (th.hooks.after_tool_call and !cancel) {
                    f.stage = .after;
                    f.result = result;
                    if (r.structured_output) |json| {
                        f.structured_output = tools.cloneJson(a, json) catch |err| switch (err) {
                            error.OutOfMemory => return err,
                            else => null,
                        };
                        if (f.structured_output == null) f.result = try diagnostic(a, f, r.status, "invalid_output", "Invalid structured tool output.");
                    }
                } else final = result;
            },
            .after => |patch| {
                var result = f.result.?;
                if (patch.output) |data| result.content = data;
                if (patch.details) |data| result.details = data;
                if (patch.diagnostics) |data| result.diagnostics = data;
                final = owned(a, result) catch |err| switch (err) {
                    error.OutOfMemory => return err,
                    else => try diagnostic(a, f, result.status, "invalid_output", "Invalid hook output."),
                };
            },
            .recover => {
                if (lost) {
                    final = try diagnostic(a, f, .interrupted, "interrupted", "Execution target changed. The operation may have taken effect.");
                } else if (cancel or (f.stage == .running and (f.replay == .unsafe or f.ticket.attempt >= 5))) {
                    final = try diagnostic(a, f, if (f.replay == .unsafe) .interrupted else if (cancel) .cancelled else .failed, if (f.replay == .unsafe) "interrupted" else if (cancel) "cancelled" else "restart_limit", if (f.replay == .unsafe) "Execution interrupted. The operation may have taken effect." else "Read stopped during recovery.");
                } else if (f.stage == .running) f.ticket = try f.ticket.retry();
            },
            .cancel => {
                cancel = true;
                if (f.stage == .running) f.cancelling = true else final = f.result orelse try diagnostic(a, f, .cancelled, "cancelled", "Cancelled before dispatch.");
            },
        }
        if (final == null) return .{ .timestamp = timestamp, .tool = f, .notices = notices.items };
    }

    while (true) {
        if (final) |result| {
            const m: msg.Message = .{ .tool_result = result };
            const entry: storage.Entry = .{ .turn = active.turn, .timestamp = timestamp, .id = try seq.take(ids.EntryId), .data = .{ .message = m } };
            try rows.append(a, entry);
            try items.append(a, m);
            final = null;
        }
        while (cursor < blocks.len and blocks[cursor] != .tool_call) cursor += 1;
        if (cursor == blocks.len) break;
        const call = blocks[cursor].tool_call;
        cursor += 1;
        const kind = th.catalog.find(call.name);
        const f: Frame = .{ .ticket = .{ .id = call.id }, .name = call.name, .arguments = call.arguments, .stage = if (th.hooks.before_tool_call) .before else .running, .replay = if (kind) |k| k.replay() else .unsafe };
        if (lost) {
            final = try diagnostic(a, f, .failed, "binding_mismatch", "Original tool binding is unavailable.");
        } else if (cancel) {
            final = try diagnostic(a, f, .cancelled, "cancelled", "Cancelled before dispatch.");
        } else if (kind == null) {
            final = try diagnostic(a, f, .failed, "unavailable", "Tool unavailable.");
        } else if (f.arguments != .object or (f.stage == .running and !try valid(a, f))) {
            final = try diagnostic(a, f, .failed, "invalid_arguments", "Invalid tool arguments.");
        } else {
            return .{ .timestamp = timestamp, .entries = rows.items, .items = items.items, .tool = f, .notices = notices.items };
        }
    }

    try notices.append(a, .{ .step_end = .{ .ticket = active.ticket, .status = if (cancel) .cancelled else if (lost) .failed else .completed } });
    try rows.appendSlice(a, th.steering.items);
    if (cancel or lost) {
        const pending = try a.alloc(ids.EntryId, th.steering.items.len);
        for (th.steering.items, pending) |entry, *slot| slot.* = entry.id;
        const end: storage.TurnEnd = .{ .turn = active.turn, .status = if (cancel) .cancelled else .failed, .unprocessed = pending };
        try rows.append(a, .{ .id = try seq.take(ids.EntryId), .turn = active.turn, .timestamp = timestamp, .data = .{ .turn_end = end } });
        return .{ .timestamp = timestamp, .entries = rows.items, .items = items.items, .end = end, .notices = notices.items };
    }
    for (th.steering.items) |entry| try items.append(a, entry.data.message);
    return .{ .timestamp = timestamp, .entries = rows.items, .items = items.items, .next = .{ .id = try seq.take(ids.CallId) }, .notices = notices.items };
}
