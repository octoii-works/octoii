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
    const pos = th.store.position;
    const again = try prompt(&th, "one", "question");
    try t.expectEqual(1, again.len);
    try t.expectEqual(receipt, again[0].event.input_accepted);
    try t.expectEqual(pos, th.store.position);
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
    const offset = th.store.position.offset;
    const steering = try prompt(&th, "B", "second");
    try t.expectEqual(2, steering.len);
    try t.expectEqual(0, steering[0].event.committed.entries.len);
    try t.expectEqual(offset, th.store.position.offset);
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
        try t.expectEqual(4, history.len);
        try t.expectEqual(.failed, history[2].data.usage.status);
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
    const pos = th.store.position;
    const id = th.store.sequence.next;
    failing.fail_index = failing.alloc_index;
    try t.expectError(error.OutOfMemory, answer(&th, request.ticket, "response"));
    try t.expectEqual(pos, th.store.position);
    try t.expectEqual(id, th.store.sequence.next);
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
    try t.expectEqual(1, th.store.sequence.next);
    const ticket = (try prompt(&th, null, "hello"))[4].effect.model.ticket;
    const output = try send(&th, ticket, .{ .finished = .{ .content = &.{.{ .tool_call = .{
        .id = try ids.CallId.parse("5"),
        .name = "shell",
        .arguments = .{ .object = .empty },
    } }} } });
    try t.expectEqual(.failed, output[output.len - 1].event.turn_end.status);
    for (output) |item| try t.expect(item == .event);
    try t.expectEqual(4, th.history().len);
    try t.expectEqual(.failed, th.history()[2].data.usage.status);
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
            try t.expectEqual(2, th.store.position.revision);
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
    try t.expectEqual(11, th.store.usage.total.?);
    try t.expectEqual(0.01, th.store.usage.provider_usd.?);
    try t.expectEqual(0.02, th.store.usage.estimated_usd.?);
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
        try t.expectEqual(null, th.store.compaction);
        try t.expectEqual(2, th.store.context.items.len);
    }
    const ticket = (try th.step(compact))[2].effect.model.ticket;
    _ = try answer(&th, ticket, "No mandatory headings");
    try t.expectEqual(1, th.store.context.items.len);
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
    var child = try Thread.init(gpa, .{ .id = ids.ThreadId.init(0, 2), .model = parent.settings.model });
    defer child.deinit();
    _ = try child.forkFrom(&parent, 52);
    try t.expectEqual(3, child.store.context.items.len);
}

test "allocation failure drops the unpublished window and all fork copies" {
    try t.checkAllAllocationFailures(t.allocator, compactAndFork, .{});
}

test "standalone summary freezes its prefix and accepts the next turn and guidance exactly once" {
    for (0..4) |choice| {
        var th = try init(t.allocator);
        defer th.deinit();
        const first = (try prompt(&th, "initial", "original"))[4].effect.model.ticket;
        _ = try answer(&th, first, "done");
        const summary = (try th.step(.{ .compact = .{ .timestamp = 44, .keep_recent_tokens = 0 } }))[2].effect.model;
        try t.expectEqual(2, summary.items.len);
        const task = try prompt(&th, "alpha", "A");
        try t.expectEqual(3, task.len);
        const turn = task[2].event.turn_start;
        try t.expectEqual(turn, th.currentTurn().?);
        const guidance = (try prompt(&th, "beta", "B"))[1].event.input_accepted;
        try t.expectEqual(turn, guidance.turn);
        try t.expectEqual(guidance, (try prompt(&th, "beta", "B"))[0].event.input_accepted);
        try t.expectEqual(.request_conflict, (try prompt(&th, "alpha", "different"))[0].event.input_rejected.kind);
        const outputs = switch (choice) {
            0 => try answer(&th, summary.ticket, "previous task"),
            1 => try answer(&th, summary.ticket, " "),
            2 => try th.step(.{ .cancel_compaction = .{ .id = summary.ticket.id, .timestamp = 50 } }),
            else => try th.step(.{ .cancel = .{ .turn = turn, .timestamp = 50 } }),
        };
        for (outputs) |out| if (out == .event) try t.expect(out.event != .input_accepted and out.event != .turn_start);
        if (choice == 3) {
            const terminal = outputs[outputs.len - 1].event.turn_end;
            try t.expectEqual(.cancelled, terminal.status);
            try t.expectEqual(guidance.entry, terminal.unprocessed[0]);
            try t.expectEqual(.idle, th.status());
            try t.expectEqual(3, th.store.context.items.len);
        } else {
            const req = outputs[outputs.len - 1].effect.model;
            try t.expectEqual(.conversation, req.purpose);
            try t.expectEqual(if (choice == 0) @as(usize, 3) else 4, req.items.len);
            try t.expectEqualStrings("A", req.items[req.items.len - 2].user.content[0].text.text);
            try t.expectEqualStrings("B", req.items[req.items.len - 1].user.content[0].text.text);
            try t.expectEqual(0, th.store.steering.items.len);
            try t.expectEqual(turn, th.currentTurn().?);
            _ = try answer(&th, req.ticket, "completed");
        }
        try t.expectEqual(0, (try answer(&th, summary.ticket, "late")).len);
        try t.expectEqual(guidance, (try prompt(&th, "beta", "B"))[0].event.input_accepted);
    }
}

