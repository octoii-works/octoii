//! Each transition is prepared before dispatch, including
//! hook boundaries and the real result required for a post-call transformation.
const preview = @import("preview.zig");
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
const reads = @import("reads.zig");
const scripts = @import("script.zig");
const Result = msg.ToolResultMessage;

pub const Action = union(enum) {
    start: storage.Entry,
    run_script,
    restrict,
    rebind: ids.Ticket,
    before: tools.HookResolution,
    result: tools.ToolResult,
    discovered: @import("../env/discovery.zig").Discovery,
    after: tools.Transformed,
    cancel,
    recover: bool,
};

pub fn diagnostic(a: Allocator, f: Frame, status: tools.ToolStatus, code: []const u8, text: []const u8) !Result {
    const message = if (text.len <= 4096 and std.unicode.utf8ValidateSlice(text)) try a.dupe(u8, text) else code;
    return .{ .call_id = f.ticket.id, .name = f.name, .status = status, .content = &.{}, .diagnostics = try a.dupe(msg.Diagnostic, &.{.{ .severity = .@"error", .code = code, .message = message }}) };
}

// A result waiting for an after hook is not a deliverable result. Keep
// execution facts, never the unapproved content or structured value.
fn withheld(a: Allocator, f: *Frame, result: Result, code: []const u8) !Result {
    f.structured_output = null;
    var safe = try diagnostic(a, f.*, result.status, code, "Tool output was withheld because transformation did not complete.");
    safe.usage = result.usage;
    return safe;
}

fn revokeWaiting(a: Allocator, frame: Frame) ![]const ids.Ticket {
    var tickets: std.ArrayList(ids.Ticket) = .empty;
    if (frame.script) |script| {
        for (script.slots) |slot| {
            const child = slot.frame;
            if (child.stage != .running) try tickets.append(a, child.discovery orelse child.ticket);
        }
    } else if (frame.stage != .running) try tickets.append(a, frame.discovery orelse frame.ticket);
    return tickets.items;
}

pub fn withdrawn(config: storage.ThreadConfig, f: Frame, nested: bool) bool {
    return (f.waitingBinding() or f.stage == .before or f.stage == .checking) and (config.disabled(f.name) or (nested and config.disabled("execute")));
}

pub fn revocations(th: anytype, a: Allocator, config: storage.ThreadConfig) ![]const ids.Ticket {
    const active = th.active orelse return &.{};
    var tickets: std.ArrayList(ids.Ticket) = .empty;
    if (active.reads) |batch| {
        for (batch.slots) |slot| {
            if (slot == .open and withdrawn(config, slot.open, false)) try tickets.append(a, slot.open.ticket);
        }
    } else if (active.tool) |f| {
        if (f.script) |script| {
            for (script.slots) |slot| {
                if (withdrawn(config, slot.frame, true)) try tickets.append(a, slot.frame.discovery orelse slot.frame.ticket);
            }
        } else if (withdrawn(config, f, false)) try tickets.append(a, f.discovery orelse f.ticket);
    }
    return tickets.items;
}

fn owned(a: Allocator, result: Result) !Result {
    const value: msg.Message = .{ .tool_result = result };
    const bytes = try value.encode(a);
    const json = try std.json.parseFromSliceLeaky(std.json.Value, a, bytes, .{ .parse_numbers = false });
    return (try wire.tagged(msg.Message, a, json, "role")).tool_result;
}

