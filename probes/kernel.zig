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

// A single-threaded host for the public storage protocol, including WASI.
const FixtureStore = struct {
    state: []const u8 = "",
    segment: []const u8 = "",
    position: ?octoii.Position = null,
    owner: std.mem.Allocator,

    pub fn commit(self: *@This(), _: std.mem.Allocator, candidate: octoii.Commit) !octoii.CommitReceipt {
        if (!std.meta.eql(candidate.expected, self.position) or candidate.position.segment != 1) return error.Conflict;
        const next = try self.owner.dupe(u8, candidate.state);
        self.segment = try std.mem.concat(self.owner, u8, &.{ self.segment, candidate.history });
        self.state = next;
        self.position = candidate.position;
        return candidate.receipt();
    }

    pub fn load(self: *@This(), arena: std.mem.Allocator, request: octoii.Load) !octoii.Loaded {
        if (request.verify) |c| {
            if (!std.mem.eql(u8, self.state, c.state) or !std.mem.eql(u8, self.segment[@intCast(c.start())..], c.history)) return error.Conflict;
            return .{ .ticket = request.ticket, .result = .{ .verified = c.receipt() } };
        }
        return .{ .ticket = request.ticket, .result = .{ .snapshot = .{
            .state = self.state,
            .segments = try arena.dupe([]const u8, &.{self.segment}),
        } } };
    }
};

test "embedded Store verifies a lost terminal receipt and restores without replaying events" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fixture: FixtureStore = .{ .owner = a };
    const store = octoii.Store.init(&fixture);
    const options: octoii.ThreadOptions = .{
        .id = octoii.ThreadId.init(55, 12),
        .model = try octoii.ModelRef.parse("example/model"),
        .durable = true,
    };
    const input: octoii.Input = .{ .prompt = .{
        .timestamp = 10,
        .request_id = "persistent-id",
        .content = &.{.{ .text = .{ .text = "hello" } }},
    } };
    var receipt: octoii.Receipt = undefined;
    {
        var th = try octoii.Thread.init(t.allocator, options);
        defer th.deinit();
        const start = (try th.step(input))[0].effect.commit;
        const result = try th.step(.{ .committed = try store.commit(a, start) });
        receipt = result[1].event.input_accepted;
        const last = (try th.step(.{ .model_event = .{
            .ticket = result[4].effect.model.ticket,
            .timestamp = 11,
            .data = .{ .finished = .{ .content = &.{.{ .text = .{ .text = "ok" } }} } },
        } }))[0].effect.commit;
        _ = try store.commit(a, last);
        const verify = (try th.step(.{ .commit_failed = .{ .ticket = last.ticket, .kind = .unknown } }))[0].effect.load;
        const confirmed = try th.step(.{ .loaded = try store.load(a, verify) });
        try t.expectEqual(.completed, confirmed[4].event.turn_end.status);
    }
    var th = try octoii.Thread.init(t.allocator, options);
    defer th.deinit();
    const request = (try th.restore(30))[0].effect.load;
    try t.expectEqual(0, (try th.step(.{ .loaded = try store.load(a, request) })).len);
    _ = arena.reset(.free_all);
    const duplicate = try th.step(input);
    try t.expectEqual(1, duplicate.len);
    try t.expectEqual(receipt, duplicate[0].event.input_accepted);
    try t.expectEqualStrings("ok", th.history()[2].data.message.assistant.content[0].text.text);
}