test "manual compaction is coalesced and runs before steering enters the next conversation" {
    var th = try init(t.allocator);
    defer th.deinit();
    const first = (try prompt(&th, null, "task"))[4].effect.model.ticket;
    const turn = th.currentTurn().?;
    _ = try prompt(&th, null, "one");
    const manual: kernel.Input = .{ .compact = .{ .timestamp = 43, .keep_recent_tokens = 0 } };
    try t.expectEqual(1, (try th.step(manual)).len);
    try t.expectEqual(0, (try th.step(manual)).len);
    _ = try prompt(&th, null, "two");
    const start = try answer(&th, first, "first reply");
    const summary = start[start.len - 1].effect.model;
    try t.expectEqual(.summary, summary.purpose);
    try t.expectEqual(2, summary.items.len);
    try t.expectEqual(2, th.store.steering.items.len);
    try t.expectEqual(0, (try th.step(.{ .cancel_compaction = .{ .id = summary.ticket.id, .timestamp = 45 } })).len);
    _ = try prompt(&th, null, "three");
    const out = try answer(&th, summary.ticket, "earlier steps");
    const next = out[out.len - 1].effect.model;
    try t.expectEqual(turn, th.currentTurn().?);
    try t.expectEqual(4, next.items.len);
    for ([_][]const u8{ "one", "two", "three" }, next.items[1..]) |text, m| try t.expectEqualStrings(text, m.user.content[0].text.text);
    const end = try answer(&th, next.ticket, "done");
    try t.expectEqual(.completed, end[end.len - 1].event.turn_end.status);
}

test "automatic scheduling uses the compatible measured request and protects the unanswered task" {
    var th = try Thread.init(t.allocator, .{ .id = ids.ThreadId.init(1, 1), .model = try @import("../model.zig").ModelRef.parse("example/test"), .context_window = 32000 });
    defer th.deinit();
    const ticket = (try prompt(&th, null, "old"))[4].effect.model.ticket;
    _ = try send(&th, ticket, .{ .finished = .{ .content = &.{.{ .text = .{ .text = "old answer" } }}, .usage = .{ .input = 23000, .cache_write = 0, .cache_read = 500, .output = 500 } } });
    const begin = try prompt(&th, null, "new");
    const summary = begin[begin.len - 1].effect.model;
    try t.expectEqual(.summary, summary.purpose);
    try t.expectEqual(2, summary.items.len);
    try t.expectEqualStrings("old answer", summary.items[1].assistant.content[0].text.text);
    const resumed = try answer(&th, summary.ticket, "handoff");
    const req = resumed[resumed.len - 1].effect.model;
    try t.expectEqual(2, req.items.len);
    try t.expectEqualStrings("new", req.items[1].user.content[0].text.text);
}