pub fn valid(a: Allocator, f: Frame) !bool {
    if (f.arguments != .object) return false;
    if (std.mem.eql(u8, f.name, "execute")) {
        const args = wire.read(@import("../codemode/catalog.zig").Execute, a, f.arguments) catch return false;
        return args.code.len <= 65536;
    }
    if (std.mem.findScalar(u8, f.name, '.') != null) return true;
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

pub fn checkPath(f: *Frame, seq: *ids.IdSequence) !void {
    if (f.stage == .running and (std.mem.eql(u8, f.name, "write") or std.mem.eql(u8, f.name, "edit"))) f.stage = .checking;
    if (f.stage == .checking or f.stage == .reading) f.discovery = .{ .id = try seq.take(ids.CallId) };
}

pub fn prepare(th: anytype, a: Allocator, seq: *ids.IdSequence, timestamp: u64, action: Action) !Change {
    const active = th.active.?;
    var rows: std.ArrayList(storage.Entry) = .empty;
    var items: std.ArrayList(msg.Message) = .empty;
    var notices: std.ArrayList(Event) = .empty;
    const blocks = if (action == .start) action.start.data.message.assistant.content else if (active.provisional) |entry| entry.data.message.assistant.content else try assistant(th.context.items);
    var revoke: []const ids.Ticket = &.{};
    const frame = active.tool;
    var system = th.system;
    if (frame) |f| system.instructions = f.instructions;
    var final: ?Result = null;
    var cancel = false;
    const lost = action == .recover and !action.recover;
    var attachments: []const storage.Attachment = &.{};
    var store: ?[]const u8 = null;
    var cursor: usize = 0;
    if (action == .start) {
        if (active.ticket.attempt > 1) try notices.append(a, .{ .retry_end = active.ticket });
        const entry = action.start;
        try rows.append(a, entry);
        try items.append(a, entry.data.message);
        if (active.assistant == null) try notices.append(a, .{ .message_start = .{ .id = entry.id, .ticket = active.ticket, .role = .assistant } });
        try notices.append(a, .{ .message_end = .{ .id = entry.id, .ticket = active.ticket, .message = try @import("continuation.zig").publicMessage(a, entry.data.message) } });
    }
    if (active.reads != null or (action == .start and reads.eligible(th.available(), blocks))) {
        const update = try reads.advance(th, a, seq, blocks, action, &system, &notices);
        revoke = update.revoke;
        cancel = update.batch.cancelling;
        for (update.batch.slots) |slot| if (slot == .open) return .{
            .timestamp = timestamp,
            .entries = rows.items,
            .items = items.items,
            .notices = notices.items,
            .reads = update.batch,
            .launch = update.launch,
            .revoke = revoke,
            .provisional = !cancel and action != .recover and !th.hooks.before_tool_call and !th.hooks.after_tool_call,
        };
        for (update.batch.slots) |slot| {
            var m: msg.Message = .{ .tool_result = slot.done };
            try preview.limit(a, &m.tool_result, preview.maximum);
            try rows.append(a, .{ .turn = active.turn, .timestamp = timestamp, .id = try seq.take(ids.EntryId), .data = .{ .message = m } });
            try items.append(a, m);
        }
        cursor = blocks.len;
    } else if (action != .start) {
        var f = frame.?;
        while (cursor < blocks.len) : (cursor += 1) {
            if (blocks[cursor] == .tool_call and blocks[cursor].tool_call.id == f.ticket.id) break;
        }
        if (cursor == blocks.len) return error.Corrupt;
        cursor += 1;
        cancel = f.cancelling or action == .cancel;
        if (action == .cancel) revoke = try revokeWaiting(a, f);
        if (f.stage == .script) {
            const effect = try scripts.advance(th, a, seq, &f, action, timestamp, &system, &notices);
            attachments = effect.attachments;
            store = effect.store;
            if (effect.result) |value| {
                var r = value;
                var logs = std.json.Array.init(a);
                for (f.script.?.deliveries) |delivery| if (delivery.shell_output) |meta| {
                    try logs.append(meta);
                };
                if (logs.items.len != 0) {
                    if (r.details == null) r.details = .{ .object = .empty };
                    try r.details.?.object.put(a, "shellOutputs", .{ .array = logs });
                }
                f.script = null;
                try notices.append(a, .{ .tool_end = .{ .ticket = f.ticket, .status = r.status } });
                if (th.hooks.after_tool_call and !cancel and !lost) {
                    f.stage = .after;
                    f.result = r;
                } else final = r;
            } else return .{ .timestamp = timestamp, .tool = f, .notices = notices.items, .launch = effect.launch, .revoke = revoke };
        } else final = try transition(th, a, seq, &f, action, &system, &notices);
        if (final == null) {
            f.instructions = system.instructions;
            try beginScript(th.available().directory, a, &f, timestamp, &notices);
            return .{ .timestamp = timestamp, .code_store = store, .attachments = attachments, .tool = f, .notices = notices.items };
        }
    }

    while (true) {
        if (final) |result| {
            var m: msg.Message = .{ .tool_result = result };
            try preview.limit(a, &m.tool_result, preview.maximum);
            try storage.outputs.stamp(a, &m.tool_result, timestamp, th.output_retention_days);
            const entry: storage.Entry = .{ .turn = active.turn, .timestamp = timestamp, .id = try seq.take(ids.EntryId), .data = .{ .message = m } };
            try rows.append(a, entry);
            try items.append(a, m);
            final = null;
        }
        while (cursor < blocks.len and blocks[cursor] != .tool_call) cursor += 1;
        if (cursor == blocks.len) break;
        const call = blocks[cursor].tool_call;
        cursor += 1;
        const kind = th.available().lookup(call.name, false);
        var f: Frame = .{ .instructions = system.instructions, .ticket = .{ .id = call.id }, .name = call.name, .arguments = call.arguments, .stage = if (th.hooks.before_tool_call) .before else .running, .replay = if (kind) |k| k.replay else .unsafe };
        if (lost) {
            final = try diagnostic(a, f, .failed, "binding_mismatch", "Original tool binding is unavailable.");
        } else if (cancel) {
            final = try diagnostic(a, f, .cancelled, "cancelled", "Cancelled before dispatch.");
        } else if (kind == null) {
            final = try diagnostic(a, f, .failed, "unavailable", "Tool unavailable.");
        } else if (f.arguments != .object or (f.stage == .running and !try valid(a, f))) {
            final = try diagnostic(a, f, .failed, "invalid_arguments", "Invalid tool arguments.");
        } else {
            try checkPath(&f, seq);
            try beginScript(th.available().directory, a, &f, timestamp, &notices);
            return .{ .timestamp = timestamp, .code_store = store, .attachments = attachments, .entries = rows.items, .items = items.items, .tool = f, .notices = notices.items };
        }
    }

    try notices.append(a, .{ .step_end = .{ .ticket = active.ticket, .status = if (cancel) .cancelled else if (lost) .failed else .completed } });
    try rows.appendSlice(a, th.steering.items);
    if (cancel or lost) {
        const pending = try a.alloc(ids.EntryId, th.steering.items.len);
        for (th.steering.items, pending) |entry, *slot| slot.* = entry.id;
        const end: storage.TurnEnd = .{ .turn = active.turn, .status = if (cancel) .cancelled else .failed, .unprocessed = pending };
        try rows.append(a, .{ .id = try seq.take(ids.EntryId), .turn = active.turn, .timestamp = timestamp, .data = .{ .turn_end = end } });
        return .{ .timestamp = timestamp, .code_store = store, .attachments = attachments, .entries = rows.items, .items = items.items, .end = end, .revoke = revoke, .notices = notices.items };
    }
    for (th.steering.items) |entry| try items.append(a, entry.data.message);
    const sections = try system.delta(a, th.system, false);
    if (sections.len != 0) try rows.append(a, .{ .timestamp = timestamp, .id = try seq.take(ids.EntryId), .turn = null, .data = .{ .message = .{ .system = .{ .sections = sections } } } });
    return .{ .system = if (sections.len != 0) system else null, .timestamp = timestamp, .code_store = store, .attachments = attachments, .entries = rows.items, .items = items.items, .next = .{ .id = try seq.take(ids.CallId) }, .notices = notices.items };
}

fn beginScript(directory: []const u8, a: Allocator, f: *Frame, timestamp: u64, notices: *std.ArrayList(Event)) !void {
    if (f.stage != .running or !std.mem.eql(u8, f.name, "execute")) return;
    f.stage = .script;
    var hash: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(directory, &hash, .{});
    f.script = .{ .directory_hash = try a.dupe(u8, &std.fmt.bytesToHex(hash, .lower)), .directory = try a.dupe(u8, directory), .now = timestamp, .seed = @truncate(@backingInt(f.ticket.id)) };
    try notices.append(a, .{ .tool_start = f.ticket });
}

pub fn transition(th: anytype, a: Allocator, seq: *ids.IdSequence, f: *Frame, action: Action, system: *@import("../context.zig").System, notices: *std.ArrayList(Event)) !?Result {
    const cancel = f.cancelling;
    var final: ?Result = null;
    const lost = action == .recover and !action.recover;
    if (action == .restrict or (action == .recover and !lost and
        (withdrawn(th.config, f.*, false) or (f.stage == .running and f.replay == .safe and th.config.disabled(f.name)))))
        return try diagnostic(a, f.*, .failed, "unavailable", "Tool disabled before dispatch.");
    switch (action) {
        .start, .run_script, .restrict, .rebind => unreachable,
        .before => |decision| switch (decision.action) {
            .proceed => |replacement| {
                if (replacement) |value| {
                    f.arguments = tools.cloneJson(a, value) catch |err| switch (err) {
                        error.OutOfMemory => return err,
                        else => .null,
                    };
                }
                if (try valid(a, f.*)) f.stage = .running else final = try diagnostic(a, f.*, .failed, "invalid_arguments", "Invalid tool arguments.");
            },
            .skip => |reason| final = try diagnostic(a, f.*, .failed, "skipped", reason),
            .failed => |reason| final = try diagnostic(a, f.*, .failed, "hook_failed", reason),
        },
        .discovered => |response| {
            const result = response.result;
            f.discovery = null;
            const update = if (result == .found) @import("../context.zig").merge(a, th.system.instructions, system.instructions, result.found.instructions) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => null,
            } else null;
            if (update) |value| system.instructions = value.content;
            if (f.stage == .reading) {
                if (update == null) {
                    var diagnostics: std.ArrayList(msg.Diagnostic) = .empty;
                    try diagnostics.appendSlice(a, f.result.?.diagnostics);
                    try diagnostics.append(a, .{ .severity = .warn, .code = "discovery_failed", .message = "Could not load scoped instructions." });
                    f.result.?.diagnostics = diagnostics.items;
                }
                if (th.hooks.after_tool_call) f.stage = .after else final = f.result.?;
            } else if (update == null) {
                final = try diagnostic(a, f.*, .failed, "discovery_failed", "Not executed. Could not check scoped instructions.");
            } else if (update.?.unseen) |path| {
                final = try diagnostic(a, f.*, .failed, "instructions_changed", try std.fmt.allocPrint(a, "Not executed. Review new instructions in {s} before retrying.", .{path}));
            } else f.stage = .running;
        },
        .result => |r| {
            const result = owned(a, .{ .call_id = f.ticket.id, .name = f.name, .content = r.output, .status = r.status, .details = r.details, .diagnostics = r.diagnostics, .usage = r.usage }) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => try diagnostic(a, f.*, r.status, "invalid_output", "Invalid tool output."),
            };
            try notices.append(a, .{ .tool_end = .{ .ticket = f.ticket, .status = r.status } });
            const read = r.status == .completed and std.mem.eql(u8, f.name, "read");
            if (r.structured_output) |json| f.structured_output = tools.cloneJson(a, json) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => null,
            };
            if (cancel and th.hooks.after_tool_call) {
                final = try withheld(a, f, result, "hook_failed");
            } else if ((read or th.hooks.after_tool_call) and !cancel) {
                f.stage = if (read) .reading else .after;
                f.result = result;
                if (r.structured_output != null and f.structured_output == null) f.result = try diagnostic(a, f.*, r.status, "invalid_output", "Invalid structured tool output.");
            } else final = result;
        },
        .after => |reply| {
            var result = f.result.?;
            const patch = reply.patch orelse return try withheld(a, f, result, "hook_failed");
            if (patch.structured_output) |v| f.structured_output = tools.cloneJson(a, v) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => return try withheld(a, f, result, "invalid_output"),
            };
            if (patch.output) |data| result.content = data;
            if (patch.details) |data| result.details = data;
            if (patch.diagnostics) |data| result.diagnostics = data;
            final = owned(a, result) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => try withheld(a, f, result, "invalid_output"),
            };
        },
        .recover => {
            if (lost) {
                final = try diagnostic(a, f.*, .interrupted, "interrupted", "Execution target changed. The operation may have taken effect.");
            } else if (cancel or (f.stage == .running and (f.replay == .unsafe or f.ticket.attempt >= 5))) {
                final = try diagnostic(a, f.*, if (f.replay == .unsafe) .interrupted else if (cancel) .cancelled else .failed, if (f.replay == .unsafe) "interrupted" else if (cancel) "cancelled" else "restart_limit", if (f.replay == .unsafe) "Execution interrupted. The operation may have taken effect." else "Read stopped during recovery.");
            } else if (f.stage == .running) f.ticket = try f.ticket.retry();
        },
        .cancel => {
            if (f.stage == .running) {
                f.cancelling = true;
            } else if (f.result) |result| {
                final = if (th.hooks.after_tool_call) try withheld(a, f, result, "hook_failed") else result;
            } else final = try diagnostic(a, f.*, .cancelled, "cancelled", "Cancelled before dispatch.");
        },
    }

    if (final == null and action != .discovered and action != .cancel) try checkPath(f, seq);
    return final;
}
