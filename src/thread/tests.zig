const std = @import("std");
const t = std.testing;
const kernel = @import("../thread.zig");
const ids = @import("../ids.zig");
const stream = @import("../model/stream.zig");
const Thread = kernel.Thread;
const Output = kernel.Output;
const Ticket = ids.Ticket;
const Allocator = std.mem.Allocator;

fn init(gpa: Allocator) !Thread {
    return Thread.init(gpa, .{
        .id = ids.ThreadId.init(0, 1),
        .model = .{ .provider = "example", .id = "test" },
    });
}

fn prompt(thread: *Thread, key: ?[]const u8, text: []const u8) ![]const Output {
    return thread.step(.{ .prompt = .{
        .request_id = key,
        .timestamp = 42,
        .content = &.{.{ .text = .{ .text = text } }},
    } });
}

fn send(thread: *Thread, ticket: Ticket, data: @FieldType(stream.ModelEvent, "data")) ![]const Output {
    return thread.step(.{ .model_event = .{ .ticket = ticket, .timestamp = 43, .data = data } });
}

fn answer(thread: *Thread, ticket: Ticket, text: []const u8) ![]const Output {
    return send(thread, ticket, .{ .finished = .{
        .content = &.{.{ .text = .{ .text = text } }},
        .usage = .{ .input = 2, .output = 1 },
    } });
}

test "receipts survive buffer reuse, conflicting input and later turns" {
    var th = try init(t.allocator);
    defer th.deinit();
    var key = "one".*;
    var text = "question".*;
    const outputs = try prompt(&th, &key, &text);
    const receipt = outputs[1].event.input_accepted;
    const ticket = outputs[4].effect.model.ticket;
    @memset(&key, 'x');
    @memset(&text, 'x');
    try t.expectEqualStrings("question", outputs[4].effect.model.items[0].user.content[0].text.text);
    try t.expectEqual(.invalid_input, (try prompt(&th, null, ""))[0].event.input_rejected.kind);
    try t.expectEqual(.request_conflict, (try prompt(&th, "one", "different"))[0].event.input_rejected.kind);
    try t.expectEqual(.running, th.status());
    const done = try answer(&th, ticket, "ok");
    try t.expectEqual(1, done[1].event.message_end.message.assistant.usage.?.output.?);
    const pos = th.position;
    const again = try prompt(&th, "one", "question");
    try t.expectEqual(1, again.len);
    try t.expectEqual(receipt, again[0].event.input_accepted);
    try t.expectEqual(pos, th.position);
    try t.expectEqual(.idle, th.status());
    const next = try prompt(&th, null, "question");
    try t.expect(receipt.turn != next[1].event.input_accepted.turn);
}

test "stream order follows indices, final snapshots only append the missing suffix" {
    var th = try init(t.allocator);
    defer th.deinit();
    const ticket = (try prompt(&th, null, "go"))[4].effect.model.ticket;
    const id = (try send(&th, ticket, .{ .began = .{ .index = 1, .part = .text } }))[0].event.message_start.id;
    try t.expectEqual(0, (try send(&th, ticket, .{ .began = .{ .index = 0, .part = .reasoning } })).len);
    var delta = "he".*;
    const update = (try send(&th, ticket, .{ .delta = .{ .index = 1, .part = .text, .text = &delta } }))[0].event.message_update;
    @memset(&delta, 'x');
    try t.expectEqualStrings("he", update.delta.text);
    const suffix = try send(&th, ticket, .{ .ended = .{ .index = 1, .part = .text, .snapshot = "hello" } });
    try t.expectEqualStrings("llo", suffix[0].event.message_update.delta.text);
    _ = try send(&th, ticket, .{ .ended = .{ .index = 0, .part = .reasoning, .snapshot = "summary" } });
    try t.expectEqual(2, th.history().len);
    const end = try send(&th, ticket, .{ .finished = .{} });
    try t.expectEqual(id, end[0].event.message_end.id);
    const blocks = end[0].event.message_end.message.assistant.content;
    try t.expectEqualStrings("summary", blocks[0].reasoning.text);
    try t.expectEqualStrings("hello", blocks[1].text.text);
    try t.expectEqual(0, (try answer(&th, ticket, "late")).len);
    try t.expectEqual(4, th.history().len);
}