test "hard budget rejects an oversized required prompt and never starts a request" {
    var th = try Thread.init(t.allocator, .{ .id = ids.ThreadId.init(1, 2), .model = try @import("../model.zig").ModelRef.parse("example/test"), .context_window = 128, .model_options = .{ .max_output_tokens = 100 } });
    defer th.deinit();
    const out = try prompt(&th, null, &@as([1024]u8, @splat('x')));
    try t.expectEqual(1, out.len);
    try t.expectEqual(.input_too_large, out[0].event.input_rejected.kind);
    try t.expectEqual(0, th.history().len);
}

test "chunk candidates remain private and cancellation uses the original call ID" {
    for (0..3) |mode| {
        var th = try init(t.allocator);
        defer th.deinit();
        const body: [1100]u8 = @splat('x');
        for (0..3) |_| {
            const req = (try prompt(&th, null, &body))[4].effect.model;
            _ = try answer(&th, req.ticket, "done");
        }
        th.settings.limits.context_window = 900;
        const first = (try th.step(.{ .compact = .{ .timestamp = 50, .keep_recent_tokens = 0 } }))[2].effect.model;
        try t.expectEqual(2, first.items.len);
        const next = try answer(&th, first.ticket, "candidate 1");
        const second = next[1].effect.model;
        try t.expectEqual(3, second.items.len);
        try t.expectEqualStrings("<summary>\ncandidate 1\n</summary>", second.items[0].user.content[0].text.text);
        try t.expectEqual(null, th.store.compaction);
        try t.expectEqual(6, th.store.context.items.len);
        try t.expectEqual(0, (try th.step(.{ .cancel_compaction = .{ .id = second.ticket.id, .timestamp = 60 } })).len);
        if (mode == 0) {
            const third = (try answer(&th, second.ticket, "candidate 2"))[1].effect.model;
            try t.expectEqualStrings("<summary>\ncandidate 2\n</summary>", third.items[0].user.content[0].text.text);
            const done = try answer(&th, third.ticket, "complete");
            try t.expectEqual(.completed, done[1].event.compaction_end);
            try t.expectEqual(1, th.store.context.items.len);
            try t.expectEqualStrings("<summary>\ncomplete\n</summary>", th.store.context.items[0].user.content[0].text.text);
        } else {
            const end = if (mode == 1) try th.step(.{ .cancel_compaction = .{ .id = first.ticket.id, .timestamp = 64 } }) else try answer(&th, second.ticket, " ");
            if (mode == 1) try t.expectEqual(second.ticket, end[1].effect.cancel);
            try t.expectEqual(null, th.store.compaction);
            try t.expectEqual(6, th.store.context.items.len);
            try t.expectEqual(.idle, th.status());
        }
    }
}

test "a low-return summary suppresses soft triggering until sufficient growth" {
    var th = try init(t.allocator);
    defer th.deinit();
    th.settings.limits.context_window = 1000;
    const req = (try prompt(&th, null, "old"))[4].effect.model;
    _ = try send(&th, req.ticket, .{ .finished = .{ .content = &.{.{ .text = .{ .text = "answer" } }}, .usage = .{ .total = 780, .output = 500 } } });
    const next = try prompt(&th, null, "new");
    const summary = next[next.len - 1].effect.model;
    try t.expectEqual(.summary, summary.purpose);
    const large: [2800]u8 = @splat('y');
    const resumed = try answer(&th, summary.ticket, &large);
    try t.expectEqual(1, th.settings.control.low_returns);
    const ticket = resumed[resumed.len - 1].effect.model.ticket;
    _ = try prompt(&th, null, "guidance");
    const out = try send(&th, ticket, .{ .finished = .{ .content = &.{.{ .text = .{ .text = "answer" } }}, .usage = .{ .total = 780, .output = 20 } } });
    try t.expectEqual(.conversation, out[out.len - 1].effect.model.purpose);
}

