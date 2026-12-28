//! Parent execute and its child calls share the ordinary tool transitions.
//! A ready cursor is pumped only after its delivery prefix has been confirmed.
const std = @import("std");
const ids = @import("../ids.zig");
const tools = @import("../tools.zig");
const msg = @import("../message.zig");
const cm = @import("../codemode.zig");
const dispatch = @import("dispatch.zig");
const Event = @import("../event.zig").Event;
const System = @import("../context.zig").System;
const Allocator = std.mem.Allocator;
const Frame = tools.Frame;
const Text = []const u8;
const Result = msg.ToolResultMessage;
const Update = struct { result: ?Result = null, store: ?Text = null, launch: []const Frame = &.{} };
const eql = std.mem.eql;

pub fn target(parent: Frame, ticket: ids.Ticket) ?Frame {
    const script = parent.script orelse return parent;
    for (script.slots) |slot| {
        const f = slot.frame;
        if (std.meta.eql(f.ticket, ticket) or (f.discovery != null and std.meta.eql(f.discovery.?, ticket))) return f;
    }
    return null;
}

fn rejected(a: Allocator, slot: cm.Slot, r: Result, code: Text, reason: Text) !cm.Delivery {
    return .{ .call = slot.call, .ticket = slot.frame.ticket, .status = r.status, .failure = try a.dupe(u8, code), .message = try a.dupe(u8, reason) };
}

fn deliver(th: anytype, a: Allocator, slot: cm.Slot, r: Result) !cm.Delivery {
    const f = slot.frame;
    const def = th.catalog.lookup(f.name, true) orelse return error.Corrupt;
    const structured = def.output_schema != null or th.catalog.find(f.name) != null;
    if (r.status == .interrupted or r.status == .cancelled or (r.status == .failed and (!structured or f.structured_output == null))) {
        if (r.diagnostics.len != 0) {
            const d = r.diagnostics[0];
            return rejected(a, slot, r, d.code orelse @tagName(r.status), d.message);
        }
        return rejected(a, slot, r, @tagName(r.status), "Tool did not complete.");
    }
    var result: cm.Delivery = .{ .call = slot.call, .ticket = f.ticket, .status = r.status };
    if (r.content.len == 1 and r.content[0] == .image) {
        result.image = r.content[0].image;
        return result;
    }
    if (structured) {
        const value = f.structured_output orelse return rejected(a, slot, r, "invalid_output", "Missing structured result. The operation may have completed.");
        result.value = try std.json.Stringify.valueAlloc(a, value, .{});
    } else {
        var text: std.ArrayList(u8) = .empty;
        for (r.content) |block| if (block == .text) {
            try text.appendSlice(a, block.text.text);
        };
        result.value = try std.json.Stringify.valueAlloc(a, text.items, .{});
    }
    if (result.value.?.len > 512 * 1024) return rejected(a, slot, r, "invalid_output", "Tool result exceeds the script limit.");
    return result;
}

fn finish(a: Allocator, parent: Frame, out: cm.Result) !Update {
    const script = parent.script.?;
    var content: std.ArrayList(msg.Content) = .empty;
    var remaining: usize = 50 * 1024;
    var lines: usize = 2000;
    for (out.content) |block| {
        if (block.image) |index| {
            for (script.deliveries) |d| {
                if (d.call.index == index and d.image != null) {
                    try content.append(a, .{ .image = d.image.? });
                    break;
                }
            } else return error.InvalidOutput;
        } else if (block.text) |text| {
            if (remaining == 0) continue;
            var end: usize = 0;
            while (end < @min(text.len, remaining)) : (end += 1) {
                if (text[end] == '\n') {
                    if (lines <= 1) break;
                    lines -= 1;
                }
            }
            if (end == text.len) {
                try content.append(a, .{ .text = .{ .text = try a.dupe(u8, text) } });
                remaining -= end;
            } else {
                const marker = " ...[output omitted]... ";
                var head = end -| marker.len;
                head /= 2;
                while (head > 0 and !std.unicode.utf8ValidateSlice(text[0..head])) head -= 1;
                var tail = text.len - head;
                if (end < remaining) tail = text.len;
                while (tail < text.len and !std.unicode.utf8ValidateSlice(text[tail..])) tail += 1;
                try content.append(a, .{ .text = .{ .text = try std.mem.concat(a, u8, &.{ text[0..head], marker, text[tail..] }) } });
                remaining = 0;
            }
        } else return error.InvalidOutput;
    }
    var r: Result = if (out.failure) |reason| try dispatch.diagnostic(a, parent, .failed, "script_failed", reason) else .{ .call_id = parent.ticket.id, .name = parent.name, .status = .completed, .content = &.{} };
    r.content = content.items;
    if (out.failure == null and out.store == null) return error.InvalidOutput;
    _ = try @import("../message/wire.zig").encodedSize(msg.Message{ .tool_result = r });
    return .{ .result = r, .store = if (out.failure == null) try a.dupe(u8, out.store.?) else null };
}