test "steering after the last delta is injected once before the next model effect" {
    var th = try init(t.allocator);
    defer th.deinit();
    const first = try prompt(&th, "A", "first");
    const turn = first[2].event.turn_start;
    const ticket = first[4].effect.model.ticket;
    _ = try send(&th, ticket, .{ .began = .{ .index = 0, .part = .text } });
    _ = try send(&th, ticket, .{ .delta = .{ .index = 0, .part = .text, .text = "done" } });
    const offset = th.position.offset;
    const steering = try prompt(&th, "B", "second");
    try t.expectEqual(2, steering.len);
    try t.expectEqual(0, steering[0].event.committed.entries.len);
    try t.expectEqual(offset, th.position.offset);
    const receipt = steering[1].event.input_accepted;
    try t.expectEqual(turn, receipt.turn);
    try t.expectEqual(receipt, (try prompt(&th, "B", "second"))[0].event.input_accepted);
    try t.expectEqual(.request_conflict, (try prompt(&th, "B", "no"))[0].event.input_rejected.kind);
    _ = try prompt(&th, null, "third");
    _ = try send(&th, ticket, .{ .ended = .{ .index = 0, .part = .text } });
    const result = try answer(&th, ticket, "done");
    try t.expectEqual(5, result.len);
    try t.expectEqual(3, result[2].event.committed.entries.len);
    try t.expectEqual(receipt.entry, result[2].event.committed.entries[1].id);
    const next = result[4].effect.model;
    try t.expectEqual(result[3].event.step_start, next.ticket);
    try t.expectEqual(4, next.items.len);
    try t.expectEqualStrings("done", next.items[1].assistant.content[0].text.text);
    try t.expectEqualStrings("second", next.items[2].user.content[0].text.text);
    try t.expectEqualStrings("third", next.items[3].user.content[0].text.text);
    try t.expectEqual(turn, (try answer(&th, next.ticket, "ok"))[4].event.turn_end.turn);
    try t.expectEqual(1, (try prompt(&th, "B", "second")).len);
}

test "cancellation publishes intent before cancel and never carries unprocessed guidance forward" {
    var th = try init(t.allocator);
    defer th.deinit();
    const first = try prompt(&th, null, "first");
    const turn = first[2].event.turn_start;
    const ticket = first[4].effect.model.ticket;
    const cancel: kernel.Input = .{ .cancel = .{ .turn = turn, .timestamp = 99 } };
    const unprocessed = (try prompt(&th, "s", "steer"))[1].event.input_accepted;
    const end = try th.step(cancel);
    try t.expectEqual(5, end.len);
    try t.expectEqual(0, end[0].event.committed.entries.len);
    try t.expectEqual(ticket, end[1].effect.cancel);
    try t.expectEqual(.cancelled, end[2].event.step_end.status);
    try t.expectEqual(end[0].event.committed.position.revision + 1, end[3].event.committed.position.revision);
    try t.expectEqual(.cancelled, end[4].event.turn_end.status);
    try t.expectEqual(unprocessed.entry, end[4].event.turn_end.unprocessed[0]);
    try t.expectEqual(unprocessed, (try prompt(&th, "s", "steer"))[0].event.input_accepted);
    const next = (try prompt(&th, null, "new"))[4].effect.model;
    try t.expectEqual(2, next.items.len);
    try t.expectEqualStrings("new", next.items[1].user.content[0].text.text);
    try t.expectEqual(0, (try th.step(cancel)).len);
    try t.expectEqual(0, (try answer(&th, ticket, "late")).len);
    try t.expectEqual(0, (try answer(&th, try next.ticket.retry(), "stale attempt")).len);
    try t.expectEqual(.running, th.status());
    try t.expectEqual(.completed, (try answer(&th, next.ticket, "current"))[4].event.turn_end.status);
}

