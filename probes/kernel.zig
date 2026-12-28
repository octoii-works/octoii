//! Exercise only the API exposed to a downstream Zig package.
const std = @import("std");
const octoii = @import("octoii");

test "a host can pair a tool result with an assistant call after restoring nextId" {
    const gpa = std.testing.allocator;
    var ids: octoii.IdSequence = .{};
    _ = try ids.take(octoii.EntryId);
    const call = try ids.take(octoii.CallId);
    const assistant: octoii.Message = .{ .assistant = .{
        .model = try octoii.ModelRef.parse("router/vendor/model"),
        .content = &.{.{ .tool_call = .{
            .id = call,
            .name = "read",
            .arguments = .{ .object = .empty },
        } }},
        .stop_reason = .tool_calls,
    } };
    const bytes = try assistant.encode(gpa);
    defer gpa.free(bytes);
    const restored = try octoii.Message.decode(gpa, bytes);
    defer restored.deinit();

    var resumed: octoii.IdSequence = .{ .next = ids.next };
    const result: octoii.Message = .{ .tool_result = .{
        .call_id = restored.value.assistant.content[0].tool_call.id,
        .name = "read",
        .status = .completed,
        .content = &.{.{ .text = .{ .text = "Hello" } }},
    } };
    try std.testing.expectEqual(call, result.tool_result.call_id);
    try std.testing.expectEqual(3, @backingInt(try resumed.take(octoii.EntryId)));
    const response = try result.encode(gpa);
    defer gpa.free(response);
    try std.testing.expectEqualStrings(
        \\{"role":"tool_result","callId":"2","name":"read","status":"completed","content":[{"type":"text","text":"Hello"}]}
    , response);
}

test "a host drives two turns with no filesystem or store" {
    var thread = try octoii.Thread.init(std.testing.allocator, .{
        .id = octoii.ThreadId.init(123, 7),
        .model = try octoii.ModelRef.parse("example/model"),
        .instructions = "You are Octoii.",
    });
    defer thread.deinit();

    for ([_][]const u8{ "Hello", "Continue" }, [_][]const u8{ "Hi", "OK" }, 0..) |question, answer, i| {
        const result = try thread.step(.{ .prompt = .{
            .timestamp = 1798421292987 + @as(u64, i) * 100,
            .request_id = if (i == 0) "client-7" else null,
            .content = &.{.{ .text = .{ .text = question } }},
        } });
        try std.testing.expectEqual(5, result.len);
        try std.testing.expectEqual(if (i == 0) @as(usize, 2) else 1, result[0].event.committed.entries.len);
        const receipt = result[1].event.input_accepted;
        try std.testing.expectEqual(receipt.entry, receipt.turn);
        try std.testing.expectEqual(receipt.turn, result[2].event.turn_start);
        const ticket = result[3].event.step_start;
        const request = result[4].effect.model;
        try std.testing.expectEqual(ticket, request.ticket);
        try std.testing.expectEqualStrings("You are Octoii.", request.instructions);
        try std.testing.expectEqual(1 + 2 * i, request.items.len);
        try std.testing.expectEqualStrings(question, request.items[2 * i].user.content[0].text.text);
        if (i == 1) try std.testing.expectEqualStrings("Hi", request.items[1].assistant.content[0].text.text);

        const done = try thread.step(.{ .model_event = .{
            .ticket = ticket,
            .timestamp = 1798421293017 + @as(u64, i) * 100,
            .data = .{ .finished = .{ .content = &.{.{ .text = .{ .text = answer } }} } },
        } });
        try std.testing.expectEqual(5, done.len);
        try std.testing.expectEqual(done[0].event.message_start.id, done[1].event.message_end.id);
        try std.testing.expectEqual(ticket, done[2].event.step_end.ticket);
        try std.testing.expectEqual(2, done[3].event.committed.entries.len);
        if (i == 0) try std.testing.expectEqual(534, done[3].event.committed.position.offset);
        try std.testing.expectEqual(receipt.turn, done[4].event.turn_end.turn);
        try std.testing.expectEqual(.completed, done[4].event.turn_end.status);
        try std.testing.expectEqual(.idle, thread.status());
    }
    try std.testing.expectEqual(7, thread.history().len);
}