fn same(l: cm.Call, r: cm.Call) bool {
    return l.index == r.index and eql(u8, l.name, r.name) and eql(u8, l.args, r.args);
}

fn matchesReplay(th: anytype, parent: Frame) !bool {
    const script = parent.script.?;
    var scratch = std.heap.ArenaAllocator.init(th.gpa);
    defer scratch.deinit();
    const a = scratch.allocator();
    const input: cm.Input = .{ .code = parent.arguments.object.get("code").?.string, .now = script.now, .seed = script.seed, .directory = th.catalog.directory, .store = th.code_store };
    const out = cm.run(a, input, script.deliveries) catch |err| switch (err) {
        error.OutOfMemory => return err,
        else => return false,
    };
    for (script.slots) |slot| {
        for (out.calls) |call| {
            if (same(slot.call, call)) break;
        } else return false;
        if (!th.hooks.before_tool_call or slot.frame.stage == .before) {
            try @import("../message/wire.zig").checkJsonBounds(a, slot.call.args, 1024 * 1024, 16384);
            const original = try std.json.parseFromSliceLeaky(std.json.Value, a, slot.call.args, .{ .parse_numbers = false });
            const left = try std.json.Stringify.valueAlloc(a, original, .{});
            const right = try std.json.Stringify.valueAlloc(a, slot.frame.arguments, .{});
            if (!eql(u8, left, right)) return false;
        }
    }
    return true;
}

fn launch(th: anytype, a: Allocator, seq: *ids.IdSequence, parent: *Frame) !Update {
    const state = &parent.script.?;
    const input: cm.Input = .{ .code = parent.arguments.object.get("code").?.string, .now = state.now, .seed = state.seed, .directory = th.catalog.directory, .store = th.code_store };
    var scratch = std.heap.ArenaAllocator.init(th.gpa);
    defer scratch.deinit();
    const out = try cm.run(scratch.allocator(), input, state.deliveries);
    if (out.calls.len == 0) {
        if (state.slots.len != 0) return stopChildren(a, parent);
        return finish(a, parent.*, out);
    }
    var slots: std.ArrayList(cm.Slot) = .empty;
    var actions: std.ArrayList(Frame) = .empty;
    for (state.slots) |slot| {
        for (out.calls) |call| {
            if (same(call, slot.call)) break;
        } else return error.ReplayConflict;
        try slots.append(a, slot);
    }
    state.ready = false;
    outer: for (out.calls) |borrowed| {
        if (borrowed.index >= 128) return error.ReplayConflict;
        const call = borrowed;
        const def = th.catalog.lookup(call.name, true) orelse return error.ReplayConflict;
        const serial = def.execution_mode == .sequential;
        for (slots.items) |s| {
            if (same(s.call, call)) {
                if (serial) break :outer;
                continue :outer;
            }
        }
        if (slots.items.len >= 8 or (serial and slots.items.len != 0)) break;
        const owned: cm.Call = .{ .name = def.name, .index = call.index, .args = try a.dupe(u8, call.args) };
        try @import("../message/wire.zig").checkJsonBounds(a, owned.args, 1024 * 1024, 16384);
        const args = try std.json.parseFromSliceLeaky(std.json.Value, a, owned.args, .{ .parse_numbers = false });
        var f: Frame = .{ .ticket = .{ .id = try seq.take(ids.CallId) }, .name = owned.name, .arguments = args, .stage = if (th.hooks.before_tool_call) .before else .running, .replay = def.replay };
        if (f.arguments != .object or (f.stage == .running and !try dispatch.valid(a, f))) {
            const r = try dispatch.diagnostic(a, f, .failed, "invalid_arguments", "Invalid tool arguments.");
            const d = try deliver(th, a, .{ .call = owned, .frame = f }, r);
            state.deliveries = try std.mem.concat(a, cm.Delivery, &.{ state.deliveries, &.{d} });
            state.ready = true;
            break;
        }
        try dispatch.checkPath(&f, seq);
        try slots.append(a, .{ .call = owned, .frame = f });
        try actions.append(a, f);
        if (serial) break;
    }
    state.slots = slots.items;
    return .{ .launch = actions.items };
}