test "malformed streams and incomplete calls cannot produce an assistant entry" {
    for (0..6) |scenario| {
        var th = try init(t.allocator);
        defer th.deinit();
        const ticket = (try prompt(&th, null, "first"))[4].effect.model.ticket;
        const begin: stream.Begin = .{ .index = 0, .part = .text };
        _ = try send(&th, ticket, .{ .began = begin });
        _ = try send(&th, ticket, .{ .delta = .{ .index = 0, .part = .text, .text = "abc" } });
        const failure = switch (scenario) {
            0 => try send(&th, ticket, .{ .began = begin }),
            1 => try send(&th, ticket, .{ .ended = .{ .index = 0, .part = .text, .snapshot = "ax" } }),
            2 => try send(&th, ticket, .{ .finished = .{} }),
            3 => try send(&th, ticket, .{ .finished = .{ .status = .incomplete, .usage = .{ .input = 1 } } }),
            4 => try send(&th, ticket, .{ .began = .{ .index = std.math.maxInt(u32), .part = .text } }),
            else => try send(&th, ticket, .{ .delta = .{ .index = 0, .part = .reasoning, .text = "bad" } }),
        };
        for (failure) |o| try t.expect(o == .event);
        try t.expectEqual(.failed, failure[failure.len - 1].event.turn_end.status);
        const history = th.history();
        try t.expectEqual(.turn_end, std.meta.activeTag(history[history.len - 1].data));
        if (scenario == 3) try t.expectEqual(1, history[2].data.usage.usage.input.?);
        try t.expectEqual(if (scenario == 3) @as(usize, 4) else 3, history.len);
    }
}

fn drive(gpa: Allocator, cancel: bool) !void {
    var th = try init(gpa);
    defer th.deinit();
    const first = try prompt(&th, "id", "abc");
    const ticket = first[4].effect.model.ticket;
    const turn = first[2].event.turn_start;
    _ = try send(&th, ticket, .{ .began = .{ .index = 0, .part = .text } });
    _ = try send(&th, ticket, .{ .delta = .{ .index = 0, .part = .text, .text = "hello" } });
    _ = try send(&th, ticket, .{ .ended = .{ .index = 0, .part = .text } });
    _ = try prompt(&th, "steer", "continue");
    if (cancel) {
        _ = try th.step(.{ .cancel = .{ .turn = turn, .timestamp = 123 } });
    } else {
        const next = (try answer(&th, ticket, "hello"))[4].effect.model.ticket;
        _ = try answer(&th, next, "end");
    }
}

test "all allocations release on both normal and cancelled paths" {
    try t.checkAllAllocationFailures(t.allocator, drive, .{false});
    try t.checkAllAllocationFailures(t.allocator, drive, .{true});
}

test "a failed terminal allocation leaves the same input retryable" {
    var failing = t.FailingAllocator.init(t.allocator, .{});
    var th = try init(failing.allocator());
    defer th.deinit();
    const request = (try prompt(&th, null, "hello"))[4].effect.model;
    const receipt = (try prompt(&th, "more", "second"))[1].event.input_accepted;
    const pos = th.position;
    const id = th.sequence.next;
    failing.fail_index = failing.alloc_index;
    try t.expectError(error.OutOfMemory, answer(&th, request.ticket, "response"));
    try t.expectEqual(pos, th.position);
    try t.expectEqual(id, th.sequence.next);
    try t.expectEqual(2, th.history().len);
    try t.expectEqual(receipt.turn, th.currentTurn().?);
    failing.fail_index = std.math.maxInt(usize);
    const next = (try answer(&th, request.ticket, "response"))[5].effect.model;
    try t.expectEqual(receipt.entry, next.cutoff);
    try t.expectEqual(3, next.items.len);
    try t.expectEqualStrings("second", next.items[2].user.content[0].text.text);
}

