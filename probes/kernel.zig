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
