//! Top-level read-only calls share a bounded window. Host arrivals are
//! independent, but only a fully paired batch enters the conversation.
const std = @import("std");
const tools = @import("../tools.zig");
const ids = @import("../ids.zig");
const msg = @import("../message.zig");
const dispatch = @import("dispatch.zig");
const Event = @import("../event.zig").Event;
const Reads = tools.Reads;
const A = std.mem.Allocator;

pub fn eligible(catalog: tools.Catalog, blocks: []const msg.AssistantContent) bool {
    var count: usize = 0;
    for (blocks) |block| if (block == .tool_call) {
        const def = catalog.lookup(block.tool_call.name, false) orelse return false;
        if (def.execution_mode != .parallel or def.replay != .safe) return false;
        count += 1;
    };
    return count > 1;
}

pub const Update = struct {
    batch: Reads,
    launch: []const tools.Frame,
    revoke: []const ids.Ticket,
};

pub fn advance(th: anytype, a: A, seq: *ids.IdSequence, blocks: []const msg.AssistantContent, action: dispatch.Action, system: *@import("../context.zig").System, notices: *std.ArrayList(Event)) !Update {
    const previous = th.phase.active.reads;
    const cancelling = action == .cancel or (previous != null and previous.?.cancelling);
    const lost = action == .recover and !action.recover;
    const ticket: ?ids.Ticket = switch (action) {
        inline .before, .result, .discovered, .after => |r| r.ticket,
        .cancel, .recover, .start, .restrict => null,
        .run_script, .rebind => unreachable,
    };
    var slots: std.ArrayList(Reads.Slot) = .empty;
    var launch: std.ArrayList(tools.Frame) = .empty;
    var revoke: std.ArrayList(ids.Ticket) = .empty;
    var live: usize = 0;
    if (previous) |batch| {
        system.instructions = batch.instructions;
        try slots.appendSlice(a, batch.slots);
        for (slots.items) |*slot| {
            if (slot.* == .done) continue;
            var f = slot.open;
            if (action == .restrict and !dispatch.withdrawn(th.settings.config, f, false)) {
                live += 1;
                continue;
            }
            if (ticket) |t| {
                if (!std.meta.eql(f.discovery orelse f.ticket, t)) {
                    live += 1;
                    continue;
                }
            }
            if (action == .cancel and f.stage != .running) try revoke.append(a, f.discovery orelse f.ticket);
            // Only an after hook needs the second, structured projection
            // of a top-level result. Keep the message content once.
            var input = action;
            if (input == .result and !th.settings.hooks.after_tool_call) input.result.structured_output = null;
            if (try dispatch.transition(th, a, seq, &f, input, system, notices)) |r| {
                slot.* = .{ .done = r };
            } else {
                slot.* = .{ .open = f };
                try launch.append(a, f);
                live += 1;
            }
        }
    }

    // Undispatched calls need no duplicate state. Recover their arguments
    // from the assistant declaration when a slot becomes available.
    const admitted = slots.items.len;
    var index: usize = 0;
    for (blocks) |block| {
        if (block != .tool_call) continue;
        index += 1;
        if (index <= admitted) continue;
        if (!cancelling and !lost and live == Reads.limit) break;
        const call = block.tool_call;
        const f: tools.Frame = .{
            .ticket = .{ .id = call.id },
            .name = call.name,
            .arguments = call.arguments,
            .stage = if (th.settings.hooks.before_tool_call) .before else .running,
            .replay = .safe,
        };
        const invalid = if (cancelling)
            try dispatch.diagnostic(a, f, .cancelled, "cancelled", "Cancelled before dispatch.")
        else if (lost)
            try dispatch.diagnostic(a, f, .failed, "binding_mismatch", "Original tool binding is unavailable.")
        else if (th.settings.config.disabled(f.name))
            try dispatch.diagnostic(a, f, .failed, "unavailable", "Tool disabled before dispatch.")
        else if (f.arguments != .object or (f.stage == .running and !try dispatch.valid(a, f)))
            try dispatch.diagnostic(a, f, .failed, "invalid_arguments", "Invalid tool arguments.")
        else
            null;
        if (invalid) |r| {
            try slots.append(a, .{ .done = r });
        } else {
            try slots.append(a, .{ .open = f });
            try launch.append(a, f);
            live += 1;
        }
    }
    return .{
        .batch = .{ .slots = slots.items, .instructions = system.instructions, .cancelling = cancelling },
        .launch = launch.items,
        .revoke = revoke.items,
    };
}