test "model selection during backoff preserves the frozen retry and attributes both replies" {
    var th = try init(t.allocator);
    defer th.deinit();
    const first = (try prompt(&th, null, "start"))[4].effect.model.ticket;
    const retry = try send(&th, first, .{ .finished = .{
        .failure = .{ .kind = .rate_limit, .message = "busy", .retry_after_ms = 10000 },
        .status = .failed,
    } });
    const timer = retry[retry.len - 1].effect.timer;
    _ = try th.step(.{ .configure = .{
        .timestamp = 44,
        .binding = .{ .ref = .{ .provider = "new", .id = "other" }, .source = "next", .options = .{ .max_output_tokens = 500 } },
    } });
    _ = try prompt(&th, null, "continue");
    const request = (try th.step(.{ .wake = .{ .ticket = timer.ticket, .timestamp = timer.due_ms } }))[2].effect.model;
    try t.expectEqualStrings("test", request.model.id);
    try t.expect(request.source == null and request.options.max_output_tokens == null);
    const out = try answer(&th, request.ticket, "first");
    const second = out[out.len - 1].effect.model;
    try t.expectEqualStrings("test", second.items[1].assistant.model.id);
    try t.expectEqualStrings("other", second.model.id);
    try t.expectEqualStrings("next", second.source.?);
    try t.expectEqual(500, second.options.max_output_tokens.?);
    try t.expectEqual(null, second.measured_after);
    _ = try answer(&th, second.ticket, "second");
    try t.expectEqualStrings("other", th.store.context.items[3].assistant.model.id);
    const compact = (try th.step(.{ .compact = .{ .timestamp = 55, .keep_recent_tokens = 0 } }))[2].effect.model;
    _ = try answer(&th, compact.ticket, "summary");
    try t.expectEqualStrings("other", th.settings.config.model.?.id);
    try t.expectEqualStrings("other", th.settings.model.id);
    try t.expectEqualStrings("next", th.settings.source.?);
    try t.expectEqualStrings("other", th.history()[0].data.usage.model.id);
}

test "a dedicated summary uses an owned binding and freezes the budget across model changes" {
    const model = @import("../model.zig");
    var name = "small".*;
    var source = "summary-service".*;
    var th = try Thread.init(t.allocator, .{
        .id = ids.ThreadId.init(3, 5),
        .model = try model.ModelRef.parse("chat/large"),
        .context_window = 32000,
        .model_options = .{ .reasoning = .high },
        .compaction_model = .{ .ref = .{ .provider = "other", .id = &name }, .context_window = 900, .source = &source, .options = .{ .max_output_tokens = 100 } },
    });
    defer th.deinit();
    @memset(&name, 'x');
    @memset(&source, 'x');
    for (0..3) |_| {
        const request = (try prompt(&th, null, &@as([1100]u8, @splat('a'))))[4].effect.model;
        try t.expectEqual(.conversation, request.purpose);
        try t.expectEqual(.high, request.options.reasoning.?);
        _ = try answer(&th, request.ticket, "done");
    }
    var req = (try th.step(.{ .compact = .{ .timestamp = 50, .keep_recent_tokens = 0 } }))[2].effect.model;
    for (0..3) |index| {
        try t.expectEqual(.summary, req.purpose);
        try t.expectEqualStrings("other", req.model.provider);
        try t.expectEqualStrings("small", req.model.id);
        try t.expectEqualStrings("summary-service", req.source.?);
        try t.expectEqual(100, req.options.max_output_tokens.?);
        try t.expect(req.options.reasoning == null and req.tools.len == 0 and req.measured_after == null);
        try t.expectEqual(if (index == 0) @as(usize, 2) else 3, req.items.len);
        const ticket = req.ticket;
        if (index == 0) _ = try th.step(.{ .configure = .{
            .timestamp = 51,
            .binding = .{ .ref = try model.ModelRef.parse("chat/replacement"), .context_window = 48000 },
        } });
        const output = try answer(&th, ticket, "handoff");
        try t.expectEqualStrings("small", output[0].event.committed.entries[0].data.usage.model.id);
        if (index < 2) req = output[output.len - 1].effect.model else try t.expectEqual(.completed, output[1].event.compaction_end);
    }
    const next = (try prompt(&th, null, "continue"))[4].effect.model;
    try t.expectEqualStrings("replacement", next.model.id);
    try t.expectEqualStrings("<summary>\nhandoff\n</summary>", next.items[0].user.content[0].text.text);
    try t.expectEqualStrings("small", th.summaryBinding().ref.id);
}

