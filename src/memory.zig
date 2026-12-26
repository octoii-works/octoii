//! Deterministic host for in-memory read and conditional edit operations.
const std = @import("std");
const core = @import("thread.zig");
const model = @import("model.zig");
pub const Workspace = @import("workspace.zig").Workspace;
const Allocator = std.mem.Allocator;

/// The returned text borrows the workspace until the next successful write.
pub fn execute(gpa: Allocator, ws: *Workspace, action: core.Action) error{OutOfMemory}!core.Result {
    const file = switch (action) {
        .read => |r| ws.read(r.path),
        .edit => |e| blk: {
            ws.edit(gpa, e.path, e.version, e.old, e.new) catch |err| switch (err) {
                error.OutOfMemory => return error.OutOfMemory,
                else => return .{ .outcome = .failed, .text = @errorName(err) },
            };
            break :blk ws.read(e.path);
        },
    } catch |err| return .{ .outcome = .failed, .text = @errorName(err) };
    return .{ .outcome = .ok, .text = file.text, .version = file.version };
}

const testing = std.testing;
const input: core.Input = .{ .id = @fromBackingInt(1), .text = "Fix the typo" };

/// Feed a fixed provider trace into one attempt. EOF without a terminal
/// event invalidates the whole attempt, including any complete tool arguments.
pub fn deliver(t: *core.Thread, now_ms: u64, ticket: core.Ticket, events: []const model.Event) ![]const core.Effect {
    var builder: model.Builder = .{};
    defer builder.deinit(t.gpa);
    for (events) |event| {
        const result = builder.push(t.gpa, event) catch |err| switch (err) {
            error.OutOfMemory => return error.OutOfMemory,
            else => return t.step(.{ .now_ms = now_ms, .data = .{ .interrupted = ticket } }),
        };
        if (result) |value| return t.step(.{ .now_ms = now_ms, .data = .{ .response = .{ .ticket = ticket, .value = value } } });
    }
    return t.step(.{ .now_ms = now_ms, .data = .{ .interrupted = ticket } });
}

const read: model.Event = .{ .call = .{ .name = "read", .arguments =
    \\{"path":"config"}
} };
const edit: model.Event = .{ .call = .{ .name = "edit", .arguments =
    \\{"path":"config","version":1,"old":"flase","new":"false"}
} };

fn roundTrip(gpa: Allocator) !void {
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "config", "enabled=flase");
    var t = core.Thread.init(gpa, @fromBackingInt(1));
    defer t.deinit();
    const first = (try t.send(1, input))[1].request_model.ticket;
    var effects = try deliver(&t, 2, first, &.{ read, .completed });
    for ([_][]const u8{ "enabled=flase", "enabled=false", "enabled=false" }, 0..) |expected, i| {
        const call = effects[0].invoke_tool;
        try testing.expectEqual(2 + 2 * i, @backingInt(call.ticket.operation));
        const value = try execute(gpa, &ws, call.action);
        try testing.expectEqual(.ok, value.outcome);
        effects = try t.step(.{ .now_ms = 2, .data = .{ .tool_result = .{ .ticket = call.ticket, .value = value } } });
        const req = effects[0].request_model;
        const result = req.messages[req.messages.len - 1].result;
        try testing.expectEqual(call.ticket.operation, result.id);
        try testing.expectEqualStrings(expected, result.value.text);
        effects = try deliver(&t, 2, req.ticket, switch (i) {
            0 => &.{ edit, .completed },
            1 => &.{ read, .completed },
            else => &.{ .{ .text = "Verified" }, .completed },
        });
    }
    try testing.expectEqualStrings("Verified", effects[0].finished.text);
    try testing.expectEqual(core.Status.idle, t.status());
    try testing.expectEqual(2, (try ws.read("config")).version);
    try testing.expectEqualStrings("enabled=flase", t.history.items[2].result.value.text);
}

test "read, edit, verify and finish deterministically" {
    try roundTrip(testing.allocator);
    try roundTrip(testing.allocator);
}

test "input deduplication and steering preserve tool pairs" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const first = (try t.send(1, input))[1].request_model.ticket;
    try testing.expectEqual(1, (try t.send(1, input)).len);
    try testing.expectError(error.InputConflict, t.send(1, .{ .id = input.id, .text = "different" }));
    const call = (try deliver(&t, 2, first, &.{ read, .completed }))[0].invoke_tool;
    _ = try t.send(2, .{ .id = @fromBackingInt(2), .text = "Stop after reading" });
    const result: core.Event = .{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = call.ticket, .value = .{ .outcome = .ok } } } };
    const messages = (try t.step(result))[0].request_model.messages;
    try testing.expectEqual(4, messages.len);
    try testing.expectEqual(call.ticket.operation, messages[2].result.id);
    try testing.expectEqualStrings("Stop after reading", messages[3].user.text);
    try testing.expectEqual(0, (try t.step(result)).len);
}