fn stopChildren(a: Allocator, parent: *Frame) !Update {
    const script = &parent.script.?;
    var pending: std.ArrayList(cm.Slot) = .empty;
    var actions: std.ArrayList(Frame) = .empty;
    for (script.slots) |slot| {
        if (slot.frame.stage != .running) continue;
        var f = slot.frame;
        f.cancelling = true;
        try pending.append(a, .{ .call = slot.call, .frame = f });
        try actions.append(a, f);
    }
    if (pending.items.len == 0) return .{ .result = try dispatch.diagnostic(a, parent.*, .failed, "script_failed", "Script stopped with pending tools.") };
    script.ready = false;
    script.stopping = true;
    script.slots = pending.items;
    return .{ .launch = actions.items };
}

pub fn advance(th: anytype, a: Allocator, seq: *ids.IdSequence, parent: *Frame, action: dispatch.Action, system: *System, notices: *std.ArrayList(Event)) !Update {
    if (action == .run_script) return launch(th, a, seq, parent) catch |err| switch (err) {
        error.OutOfMemory => return err,
        else => if (parent.script.?.slots.len != 0) try stopChildren(a, parent) else .{ .result = try dispatch.diagnostic(a, parent.*, .failed, "script_failed", @errorName(err)) },
    };
    const state = &parent.script.?;
    if (action == .recover and !action.recover) return .{ .result = try dispatch.diagnostic(a, parent.*, .interrupted, "binding_mismatch", "The original script bindings are unavailable.") };
    if (action == .recover and !parent.cancelling and !state.stopping and state.slots.len != 0 and !try matchesReplay(th, parent.*)) {
        return .{ .result = try dispatch.diagnostic(a, parent.*, .interrupted, "replay_conflict", "The pending calls do not match the confirmed script prefix.") };
    }
    const ticket: ?ids.Ticket = switch (action) {
        inline .before, .result, .after, .discovered => |r| r.ticket,
        .cancel, .recover => null,
        else => unreachable,
    };
    var slots: std.ArrayList(cm.Slot) = .empty;
    var launch_list: std.ArrayList(Frame) = .empty;
    var delivered: std.ArrayList(cm.Delivery) = .empty;
    try delivered.appendSlice(a, state.deliveries);
    if (action == .cancel) parent.cancelling = true;
    for (state.slots) |slot| {
        var f = slot.frame;
        if (ticket) |t| {
            if (!std.meta.eql(f.ticket, t) and !(f.discovery != null and std.meta.eql(f.discovery.?, t))) {
                try slots.append(a, slot);
                continue;
            }
        }
        const result = try dispatch.transition(th, a, seq, &f, action, system, notices);
        const updated: cm.Slot = .{ .call = slot.call, .frame = f };
        if (result) |r| {
            if (!parent.cancelling and !state.stopping) try delivered.append(a, try deliver(th, a, updated, r));
        } else {
            try slots.append(a, updated);
            try launch_list.append(a, f);
        }
    }
    if (parent.cancelling and slots.items.len == 0) return .{ .result = try dispatch.diagnostic(a, parent.*, .cancelled, "cancelled", "Script cancelled.") };
    if (state.stopping and slots.items.len == 0) return .{ .result = try dispatch.diagnostic(a, parent.*, .failed, "script_failed", "Script stopped with pending tools.") };
    state.ready = !state.stopping and !parent.cancelling and (state.ready or delivered.items.len > state.deliveries.len);
    state.slots = slots.items;
    state.deliveries = delivered.items;
    parent.instructions = system.instructions;
    return .{ .launch = launch_list.items };
}