test "a small summary model cannot shrink the conversation window or split a step" {
    const model = @import("../model.zig");
    var th = try Thread.init(t.allocator, .{
        .id = ids.ThreadId.init(3, 6),
        .model = try model.ModelRef.parse("chat/large"),
        .context_window = 32000,
        .compaction_model = .{ .ref = try model.ModelRef.parse("other/small"), .context_window = 700, .options = .{ .max_output_tokens = 250 } },
    });
    defer th.deinit();
    const request = (try prompt(&th, null, &@as([1100]u8, @splat('b'))))[4].effect.model;
    _ = try answer(&th, request.ticket, "done");
    const before = th.store.position;
    try t.expectError(error.SummaryStepTooLarge, th.step(.{ .compact = .{ .timestamp = 50, .keep_recent_tokens = 0 } }));
    try t.expectEqual(before, th.store.position);
    try t.expectEqual(.idle, th.status());
    try t.expectEqual(32000, th.settings.limits.context_window.?);
    try t.expectEqual(.conversation, (try prompt(&th, null, "continue"))[4].effect.model.purpose);
}

test "a summary overflow retries a smaller whole step without nested compaction" {
    const model = @import("../model.zig");
    for ([_]bool{ false, true }) |cancel| {
        var th = try Thread.init(t.allocator, .{
            .id = ids.ThreadId.init(3, 7),
            .model = try model.ModelRef.parse("chat/primary"),
            .compaction_model = .{ .ref = try model.ModelRef.parse("notes/summary"), .context_window = 8192 },
        });
        defer th.deinit();
        for (0..2) |_| {
            const ticket = (try prompt(&th, null, "turn"))[4].effect.model.ticket;
            _ = try answer(&th, ticket, "answer");
        }
        const first = (try th.step(.{ .compact = .{ .timestamp = 50, .keep_recent_tokens = 0 } }))[2].effect.model;
        try t.expectEqual(4, first.items.len);
        const failure = stream.Finished{ .status = .failed, .failure = .{ .kind = .context_overflow, .message = "too large" } };
        const reduced = try send(&th, first.ticket, .{ .finished = failure });
        try t.expectEqual(2, reduced.len);
        try t.expectEqual(.failed, reduced[0].event.committed.entries[0].data.usage.status);
        const retry = reduced[1].effect.model;
        try t.expectEqualStrings("summary", retry.model.id);
        try t.expectEqual(2, retry.items.len);
        try t.expect(retry.ticket.id != first.ticket.id);
        const final = if (cancel)
            try th.step(.{ .cancel_compaction = .{ .id = first.ticket.id, .timestamp = 52 } })
        else
            try send(&th, retry.ticket, .{ .finished = failure });
        try t.expectEqual(if (cancel) @as(@import("../storage.zig").TurnStatus, .cancelled) else .failed, final[final.len - 1].event.compaction_end);
        try t.expectEqual(4, th.store.context.items.len);
        try t.expectEqual(null, th.store.compaction);
    }
}

test "streamed blocks preserve output order, public summaries and visible refusal across steering" {
    var th = try init(t.allocator);
    defer th.deinit();
    const ticket = (try prompt(&th, null, "go"))[4].effect.model.ticket;
    _ = try send(&th, ticket, .{ .began = .{ .index = 1, .part = .text } });
    _ = try send(&th, ticket, .{ .began = .{ .index = 0, .part = .summary } });
    _ = try send(&th, ticket, .{ .delta = .{ .index = 1, .block = 2, .part = .refusal, .text = "No" } });
    const first = try send(&th, ticket, .{ .delta = .{ .index = 1, .block = 1, .part = .text, .text = "B" } });
    try t.expectEqual(1, first[0].event.message_update.delta.block);
    _ = try send(&th, ticket, .{ .ended = .{ .index = 0, .part = .summary, .snapshot = "Summary" } });
    _ = try send(&th, ticket, .{ .delta = .{ .index = 1, .part = .text, .text = "A" } });
    const suffix = try send(&th, ticket, .{ .ended = .{ .index = 1, .part = .refusal, .block = 2, .snapshot = "No." } });
    try t.expectEqualStrings(".", suffix[0].event.message_update.delta.text);
    _ = try prompt(&th, null, "more");
    const out = try send(&th, ticket, .{ .finished = .{} });
    const m = out[out.len - 1].effect.model.items[1].assistant;
    try t.expectEqual(.refusal, m.stop_reason);
    try t.expectEqualStrings("Summary", m.content[0].reasoning.text);
    try t.expectEqualStrings("A", m.content[1].text.text);
    try t.expectEqualStrings("B", m.content[2].text.text);
    try t.expectEqualStrings("No.", m.content[3].text.text);
}