test "interruption and late events cannot dispatch edits" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const first = (try t.send(1, input))[1].request_model.ticket;
    const stopped = try deliver(&t, 2, first, &.{ edit, .interrupted });
    try testing.expectEqual(core.Outcome.failed, stopped[0].finished.outcome);
    const second = (try t.send(3, .{ .id = @fromBackingInt(2), .text = "new" }))[1].request_model.ticket;
    try testing.expectEqual(0, (try deliver(&t, 2, first, &.{ edit, .completed })).len);
    try testing.expectEqual(0, (try t.cancel(4, first.turn)).len);
    try testing.expectEqual(2, (try t.cancel(5, second.turn)).len);
    try testing.expectEqual(.idle, t.status());
}

test "cancelling an edit waits for its real outcome and skips the rest of the batch" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const first = (try t.send(1, input))[1].request_model.ticket;
    const call = (try deliver(&t, 2, first, &.{ edit, read, .completed }))[0].invoke_tool;
    try testing.expectEqual(call.ticket, (try t.cancel(3, first.turn))[0].cancel_operation);
    try testing.expectEqual(.waiting, t.status());
    try testing.expectEqual(0, (try t.cancel(4, first.turn)).len);
    const done = try t.step(.{ .now_ms = 5, .data = .{ .tool_result = .{ .ticket = call.ticket, .value = .{ .outcome = .ok } } } });
    try testing.expectEqual(.cancelled, done[0].finished.outcome);
    try testing.expectEqual(.ok, t.history.items[2].result.value.outcome);
    try testing.expectEqual(.cancelled, t.history.items[4].result.value.outcome);
}

test "an invalid batch never dispatches the preceding edit" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const first = (try t.send(0, input))[1].request_model.ticket;
    const bad: model.Event = .{ .call = .{ .name = "read", .arguments = "{}" } };
    const ended = try deliver(&t, 2, first, &.{ edit, bad, .completed });
    try testing.expectEqual(1, ended.len);
    try testing.expectEqual(.failed, ended[0].finished.outcome);
    try testing.expectEqual(1, t.history.items.len);
    try testing.expectEqual(.idle, t.status());
}

test "a stale workspace version cannot overwrite a concurrent change" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "config", "enabled=flase");
    try ws.put(gpa, "config", "enabled=true");
    var t = core.Thread.init(gpa, @fromBackingInt(1));
    defer t.deinit();
    const first = (try t.send(0, input))[1].request_model.ticket;
    const call = (try deliver(&t, 2, first, &.{ edit, .completed }))[0].invoke_tool;
    const result = try execute(gpa, &ws, call.action);
    try testing.expectEqual(.failed, result.outcome);
    try testing.expectEqualStrings("VersionConflict", result.text);
    try testing.expectEqualStrings("enabled=true", (try ws.read("config")).text);
}

test "read edit verify releases memory at every allocation failure" {
    try testing.checkAllAllocationFailures(testing.allocator, roundTrip, .{});
}

test "EOF without a terminal signal never releases a tool call" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const first = (try t.send(0, input))[1].request_model.ticket;
    const ended = try deliver(&t, 1, first, &.{edit});
    try testing.expectEqual(.failed, ended[0].finished.outcome);
    try testing.expectEqual(1, t.history.items.len);
}

test "fuzz fragmented edit arguments through stream and schema validation" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
            defer t.deinit();
            var bytes: [1024]u8 = undefined;
            const n = smith.slice(&bytes);
            const first = (try t.send(0, input))[1].request_model.ticket;
            const effects = try deliver(&t, 1, first, &.{
                .{ .call = .{ .name = "edit", .arguments = bytes[0 .. n / 2] } },
                .{ .arguments = bytes[n / 2 .. n] },
                .completed,
            });
            switch (effects[0]) {
                .invoke_tool => |call| try testing.expect(call.action == .edit),
                .finished => |f| try testing.expectEqual(.failed, f.outcome),
                else => return error.UnexpectedEffect,
            }
        }
    }.check, .{});
}
