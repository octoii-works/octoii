//! Parent execute and its child calls share the ordinary tool transitions.
//! A ready cursor is pumped only after its delivery prefix has been confirmed.
const std = @import("std");
const ids = @import("../ids.zig");
const tools = @import("../tools.zig");
const msg = @import("../message.zig");
const compatible = @import("../codemode/catalog.zig").compatible;
const cm = @import("../codemode.zig");
const dispatch = @import("dispatch.zig");
const Event = @import("../event.zig").Event;
const System = @import("../context.zig").System;
const Allocator = std.mem.Allocator;
const Frame = tools.Frame;
const Text = []const u8;
const Result = msg.ToolResultMessage;
const Update = struct { attachments: []const @import("../storage.zig").Attachment = &.{}, result: ?Result = null, store: ?Text = null, launch: []const Frame = &.{} };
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

fn deliver(a: Allocator, slot: cm.Slot, r: Result) !cm.Delivery {
    const f = slot.frame;
    const structured = slot.structured;
    if (r.diagnostics.len != 0) {
        const d = r.diagnostics[0];
        if (d.code) |code| if (eql(u8, code, "hook_failed") or eql(u8, code, "invalid_output"))
            return rejected(a, slot, r, code, d.message);
    }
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

fn finish(th: anytype, a: Allocator, parent: Frame, out: cm.Result) !Update {
    const projection = try @import("../codemode/output.zig").project(th, a, parent.script.?, out);
    var r: Result = if (projection.failure) |reason| try dispatch.diagnostic(a, parent, .failed, "script_failed", reason) else .{ .call_id = parent.ticket.id, .name = parent.name, .status = .completed, .content = &.{} };
    r.content = projection.content;
    r.details = projection.details;
    if (projection.failure == null and out.store == null) return error.InvalidOutput;
    _ = try @import("../message/wire.zig").encodedSize(msg.Message{ .tool_result = r });
    return .{ .attachments = projection.attachments, .result = r, .store = if (projection.failure == null) try a.dupe(u8, out.store.?) else null };
}

fn same(l: cm.Call, r: cm.Call) bool {
    return l.index == r.index and eql(u8, l.name, r.name) and eql(u8, l.args, r.args);
}

fn matchesReplay(th: anytype, parent: Frame) !bool {
    const script = parent.script.?;
    var scratch = std.heap.ArenaAllocator.init(th.gpa);
    defer scratch.deinit();
    const a = scratch.allocator();
    const input: cm.Input = .{ .code = parent.arguments.object.get("code").?.string, .now = script.now, .seed = script.seed, .directory = script.directory.?, .store = th.store.code_store };
    const out = th.runtime.vm.advance(th.gpa, a, parent.ticket.id, input, script.deliveries) catch |err| switch (err) {
        error.OutOfMemory => return err,
        else => return false,
    };
    for (script.slots) |slot| {
        for (out.calls) |call| {
            if (same(slot.call, call)) break;
        } else return false;
        if (!th.settings.hooks.before_tool_call or slot.frame.stage == .before or slot.frame.stage == .binding_before) {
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
    const input: cm.Input = .{ .code = parent.arguments.object.get("code").?.string, .now = state.now, .seed = state.seed, .directory = state.directory.?, .store = th.store.code_store };
    var scratch = std.heap.ArenaAllocator.init(th.gpa);
    defer scratch.deinit();
    const out = try th.runtime.vm.advance(th.gpa, scratch.allocator(), parent.ticket.id, input, state.deliveries);
    if (out.calls.len == 0) {
        if (state.slots.len != 0) return stopChildren(a, parent);
        return finish(th, a, parent.*, out);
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

        for (slots.items) |s| {
            if (same(s.call, call)) {
                if (s.serial) break :outer;
                continue :outer;
            }
        }
        if (slots.items.len >= 8) break;
        const permitted = th.available().code_prompt != null and try compatible(th.gpa, th.available(), state.directory.?, call.name);
        const def = if (permitted) th.available().lookup(call.name, true) else null;
        const serial = if (def) |d| d.execution_mode == .sequential else true;
        if (serial and slots.items.len != 0) break;
        const owned: cm.Call = .{ .name = try a.dupe(u8, call.name), .index = call.index, .args = try a.dupe(u8, call.args) };
        try @import("../message/wire.zig").checkJsonBounds(a, owned.args, 1024 * 1024, 16384);
        const args = try std.json.parseFromSliceLeaky(std.json.Value, a, owned.args, .{ .parse_numbers = false });
        var f: Frame = .{ .ticket = .{ .id = try seq.take(ids.CallId) }, .name = owned.name, .arguments = args, .stage = if (th.settings.hooks.before_tool_call) .before else .running, .replay = if (def) |d| d.replay else .unsafe };
        const structured = if (def) |d| d.output_schema != null or th.available().find(d.name) != null else false;
        if (!permitted and f.arguments == .object and th.isOffline(f.name) and
            try @import("../codemode/catalog.zig").declared(th.gpa, state.directory.?, f.name))
        {
            f.stage = if (th.settings.hooks.before_tool_call) .binding_before else .binding;
            try slots.append(a, .{ .call = owned, .frame = f, .serial = true, .structured = false });
            try actions.append(a, f);
            break;
        }
        if (!permitted or f.arguments != .object or (f.stage == .running and !try dispatch.valid(a, f))) {
            const r = if (permitted) try dispatch.diagnostic(a, f, .failed, "invalid_arguments", "Invalid tool arguments.") else try dispatch.diagnostic(a, f, .failed, "unavailable", "Tool removed or changed.");
            const d = try deliver(a, .{ .call = owned, .frame = f, .serial = serial, .structured = structured }, r);
            state.deliveries = try std.mem.concat(a, cm.Delivery, &.{ state.deliveries, &.{d} });
            state.ready = true;
            break;
        }
        try dispatch.checkPath(&f, seq);
        try slots.append(a, .{ .call = owned, .frame = f, .serial = serial, .structured = structured });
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
        try pending.append(a, .{ .call = slot.call, .frame = f, .serial = slot.serial, .structured = slot.structured });
        try actions.append(a, f);
    }
    if (pending.items.len == 0) return .{ .result = try dispatch.diagnostic(a, parent.*, .failed, "script_failed", "Script stopped with pending tools.") };
    script.ready = false;
    script.stopping = true;
    script.slots = pending.items;
    return .{ .launch = actions.items };
}

pub fn advance(th: anytype, a: Allocator, seq: *ids.IdSequence, parent: *Frame, action: dispatch.Action, timestamp: u64, system: *System, notices: *std.ArrayList(Event)) !Update {
    if (action == .run_script) return launch(th, a, seq, parent) catch |err| switch (err) {
        error.OutOfMemory => return err,
        else => if (parent.script.?.slots.len != 0) try stopChildren(a, parent) else .{ .result = try dispatch.diagnostic(a, parent.*, .failed, "script_failed", @errorName(err)) },
    };
    const state = &parent.script.?;
    if (action == .recover and !action.recover) return .{ .result = try dispatch.diagnostic(a, parent.*, .interrupted, "binding_mismatch", "The original script bindings are unavailable.") };
    // Cancellation stops the VM. Only the parent result can report an
    // unresolved child effect once the execution log is retired.
    if (action == .recover and parent.cancelling) {
        for (state.slots) |slot| {
            if (slot.frame.stage == .running and slot.frame.replay == .unsafe)
                return .{ .result = try dispatch.diagnostic(a, parent.*, .interrupted, "interrupted", "Script interrupted. A tool may have taken effect.") };
        }
        return .{ .result = try dispatch.diagnostic(a, parent.*, .cancelled, "cancelled", "Script cancelled.") };
    }
    if (action == .recover and !state.stopping and state.slots.len != 0 and !try matchesReplay(th, parent.*)) {
        return .{ .result = try dispatch.diagnostic(a, parent.*, .interrupted, "replay_conflict", "The pending calls do not match the confirmed script prefix.") };
    }
    const ticket: ?ids.Ticket = switch (action) {
        inline .before, .result, .after, .discovered => |r| r.ticket,
        .rebind => |t| t,
        .cancel, .recover, .restrict => null,
        else => unreachable,
    };
    var slots: std.ArrayList(cm.Slot) = .empty;
    var launch_list: std.ArrayList(Frame) = .empty;
    var delivered: std.ArrayList(cm.Delivery) = .empty;
    try delivered.appendSlice(a, state.deliveries);
    if (action == .cancel) parent.cancelling = true;
    for (state.slots) |slot| {
        var f = slot.frame;
        if (action == .restrict and !dispatch.withdrawn(th.settings.config, f, true)) {
            try slots.append(a, slot);
            continue;
        }
        if (ticket) |t| {
            if (!std.meta.eql(f.ticket, t) and !(f.discovery != null and std.meta.eql(f.discovery.?, t))) {
                try slots.append(a, slot);
                continue;
            }
        }
        const waiting = f.waitingBinding();
        const offline = (waiting or f.stage == .before) and th.isOffline(f.name);
        if (offline and (action == .recover or action == .rebind)) {
            if (f.stage == .before) f.stage = .binding_before;
            var held = slot;
            held.frame = f;
            try slots.append(a, held);
            try launch_list.append(a, f);
            continue;
        }
        if (waiting and (action == .recover or action == .rebind) and th.available().code_prompt != null and
            try compatible(th.gpa, th.available(), state.directory.?, f.name))
        {
            const def = th.available().lookup(f.name, true).?;
            f.stage = if (f.stage == .binding_before) .before else .running;
            f.replay = def.replay;
            try slots.append(a, .{ .call = slot.call, .frame = f, .serial = def.execution_mode == .sequential, .structured = def.output_schema != null });
            try launch_list.append(a, f);
            continue;
        }
        const recheck = waiting or (action == .before and !offline) or f.stage == .checking or (action == .recover and (f.stage == .before or f.stage == .running));
        const result = if (action != .cancel and recheck and (th.available().code_prompt == null or !try compatible(th.gpa, th.available(), state.directory.?, f.name)))
            try dispatch.diagnostic(a, f, if (f.stage == .running) .interrupted else .failed, if (f.stage == .running) "interrupted" else "unavailable", "Tool removed or changed.")
        else
            try dispatch.transition(th, a, seq, &f, action, system, notices);
        // A hook can finish after disconnection. Commit its final arguments
        // without publishing a tool intent or repeating the hook on resume.
        if (offline and action == .before and result == null and f.stage == .running) f.stage = .binding;
        const updated: cm.Slot = .{ .call = slot.call, .frame = f, .serial = slot.serial, .structured = slot.structured };
        if (result) |r| {
            if (!parent.cancelling and !state.stopping) {
                var delivery = try deliver(a, updated, r);
                if (eql(u8, r.name, "shell") and try @import("../storage/outputs.zig").managed(r) != null) {
                    var saved = r;
                    try @import("../storage/outputs.zig").stamp(a, &saved, timestamp, th.settings.output_retention_days);
                    delivery.shell_output = saved.details;
                }
                try delivered.append(a, delivery);
            }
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