test "oversized encoded input and unsupported calls do not escape the memory driver" {
    var th = try init(t.allocator);
    defer th.deinit();
    const bytes = try t.allocator.alloc(u8, 200000);
    defer t.allocator.free(bytes);
    @memset(bytes, 0);
    try t.expectEqual(.input_too_large, (try prompt(&th, null, bytes))[0].event.input_rejected.kind);
    try t.expectEqual(1, th.sequence.next);
    const ticket = (try prompt(&th, null, "hello"))[4].effect.model.ticket;
    const output = try send(&th, ticket, .{ .finished = .{ .content = &.{.{ .tool_call = .{
        .id = try ids.CallId.parse("5"),
        .name = "shell",
        .arguments = .{ .object = .empty },
    } }} } });
    try t.expectEqual(.failed, output[output.len - 1].event.turn_end.status);
    for (output) |item| try t.expect(item == .event);
    try t.expectEqual(3, th.history().len);
}

test "fuzz stream ordering and terminal delivery" {
    try t.fuzz({}, struct {
        fn check(_: void, smith: *t.Smith) !void {
            var th = try init(t.allocator);
            defer th.deinit();
            const ticket = (try prompt(&th, null, "go"))[4].effect.model.ticket;
            var buf: [64]u8 = undefined;
            for (buf[0..smith.slice(&buf)]) |op| {
                const index: u32 = op >> 2;
                _ = try send(&th, ticket, switch (op & 3) {
                    0 => .{ .began = .{ .index = index, .part = .text } },
                    1 => .{ .delta = .{ .index = index, .part = .text, .text = "a" } },
                    2 => .{ .ended = .{ .index = index, .part = .text } },
                    else => .{ .finished = .{} },
                });
            }
            _ = try send(&th, ticket, .{ .finished = .{} });
            try t.expectEqual(.idle, th.status());
            try t.expectEqual(2, th.position.revision);
        }
    }.check, .{});
}

test "backoff keeps one frozen request, charges attempts and does not consume steering" {
    var th = try init(t.allocator);
    defer th.deinit();
    const first = (try prompt(&th, null, "original"))[4].effect.model;
    const retry = try send(&th, first.ticket, .{ .finished = .{
        .failure = .{ .kind = .rate_limit, .message = "busy", .retry_after_ms = 10000 },
        .status = .failed,
        .usage = .{ .input = 5, .total = 5, .cost = .{ .source = .provider, .total = 0.01 } },
    } });
    try t.expectEqual(3, retry.len);
    try t.expect(retry[0].event.committed.entries[0].data == .usage);
    const timer = retry[2].effect.timer;
    try t.expectEqual(10043, timer.due_ms);
    try t.expectEqual(try first.ticket.retry(), timer.ticket);
    try t.expectEqual(0, (try answer(&th, first.ticket, "stale")).len);
    try t.expectEqual(0, (try answer(&th, timer.ticket, "early")).len);
    _ = try prompt(&th, null, "guidance");
    try t.expectEqual(0, (try th.step(.{ .wake = .{ .ticket = timer.ticket, .timestamp = 10042 } })).len);
    const wake: kernel.Input = .{ .wake = .{ .ticket = timer.ticket, .timestamp = 10043 } };
    const next = (try th.step(wake))[2].effect.model;
    try t.expectEqual(first.cutoff, next.cutoff);
    try t.expectEqual(1, next.items.len);
    try t.expectEqual(0, (try th.step(wake)).len);
    const out = try send(&th, next.ticket, .{ .finished = .{
        .content = &.{.{ .text = .{ .text = "reply" } }},
        .usage = .{ .input = 5, .output = 1, .total = 6, .cost = .{ .source = .estimated, .total = 0.02 } },
    } });
    try t.expectEqual(next.ticket, out[0].event.retry_end);
    const follow = out[out.len - 1].effect.model;
    try t.expectEqualStrings("guidance", follow.items[2].user.content[0].text.text);
    try t.expectEqual(11, th.usage.total.?);
    try t.expectEqual(0.01, th.usage.provider_usd.?);
    try t.expectEqual(0.02, th.usage.estimated_usd.?);
}