test "streamed tool arguments stay private until a matching terminal response" {
    const mem = @import("../env/memory.zig").MemoryFS;
    var fs: mem = .{ .gpa = t.allocator };
    defer fs.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    for (0..6) |scenario| {
        var th = try Thread.init(t.allocator, .{ .id = ids.ThreadId.init(0, 15), .model = .{ .provider = "demo", .id = "test" }, .env = .{ .fs = fs.interface("fixture"), .cwd = "/" }, .hooks = .{ .before_tool_call = true } });
        defer th.deinit();
        const q = (try prompt(&th, null, "go"))[0].effect.discover;
        const ticket = (try th.step(.{ .discovered = .{ .ticket = q.ticket, .binding = q.binding, .timestamp = 1, .result = .{ .found = .{} } } }))[4].effect.model.ticket;
        var name = "read".*;
        _ = try send(&th, ticket, .{ .began = .{ .index = 0, .part = .arguments, .name = &name } });
        @memset(&name, 'x');
        var expected = th.store.sequence;
        const guide = try expected.take(ids.EntryId);
        try t.expectEqual(guide, (try prompt(&th, null, "guide"))[1].event.input_accepted.entry);
        try t.expectEqual(0, (try send(&th, ticket, .{ .delta = .{ .index = 0, .part = .arguments, .text = "{\"path\":\"a\"" } })).len);
        if (scenario != 2) {
            const raw = if (scenario == 3) "{\"path\":\"a\"" else "{\"path\":\"a\", \"limit\":42}";
            try t.expectEqual(0, (try send(&th, ticket, .{ .ended = .{ .index = 0, .part = .arguments, .snapshot = raw } })).len);
        }
        const args = try std.json.parseFromSliceLeaky(std.json.Value, arena.allocator(), if (scenario == 1) "{\"path\":\"other\"}" else "{\"limit\":42,\"path\":\"a\"}", .{});
        const out = try send(&th, ticket, .{ .finished = .{ .refused = scenario == 4, .content = if (scenario == 5) null else &.{.{ .tool_call = .{ .id = @fromBackingInt(555), .name = "read", .arguments = args } }} } });
        if (scenario == 0 or scenario == 5) {
            const hook = out[out.len - 1].effect.hook;
            try t.expectEqualStrings("read", hook.call.name);
            try t.expectEqual(@backingInt(guide) - 1, @backingInt(hook.call.ticket.id));
        } else {
            for (out) |item| try t.expect(item == .event);
            try t.expectEqual(.failed, out[out.len - 1].event.turn_end.status);
        }
        try t.expectEqual(0, (try send(&th, ticket, .{ .finished = .{} })).len);
    }
}

test "default retention counts complete steps and yields to the required suffix at 32k" {
    const ctx = @import("../context.zig");
    const wire = @import("../message/wire.zig");
    const msg = @import("../message.zig");
    for ([_]bool{ false, true }) |pressure| {
        var th = try Thread.init(t.allocator, .{
            .id = .init(7, 1),
            .model = .{ .provider = "example", .id = "test" },
            .context_window = 32000,
        });
        defer th.deinit();
        const budget = th.settings.limits.budget(null).?;
        try t.expectEqual(20000, th.settings.limits.keep_recent_tokens);
        try t.expect(!budget.needsCompaction(24000));
        try t.expect(budget.needsCompaction(24001));
        const empty: msg.Message = .{ .assistant = .{ .model = th.settings.model, .stop_reason = .stop, .content = &.{.{ .text = .{ .text = "" } }} } };
        const overhead = try wire.encodedSize(empty);
        // Account for the wire envelope and round each message separately.
        for ([_]usize{ 5000, 12000, 8000 }, [_][]const u8{ "oldest", "middle", "recent" }) |target, name| {
            const req = (try prompt(&th, null, name))[4].effect.model;
            const user = try ctx.tokens(req.items[req.items.len - 1]);
            const body = try t.allocator.alloc(u8, @intCast((target - user) * 4 - overhead));
            defer t.allocator.free(body);
            @memset(body, 'x');
            _ = try send(&th, req.ticket, .{ .finished = .{ .content = &.{.{ .text = .{ .text = body } }} } });
            try t.expectEqual(target, user + try ctx.tokens(th.store.context.items[th.store.context.items.len - 1]));
        }
        try t.expectEqual(2, try ctx.cut(th.store.context.items, false, th.settings.limits.keep_recent_tokens));
        const required = try t.allocator.alloc(u8, if (pressure) 48000 else 16);
        defer t.allocator.free(required);
        @memset(required, 'q');
        const launch = try prompt(&th, null, required);
        const summary = launch[launch.len - 1].effect.model;
        try t.expectEqual(.summary, summary.purpose);
        try t.expectEqual(@as(usize, if (pressure) 4 else 2), summary.items.len);
        try t.expectEqualStrings("oldest", summary.items[0].user.content[0].text.text);
        if (pressure) try t.expectEqualStrings("middle", summary.items[2].user.content[0].text.text);
        const resumed = try answer(&th, summary.ticket, "recap");
        const next = resumed[resumed.len - 1].effect.model;
        try t.expectEqual(.conversation, next.purpose);
        try t.expectEqual(@as(usize, if (pressure) 4 else 6), next.items.len);
        if (!pressure) try t.expectEqualStrings("middle", next.items[1].user.content[0].text.text);
        try t.expectEqualStrings("recent", next.items[next.items.len - 3].user.content[0].text.text);
        try t.expectEqualStrings(required, next.items[next.items.len - 1].user.content[0].text.text);
    }
}

test "three low-return summaries stop automatic compaction but never waive the hard limit" {
    var th = try Thread.init(t.allocator, .{
        .id = .init(8, 1),
        .model = .{ .provider = "example", .id = "test" },
        .context_window = 3200,
        .keep_recent_tokens = 0,
    });
    defer th.deinit();
    var ticket = (try prompt(&th, null, "start"))[4].effect.model.ticket;
    for (0..4) |i| {
        _ = try prompt(&th, null, "more");
        const batch = try send(&th, ticket, .{ .finished = .{
            .content = &.{.{ .text = .{ .text = "reply" } }},
            .usage = .{ .total = 2550, .output = 5 },
        } });
        const req = batch[batch.len - 1].effect.model;
        if (i == 3) {
            try t.expectEqual(.conversation, req.purpose);
            for (batch) |item| if (item == .event) try t.expect(item.event != .compaction_start);
            ticket = req.ticket;
            break;
        }
        try t.expectEqual(.summary, req.purpose);
        const body: [1650]u8 = @splat('s');
        const next = try answer(&th, req.ticket, body[0 .. (i + 1) * 550]);
        try t.expectEqual(i + 1, th.settings.control.low_returns);
        try t.expect(th.settings.control.pause_until < 2550);
        ticket = next[next.len - 1].effect.model.ticket;
    }
    _ = try prompt(&th, null, "last");
    const stop = try send(&th, ticket, .{ .finished = .{
        .content = &.{.{ .text = .{ .text = "stop" } }},
        .usage = .{ .total = 3500, .output = 5 },
    } });
    for (stop) |item| try t.expect(item == .event);
    try t.expectEqual(.failed, stop[stop.len - 1].event.turn_end.status);
    try t.expectEqual(1, stop[stop.len - 1].event.turn_end.unprocessed.len);
    try t.expectEqual(.idle, th.status());
}

test {
    _ = @import("allocation_tests.zig");
}