test "cancel stops a retry timer and a late wake cannot start another attempt" {
    var th = try init(t.allocator);
    defer th.deinit();
    const ticket = (try prompt(&th, null, "hello"))[4].effect.model.ticket;
    const timer = (try send(&th, ticket, .{ .finished = .{ .failure = .{ .kind = .network, .message = "lost" } } }))[2].effect.timer;
    const out = try th.step(.{ .cancel = .{ .turn = th.currentTurn().?, .timestamp = 60 } });
    try t.expectEqual(timer.ticket, out[1].effect.cancel);
    try t.expectEqual(.cancelled, out[out.len - 1].event.turn_end.status);
    try t.expectEqual(0, (try th.step(.{ .wake = .{ .ticket = timer.ticket, .timestamp = timer.due_ms } })).len);
}

test "a cancelled or invalid summary cannot move the window or execute tools" {
    var th = try init(t.allocator);
    defer th.deinit();
    const start = try prompt(&th, "first", "Original");
    const receipt = start[1].event.input_accepted;
    _ = try answer(&th, start[4].effect.model.ticket, "Reply");
    const compact: kernel.Input = .{ .compact = .{ .timestamp = 50, .keep_recent_tokens = 0 } };
    const cancelled = (try th.step(compact))[2].effect.model.ticket;
    try t.expectEqual(0, (try th.step(compact)).len);
    const stop = try th.step(.{ .cancel_compaction = .{ .id = cancelled.id, .timestamp = 51 } });
    try t.expectEqual(cancelled, stop[1].effect.cancel);
    try t.expectEqual(.cancelled, stop[2].event.compaction_end);
    try t.expectEqual(0, (try answer(&th, cancelled, "late")).len);
    const Content = @import("../message.zig").AssistantContent;
    for ([_]Content{
        .{ .text = .{ .text = " \t " } },
        .{ .reasoning = .{ .text = "not visible" } },
        .{ .tool_call = .{ .id = @fromBackingInt(7), .name = "write", .arguments = .null } },
    }) |part| {
        const ticket = (try th.step(compact))[2].effect.model.ticket;
        const end = try send(&th, ticket, .{ .finished = .{ .content = &.{part} } });
        try t.expectEqual(.failed, end[end.len - 1].event.compaction_end);
        try t.expectEqual(null, th.compaction);
        try t.expectEqual(2, th.context.items.len);
    }
    const ticket = (try th.step(compact))[2].effect.model.ticket;
    _ = try answer(&th, ticket, "No mandatory headings");
    try t.expectEqual(1, th.context.items.len);
    try t.expectEqual(receipt, (try prompt(&th, "first", "Original"))[0].event.input_accepted);
    try t.expectEqual(.request_conflict, (try prompt(&th, "first", "Other"))[0].event.input_rejected.kind);
    const next = try prompt(&th, null, "Next");
    try t.expectEqual(2, next[4].effect.model.items.len);
    try t.expectEqual(null, next[4].effect.model.measured_after);
}

fn compactAndFork(gpa: Allocator) !void {
    var parent = try init(gpa);
    defer parent.deinit();
    for ([_][]const u8{ "old", "new" }) |key| {
        const input = try prompt(&parent, key, key);
        _ = try answer(&parent, input[4].effect.model.ticket, "done");
    }
    const summary = try parent.step(.{ .compact = .{ .timestamp = 50, .keep_recent_tokens = 1 } });
    _ = try answer(&parent, summary[2].effect.model.ticket, "completed old");
    var child = try Thread.init(gpa, .{ .id = ids.ThreadId.init(0, 2), .model = parent.model });
    defer child.deinit();
    _ = try child.forkFrom(&parent, 52);
    try t.expectEqual(3, child.context.items.len);
}

test "allocation failure drops the unpublished window and all fork copies" {
    try t.checkAllAllocationFailures(t.allocator, compactAndFork, .{});
}
