//! Deterministic workspace host. Process execution is never implicit.
const std = @import("std");
const core = @import("thread.zig");
const model = @import("model.zig");
pub const Workspace = @import("workspace.zig").Workspace;
const Allocator = std.mem.Allocator;

/// Result text borrows the workspace until its next operation or deinit.
pub fn execute(gpa: Allocator, ws: *Workspace, action: core.Action) error{OutOfMemory}!core.Result {
    return apply(gpa, ws, action) catch |err| switch (err) {
        error.OutOfMemory => return error.OutOfMemory,
        else => return .{ .outcome = .failed, .text = @errorName(err) },
    };
}

fn apply(gpa: Allocator, ws: *Workspace, action: core.Action) !core.Result {
    switch (action) {
        .external, .execute, .invalid => return error.UnsupportedTool,
        .shell => return error.ProcessUnavailable,
        inline .glob, .grep => |args, tag| {
            const search = @import("search.zig");
            const page = try search.query(gpa, ws, @unionInit(search.Query, @tagName(tag), args));
            gpa.free(ws.search_page);
            ws.search_page = page;
            return .{ .outcome = .ok, .text = page };
        },
        .read => |r| {
            if (r.offset == 0 or r.limit == 0 or r.limit > 2000) return error.InvalidRange;
            const file = try ws.read(r.path);
            const text = file.text;
            if (try model.Image.inspectSource(text)) |image| {
                if (r.offset != 1 or r.limit != 2000) return error.ImageRangeUnsupported;
                return .{ .outcome = .ok, .image = try image.fit(gpa, &ws.image_preview), .version = file.version };
            }
            if (std.mem.findScalar(u8, text, 0) != null or !std.unicode.utf8ValidateSlice(text))
                return error.UnsupportedBinary;
            var start: usize = 0;
            var line: usize = 1;
            while (line < r.offset) : (line += 1) {
                const nl = std.mem.findScalarPos(u8, text, start, '\n') orelse return error.InvalidRange;
                start = nl + 1;
            }
            if (start == text.len and r.offset > 1) return error.InvalidRange;
            var end = start;
            while (end < text.len and line - r.offset < r.limit) : (line += 1) {
                const next = if (std.mem.findScalarPos(u8, text, end, '\n')) |nl| nl + 1 else text.len;
                if (next - start > 64 * 1024) break;
                end = next;
            }
            if (end == start and end < text.len) return error.LineTooLong;
            return .{ .outcome = .ok, .text = text[start..end], .version = file.version, .next_offset = if (end < text.len) line else null };
        },
        .write => |w| try ws.write(gpa, w.path, w.version, w.content),
        .edit => |e| try ws.edit(gpa, e.path, e.version, e.old, e.new),
    }
    const path = switch (action) {
        .write => |w| w.path,
        .edit => |e| e.path,
        else => unreachable,
    };
    const file = try ws.read(path);
    return .{ .outcome = .ok, .text = if (file.text.len <= 64 * 1024) file.text else "Updated", .version = file.version };
}

const testing = std.testing;
const input: core.Input = .{ .id = @fromBackingInt(1), .text = "Fix the typo" };

/// Feed a fixed provider trace into one attempt. EOF without a terminal
/// event invalidates the whole attempt, including any complete tool arguments.
pub fn deliver(t: *core.Thread, now_ms: u64, ticket: core.Ticket, events: []const model.Event) ![]const core.Effect {
    var builder: model.Builder = .{};
    defer builder.deinit(t.gpa);
    for (events, 0..) |event, index| {
        const result = builder.push(t.gpa, event) catch |err| switch (err) {
            error.OutOfMemory => return error.OutOfMemory,
            else => return t.step(.{ .now_ms = now_ms, .data = .{ .interrupted = ticket } }),
        };
        if (result) |value| {
            if (index + 1 != events.len) break;
            return t.step(.{ .now_ms = now_ms, .data = .{ .response = .{ .ticket = ticket, .value = value } } });
        }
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

test "malformed argument JSON invalidates the whole response before any edit" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const first = (try t.send(0, input))[1].request_model.ticket;
    const bad: model.Event = .{ .call = .{ .name = "read", .arguments = "{" } };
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
                .request_model => |req| try testing.expectEqual(.invalid_arguments, req.messages[2].result.value.rejection.?),
                .finished => |f| try testing.expectEqual(.failed, f.outcome),
                else => return error.UnexpectedEffect,
            }
        }
    }.check, .{});
}

const write: model.Event = .{ .call = .{ .name = "write", .arguments =
    \\{"path":"config","version":0,"content":"created"}
} };

fn resolveHook(t: *core.Thread, ticket: core.Ticket, outcome: core.HookOutcome) ![]const core.Effect {
    return t.step(.{ .now_ms = 3, .data = .{ .hook_resolved = .{ .ticket = ticket, .outcome = outcome } } });
}

test "a hook result is bound to one attempt and cannot be resolved by a tool result" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    var t = core.Thread.initWithOptions(gpa, @fromBackingInt(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const first = (try t.send(0, input))[1].request_model.ticket;
    const hook = (try deliver(&t, 1, first, &.{ write, read, .completed }))[0].run_hook;
    try testing.expectEqualStrings("created", hook.action.write.content);
    var wrong = hook.ticket;
    wrong.attempt += 1;
    try testing.expectEqual(0, (try resolveHook(&t, wrong, .proceed)).len);
    try testing.expectEqual(0, (try t.step(.{ .now_ms = 3, .data = .{ .tool_result = .{
        .ticket = hook.ticket,
        .value = .{ .outcome = .ok },
    } } })).len);
    try testing.expectEqual(.waiting, t.status());
    const dispatched = (try resolveHook(&t, hook.ticket, .proceed))[0].invoke_tool;
    try testing.expectEqual(0, (try resolveHook(&t, hook.ticket, .proceed)).len);
    const value = try execute(gpa, &ws, dispatched.action);
    try testing.expectEqual(.ok, value.outcome);
    try testing.expectEqual(1, value.version.?);
    const next = (try t.step(.{ .now_ms = 4, .data = .{ .tool_result = .{
        .ticket = dispatched.ticket,
        .value = value,
    } } }))[0].run_hook;
    try testing.expect(next.action == .read);
    try testing.expectEqual(0, (try resolveHook(&t, hook.ticket, .proceed)).len);
    const request = (try resolveHook(&t, next.ticket, .skip))[0].request_model;
    try testing.expectEqual(.skipped, request.messages[4].result.value.rejection.?);
    try testing.expectEqualStrings("created", (try ws.read("config")).text);
}

test "a delayed hook cannot overwrite a file created during the wait" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    var t = core.Thread.initWithOptions(gpa, @fromBackingInt(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const first = (try t.send(0, input))[1].request_model.ticket;
    const hook = (try deliver(&t, 1, first, &.{ write, .completed }))[0].run_hook;
    try ws.put(gpa, "config", "concurrent");
    const dispatched = (try resolveHook(&t, hook.ticket, .proceed))[0].invoke_tool;
    const value = try execute(gpa, &ws, dispatched.action);
    try testing.expectEqual(.failed, value.outcome);
    try testing.expectEqualStrings("VersionConflict", value.text);
    try testing.expectEqualStrings("concurrent", (try ws.read("config")).text);
}

test "revocation closes pending and queued calls before steering is delivered" {
    var t = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const first = (try t.send(0, input))[1].request_model.ticket;
    const hook = (try deliver(&t, 1, first, &.{ edit, write, .completed }))[0].run_hook;
    for (2..30) |i| {
        _ = try t.send(2, .{ .id = @fromBackingInt(i), .text = "Steer" });
    }
    const effects = try t.step(.{ .now_ms = 3, .data = .{ .tools_changed = .{ .edit = false, .write = false } } });
    try testing.expectEqual(hook.ticket, effects[0].cancel_operation);
    const request = effects[1].request_model;
    try testing.expect(!request.tools.edit and !request.tools.write);
    try testing.expectEqual(33, request.messages.len);
    for ([_]usize{ 2, 4 }) |i| try testing.expectEqual(.disabled, request.messages[i].result.value.rejection.?);
    try testing.expectEqualStrings("Steer", request.messages[5].user.text);
    try testing.expectEqual(0, (try resolveHook(&t, hook.ticket, .proceed)).len);
}

test "hook failure and cancellation never fall through to dispatch" {
    var t = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const first = (try t.send(0, input))[1].request_model.ticket;
    const hook = (try deliver(&t, 1, first, &.{ read, edit, .completed }))[0].run_hook;
    const next = (try resolveHook(&t, hook.ticket, .failed))[0].run_hook;
    try testing.expectEqual(.hook_failed, t.history.items[2].result.value.rejection.?);
    const effects = try t.cancel(4, first.turn);
    try testing.expectEqual(next.ticket, effects[0].cancel_operation);
    try testing.expectEqual(.cancelled, effects[1].finished.outcome);
    try testing.expectEqual(.idle, t.status());
    try testing.expectEqual(0, (try resolveHook(&t, next.ticket, .proceed)).len);
}

test "cancelling a dispatched write keeps the turn open until resolved" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const first = (try t.send(0, input))[1].request_model.ticket;
    const issued = (try deliver(&t, 1, first, &.{ write, .completed }))[0].invoke_tool;
    try testing.expectEqual(issued.ticket, (try t.cancel(2, first.turn))[0].cancel_operation);
    try testing.expectEqual(.waiting, t.status());
    const effects = try t.step(.{ .now_ms = 3, .data = .{ .tool_result = .{
        .ticket = issued.ticket,
        .value = .{ .outcome = .ok, .version = 1 },
    } } });
    try testing.expectEqual(.cancelled, effects[0].finished.outcome);
    try testing.expectEqual(.ok, t.history.items[2].result.value.outcome);
}

test "read pages preserve line endings, version and continuation" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "p", "first\r\nsecond\nthird");
    const page = try execute(gpa, &ws, .{ .read = .{ .path = "p", .limit = 2 } });
    try testing.expectEqualStrings("first\r\nsecond\n", page.text);
    try testing.expectEqual(3, page.next_offset.?);
    const last = try execute(gpa, &ws, .{ .read = .{ .path = "p", .offset = @intCast(page.next_offset.?) } });
    try testing.expectEqual(page.version, last.version);
    try testing.expectEqualStrings("third", last.text);
    try testing.expect(last.next_offset == null);
}

test "glob and grep respect the same admission pipeline as file tools" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "src/test.zig", "const answer = 42;");
    var t = core.Thread.initWithOptions(gpa, @fromBackingInt(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const first = (try t.send(0, input))[1].request_model.ticket;
    const events = [_]model.Event{
        .{ .call = .{ .name = "glob", .arguments =
        \\{"pattern":"**/*.zig"}
        } },
        .{ .call = .{ .name = "grep", .arguments =
        \\{"pattern":"answer","include":"*.zig"}
        } },
        .completed,
    };
    var effects = try deliver(&t, 1, first, &events);
    try testing.expectEqual(2, effects.len);
    const tickets = [_]core.Ticket{ effects[1].run_hook.ticket, effects[0].run_hook.ticket };
    for ([_][]const u8{ "answer = 42;", "src/test.zig" }, tickets) |expected, ticket| {
        const call = (try resolveHook(&t, ticket, .proceed))[0].invoke_tool;
        const result = try execute(gpa, &ws, call.action);
        try testing.expectEqual(.ok, result.outcome);
        try testing.expect(std.mem.find(u8, result.text, expected) != null);
        effects = try t.step(.{ .now_ms = 4, .data = .{ .tool_result = .{ .ticket = call.ticket, .value = result } } });
    }
    try testing.expectEqual(5, effects[0].request_model.messages.len);
    try testing.expect(std.mem.find(u8, t.history.items[2].result.value.text, "answer") == null);
}

test "shell is opt-in and cancellation after dispatch needs reconciliation" {
    const command: model.Event = .{ .call = .{ .name = "shell", .arguments =
        \\{"command":"printf ok","timeoutMs":500}
    } };
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const first = (try t.send(0, input))[1].request_model.ticket;
    const next = (try deliver(&t, 1, first, &.{ command, .completed }))[0].request_model;
    try testing.expect(!next.tools.shell);
    try testing.expectEqual(.disabled, next.messages[2].result.value.rejection.?);
    var host = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(2), .{ .before_tool_call = .all, .tools = .{ .shell = true } });
    defer host.deinit();
    const enabled = (try host.send(0, input))[1].request_model.ticket;
    const hook = (try deliver(&host, 1, enabled, &.{ command, .completed }))[0].run_hook;
    const call = (try resolveHook(&host, hook.ticket, .proceed))[0].invoke_tool;
    try testing.expectEqual(500, call.action.shell.timeoutMs);
    _ = try host.cancel(4, call.ticket.turn);
    try testing.expectEqual(.waiting, host.status());
}

const gif = "GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff" ++
    "\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b";

fn imageRoundTrip(gpa: Allocator) !void {
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "config", gif);
    var t = core.Thread.initWithOptions(gpa, @fromBackingInt(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const ticket = (try t.send(0, input))[1].request_model.ticket;
    const hook = (try deliver(&t, 1, ticket, &.{ read, .completed }))[0].run_hook;
    const invocation = (try resolveHook(&t, hook.ticket, .proceed))[0].invoke_tool;
    const value = try execute(gpa, &ws, invocation.action);
    try testing.expectEqualStrings("image/gif", value.image.?.format.mimeType());
    try testing.expectEqualStrings("", value.text);
    const effects = try t.step(.{ .now_ms = 4, .data = .{ .tool_result = .{ .ticket = invocation.ticket, .value = value } } });
    try ws.put(gpa, "config", "replacement");
    const recorded = effects[0].request_model.messages[2].result;
    try testing.expectEqual(invocation.ticket.operation, recorded.id);
    try testing.expectEqual(1, recorded.value.version.?);
    try testing.expectEqualSlices(u8, gif, recorded.value.image.?.data);
}

test "a completed read keeps its original image in the model request after overwrite" {
    try testing.checkAllAllocationFailures(testing.allocator, imageRoundTrip, .{});
}

test "read distinguishes images from text, rejects binary and disallows image pagination" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "fake.png", "ordinary text");
    try ws.put(gpa, "binary", "\x00\x01");
    try ws.put(gpa, "picture", gif);
    const plain = try execute(gpa, &ws, .{ .read = .{ .path = "fake.png" } });
    try testing.expect(plain.image == null);
    try testing.expectEqualStrings("ordinary text", plain.text);
    const binary = try execute(gpa, &ws, .{ .read = .{ .path = "binary" } });
    try testing.expectEqualStrings("UnsupportedBinary", binary.text);
    const page = try execute(gpa, &ws, .{ .read = .{ .path = "picture", .limit = 1 } });
    try testing.expectEqualStrings("ImageRangeUnsupported", page.text);
}

test "text-only models get a paired error instead of raw image bytes" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "config", gif);
    var t = core.Thread.initWithOptions(gpa, @fromBackingInt(1), .{ .image_input = false });
    defer t.deinit();
    const first = (try t.send(0, input))[1].request_model.ticket;
    const call = (try deliver(&t, 1, first, &.{ read, .completed }))[0].invoke_tool;
    const value = try execute(gpa, &ws, call.action);
    const effects = try t.step(.{ .now_ms = 2, .data = .{ .tool_result = .{ .ticket = call.ticket, .value = value } } });
    const result = effects[0].request_model.messages[2].result.value;
    try testing.expectEqual(.failed, result.outcome);
    try testing.expectEqualStrings("ImageInputUnsupported", result.text);
    try testing.expect(result.image == null);
}

test "read returns a bounded first-frame PNG for wide images" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    inline for (.{ "png", "jpg", "gif", "webp" }) |ext| {
        const source = @embedFile("codec/fixtures/red." ++ ext);
        try ws.put(gpa, "picture", source);
        const original = try ws.read("picture");
        const result = try execute(gpa, &ws, .{ .read = .{ .path = "picture" } });
        try testing.expectEqual(.ok, result.outcome);
        const img = result.image.?;
        try testing.expectEqualStrings("image/png", img.format.mimeType());
        try testing.expectEqual(1568, img.width);
        try testing.expectEqual(49, img.height);
        try testing.expectEqual(original.version, result.version.?);
        try testing.expectEqualSlices(u8, source, (try ws.read("picture")).text);
    }
}

fn bmpFixture(gpa: Allocator, width: u32, height: u32) ![]u8 {
    const bytes = try gpa.alloc(u8, 54 + width * height * 3);
    @memset(bytes, 0);
    @memcpy(bytes[0..2], "BM");
    std.mem.writeInt(u32, bytes[2..6], @intCast(bytes.len), .little);
    bytes[10] = 54;
    bytes[14] = 40;
    std.mem.writeInt(u32, bytes[18..22], width, .little);
    std.mem.writeInt(u32, bytes[22..26], height, .little);
    bytes[26] = 1;
    bytes[28] = 24;
    return bytes;
}

test "read downsizes a BMP larger than the attachment byte limit" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    const bytes = try bmpFixture(gpa, 800, 2000);
    defer gpa.free(bytes);
    try ws.put(gpa, "large.bmp", bytes);
    const result = try execute(gpa, &ws, .{ .read = .{ .path = "large.bmp" } });
    try testing.expectEqual(.ok, result.outcome);
    const img = result.image.?;
    try testing.expectEqual(627, img.width);
    try testing.expectEqual(1568, img.height);
    try testing.expect(img.data.len <= model.Image.max_bytes);
    try testing.expectEqualSlices(u8, bytes, (try ws.read("large.bmp")).text);
}

test "invalid oversized image does not destroy the last preview" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    const source = @embedFile("codec/fixtures/red.png");
    try ws.put(gpa, "image", source);
    const result = try execute(gpa, &ws, .{ .read = .{ .path = "image" } });
    const stored = result.image.?.data.ptr;
    try ws.put(gpa, "image", source[0..60] ++ source[source.len - 12 ..]);
    const failure = try execute(gpa, &ws, .{ .read = .{ .path = "image" } });
    try testing.expectEqual(.failed, failure.outcome);
    try testing.expectEqualStrings("ImageResizeFailed", failure.text);
    try testing.expect(stored == ws.image_preview.ptr);
}

test "byte-only overflow retries when the first PNG exceeds the output limit" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    const bytes = try bmpFixture(gpa, 1400, 1400);
    defer gpa.free(bytes);
    var prng = std.Random.DefaultPrng.init(7);
    prng.random().bytes(bytes[54..]);
    try ws.put(gpa, "noise.bmp", bytes);
    const result = try execute(gpa, &ws, .{ .read = .{ .path = "noise.bmp" } });
    try testing.expectEqual(.ok, result.outcome);
    const img = result.image.?;
    try testing.expectEqual(700, img.width);
    try testing.expectEqual(700, img.height);
    try testing.expect(img.data.len <= model.Image.max_bytes);
}

fn scriptCall(t: *core.Thread, code: []const u8) ![]const core.Effect {
    const ticket = (try t.send(0, input))[1].request_model.ticket;
    const args = try std.json.Stringify.valueAlloc(t.gpa, .{ .code = code }, .{});
    defer t.gpa.free(args);
    return deliver(t, 10, ticket, &.{ .{ .call = .{ .name = "execute", .arguments = args } }, .completed });
}

test "Code Mode admits every child, replays one write and pairs only its parent" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    var t = core.Thread.initWithOptions(gpa, @fromBackingInt(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const code =
        \\const path = String(Date.now()) + Math.random();
        \\await tools.write({path, version:0, content:"once"});
        \\const file = await tools.read({path});
        \\return file.structuredContent.text;
    ;
    const parent = (try scriptCall(&t, code))[0].run_hook;
    try testing.expect(parent.parent == null);
    var effects = try resolveHook(&t, parent.ticket, .proceed);
    for (0..2) |i| {
        const hook = effects[0].run_hook;
        try testing.expectEqual(parent.ticket.operation, hook.parent.?);
        try testing.expect(if (i == 0) hook.action == .write else hook.action == .read);
        const call = (try resolveHook(&t, hook.ticket, .proceed))[0].invoke_tool;
        const value = try execute(gpa, &ws, call.action);
        try testing.expectEqual(.ok, value.outcome);
        try testing.expectEqual(1, value.version.?);
        effects = try t.step(.{ .now_ms = 100 + i, .data = .{ .tool_result = .{ .ticket = call.ticket, .value = value } } });
    }
    const messages = effects[0].request_model.messages;
    try testing.expectEqual(3, messages.len);
    try testing.expectEqual(parent.ticket.operation, messages[2].result.id);
    try testing.expectEqualStrings("\"once\"", messages[2].result.value.text);
    try testing.expectEqual(1, ws.files.count());
}

test "script catches a skipped child without leaking it as a direct model call" {
    var t = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const parent = (try scriptCall(&t, "try { await tools.read({path:'a'}) } catch(e) {return e.message}"))[0].run_hook;
    const child = (try resolveHook(&t, parent.ticket, .proceed))[0].run_hook;
    const req = (try resolveHook(&t, child.ticket, .skip))[0].request_model;
    try testing.expectEqualStrings("\"skipped\"", req.messages[2].result.value.text);
    try testing.expectEqual(0, (try resolveHook(&t, child.ticket, .proceed)).len);
}

test "external registration is callable only through Code Mode" {
    var t = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(1), .{ .external = &.{"repo.lookup"} });
    defer t.deinit();
    const call = (try scriptCall(&t, "const r = await tools['repo.lookup']({q:3}); return r.structuredContent.text;"))[0].invoke_tool;
    try testing.expectEqualStrings("repo.lookup", call.action.external.name);
    try testing.expectEqualStrings("{\"q\":3}", call.action.external.arguments);
    const req = (try t.step(.{ .now_ms = 100, .data = .{ .tool_result = .{ .ticket = call.ticket, .value = .{ .outcome = .ok, .text = "found" } } } }))[0].request_model;
    try testing.expectEqualStrings("\"found\"", req.messages[2].result.value.text);
    const out = try deliver(&t, 101, req.ticket, &.{ .{ .call = .{ .name = "external", .arguments = "{}" } }, .completed });
    try testing.expectEqual(.failed, out[0].finished.outcome);
}

test "cancel during a script mutation waits and cannot run the following child" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const call = (try scriptCall(&t, "await tools.write({path:'p',version:0,content:'once'});await tools.read({path:'p'});"))[0].invoke_tool;
    try testing.expectEqual(1, (try t.cancel(20, call.ticket.turn)).len);
    try testing.expectEqual(.waiting, t.status());
    const out = try t.step(.{ .now_ms = 21, .data = .{ .tool_result = .{ .ticket = call.ticket, .value = .{ .outcome = .ok } } } });
    try testing.expectEqual(.cancelled, out[0].finished.outcome);
    try testing.expectEqual(call.parent.?, t.history.items[2].result.id);
    try testing.expectEqual(.idle, t.status());
}

test "scripts cannot dispatch recursively, hang, or abandon queued writes" {
    for ([_][]const u8{ "await tools.execute({code:'return 0'})", "for(;;){}", "await new Promise(()=>{})", "tools.write({path:'a',version:0,content:'x'});return 1" }) |code| {
        var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
        defer t.deinit();
        const req = (try scriptCall(&t, code))[0].request_model;
        try testing.expectEqual(.failed, req.messages[2].result.value.outcome);
    }
}

test "immediate script completion after long hook delay includes all steering" {
    var t = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(2), .{ .before_tool_call = .all });
    defer t.deinit();
    const hook = (try scriptCall(&t, "return tools.search('read').filter(t => t.name === 'read' && t.description).map(t => t.name)"))[0].run_hook;
    for (2..60) |i| _ = try t.send(i, .{ .id = @fromBackingInt(i), .text = "queued" });
    const req = (try resolveHook(&t, hook.ticket, .proceed))[0].request_model;
    try testing.expectEqual(61, req.messages.len);
    try testing.expectEqualStrings("[\"read\"]", req.messages[2].result.value.text);
}

test "parallel scripted reads deliver in completion order and keep Promise.all order" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const batch = try scriptCall(&t,
        \\const a=tools.read({path:"a"}),b=tools.read({path:"b"});
        \\const first=await Promise.race([a,b]);
        \\return [first.structuredContent.text,...(await Promise.all([a,b])).map(r=>r.structuredContent.text)]
    );
    try testing.expectEqual(2, batch.len);
    const a = batch[0].invoke_tool.ticket;
    const b = batch[1].invoke_tool.ticket;
    const finished: core.Event = .{ .now_ms = 2, .data = .{ .tool_result = .{ .ticket = b, .value = .{ .outcome = .ok, .text = "B" } } } };
    try testing.expectEqual(0, (try t.step(finished)).len);
    try testing.expectEqual(0, (try t.step(finished)).len);
    const out = try t.step(.{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = a, .value = .{ .outcome = .ok, .text = "A" } } } });
    try testing.expectEqualStrings("[\"B\",\"A\",\"B\"]", out[0].request_model.messages[2].result.value.text);
}

test "script images must be selected explicitly and keep their original bytes" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "p", gif);
    for ([_]bool{ true, false }) |select| {
        var t = core.Thread.init(gpa, @fromBackingInt(11));
        defer t.deinit();
        const call = (try scriptCall(&t, if (select) "image((await tools.read({path:'p'})).structuredContent)" else "await tools.read({path:'p'})"))[0].invoke_tool;
        const value = try execute(gpa, &ws, call.action);
        const req = (try t.step(.{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = call.ticket, .value = value } } }))[0].request_model;
        const result = req.messages[2].result.value;
        try testing.expectEqual(.ok, result.outcome);
        try testing.expectEqual(select, result.image != null);
        if (select) try testing.expectEqualSlices(u8, gif, result.image.?.data);
    }
}

test "external schemas validate before admission and preserve binding version" {
    const opts: core.Options = .{ .bindings = &.{.{ .name = "sql.query", .version = 9, .input_schema =
        \\{"type":"object","required":["id"],"properties":{"id":{"type":"integer"}}}
    }} };
    var t = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(1), opts);
    defer t.deinit();
    const bad = (try scriptCall(&t, "await tools['sql.query']({id:'bad'})"))[0].request_model;
    try testing.expectEqual(.failed, bad.messages[2].result.value.outcome);
    var second = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(2), opts);
    defer second.deinit();
    const call = (try scriptCall(&second, "await tools['sql.query']({id:tools.describe('sql.query').version})"))[0].invoke_tool;
    try testing.expectEqual(9, call.action.external.version);
    try testing.expectEqualStrings("{\"id\":9}", call.action.external.arguments);
}

test "history search and read stay inside the active Thread" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const response = (try scriptCall(&t,
        \\const hits=await tools.history.search("typo");
        \\const original=await tools.read({path:hits.structuredContent.items[0].uri});
        \\return original.structuredContent.text
    ))[0].request_model;
    try testing.expectEqualStrings("\"Fix the typo\"", response.messages[2].result.value.text);
}

test "rewritten child arguments require a new hook attempt and replay the original request" {
    var t = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const parent = (try scriptCall(&t, "return (await tools.read({path:'a'})).structuredContent.text"))[0].run_hook;
    const original = (try resolveHook(&t, parent.ticket, .proceed))[0].run_hook;
    var change: core.Event = .{ .now_ms = 11, .data = .{ .hook_resolved = .{ .ticket = original.ticket, .outcome = .proceed, .arguments = "{\"path\":\"\"}" } } };
    try testing.expectError(error.InvalidPath, t.step(change));
    change.data.hook_resolved.arguments = "{\"path\":\"b\"}";
    const replacement = (try t.step(change))[0].run_hook;
    try testing.expectEqualStrings("b", replacement.action.read.path);
    try testing.expectEqual(0, (try resolveHook(&t, original.ticket, .proceed)).len);
    const dispatched = (try resolveHook(&t, replacement.ticket, .proceed))[0].invoke_tool;
    try testing.expectEqualStrings("b", dispatched.action.read.path);
    const out = try t.step(.{ .now_ms = 12, .data = .{ .tool_result = .{ .ticket = dispatched.ticket, .value = .{ .outcome = .ok, .text = "B" } } } });
    try testing.expectEqualStrings("\"B\"", out[0].request_model.messages[2].result.value.text);
}

test "parallel script image limit closes the parent and revokes remaining work" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const batch = try scriptCall(&t, "await Promise.all(['a','b','c','d'].map(path=>tools.read({path})))");
    try testing.expectEqual(4, batch.len);
    var tickets: [4]core.Ticket = undefined;
    for (&tickets, batch) |*ticket, effect| ticket.* = effect.invoke_tool.ticket;
    const img = (try model.Image.inspect(gif)).?;
    for (tickets, 0..) |ticket, i| {
        const out = try t.step(.{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = ticket, .value = .{ .outcome = .ok, .image = img } } } });
        if (i != 2) {
            try testing.expectEqual(0, out.len);
            continue;
        }
        try testing.expectEqual(2, out.len);
        try testing.expectEqual(tickets[3], out[0].cancel_operation);
        const messages = out[1].request_model.messages;
        try testing.expectEqual(3, messages.len);
        try testing.expectEqual(.failed, messages[2].result.value.outcome);
        try testing.expectEqualStrings("ImageLimit", messages[2].result.value.text);
    }
}

test "out of order direct results enter history in declaration order" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const req = (try t.send(0, input))[1].request_model;
    const batch = try deliver(&t, 1, req.ticket, &.{
        .{ .call = .{ .name = "read", .arguments = "{\"path\":\"a\"}" } },
        .{ .call = .{ .name = "read", .arguments = "{\"path\":\"b\"}" } },
        .completed,
    });
    const a = batch[0].invoke_tool.ticket;
    const b = batch[1].invoke_tool.ticket;
    try testing.expectEqual(0, (try t.step(.{ .now_ms = 2, .data = .{ .tool_result = .{ .ticket = b, .value = .{ .outcome = .ok, .text = "B" } } } })).len);
    const out = try t.step(.{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = a, .value = .{ .outcome = .ok, .text = "A" } } } });
    const messages = out[0].request_model.messages;
    try testing.expectEqualStrings("A", messages[2].result.value.text);
    try testing.expectEqualStrings("B", messages[4].result.value.text);
    try testing.expect(!messages[2].result.batch_end and messages[4].result.batch_end);
}

test "history attachment references cannot escape the active Thread or reach the host" {
    const a = testing.allocator;
    var thread = core.Thread.init(a, @fromBackingInt(42));
    defer thread.deinit();
    const first = (try thread.send(1, input))[1].request_model;
    const call = (try deliver(&thread, 2, first.ticket, &.{ read, .completed }))[0].invoke_tool;
    const image = (try model.Image.inspect(gif)).?;
    const next = (try thread.step(.{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = call.ticket, .value = .{ .outcome = .ok, .image = image } } } }))[0].request_model;
    const reference = model.Event{ .call = .{ .name = "read", .arguments =
        \\{"path":"history://c3"}
    } };
    const metadata = (try deliver(&thread, 4, next.ticket, &.{ reference, .completed }))[0].request_model;
    try testing.expect(std.mem.indexOf(u8, metadata.messages[4].result.value.text, "blob://c3") != null);
    const blob = model.Event{ .call = .{ .name = "read", .arguments =
        \\{"path":"blob://c3"}
    } };
    const found = (try deliver(&thread, 5, metadata.ticket, &.{ blob, .completed }))[0].request_model;
    try testing.expectEqualSlices(u8, gif, found.messages[6].result.value.image.?.data);
    const code = try std.json.Stringify.valueAlloc(a, .{ .code = "image((await tools.read({path:'blob://c3'})).structuredContent)" }, .{});
    defer a.free(code);
    const scripted = (try deliver(&thread, 6, found.ticket, &.{ .{ .call = .{ .name = "execute", .arguments = code } }, .completed }))[0].request_model;
    try testing.expectEqualSlices(u8, gif, scripted.messages[8].result.value.image.?.data);
    var other = core.Thread.init(a, @fromBackingInt(43));
    defer other.deinit();
    const start = (try other.send(1, input))[1].request_model;
    const missing = (try deliver(&other, 2, start.ticket, &.{ blob, .completed }))[0].request_model;
    try testing.expectEqualStrings("NotFound", missing.messages[2].result.value.text);
}

test "trailing provider events invalidate the complete response before tool dispatch" {
    var thread = core.Thread.init(testing.allocator, @fromBackingInt(23));
    defer thread.deinit();
    const ticket = (try thread.send(1, input))[1].request_model.ticket;
    const effects = try deliver(&thread, 2, ticket, &.{ write, .completed, .completed });
    try testing.expectEqual(1, effects.len);
    try testing.expectEqual(.failed, effects[0].finished.outcome);
}

test "Code Mode describes enabled tool parameters without exposing unavailable tools" {
    var thread = core.Thread.init(testing.allocator, @fromBackingInt(93));
    defer thread.deinit();
    const request = (try scriptCall(&thread,
        \\const read = tools.describe("read");
        \\return [read.inputSchema.properties.limit.maximum,
        \\  tools.describe("grep").inputSchema.properties.offset.minimum,
        \\  tools.describe("shell"), tools.describe("execute"),
        \\  read.description.includes("structuredContent")];
    ))[0].request_model;
    try testing.expectEqualStrings("[2000,0,null,null,true]", request.messages[2].result.value.text);
}

test "script receives the saved output path for both success and nonzero exit" {
    for ([_]bool{ false, true }) |fails| {
        var thread = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(11), .{ .tools = .{ .shell = true } });
        defer thread.deinit();
        const call = (try scriptCall(&thread,
            \\try { return (await tools.shell({command:"fixture"})).structuredContent.outputPath }
            \\catch(e) { return e.outputPath }
        ))[0].invoke_tool;
        const resolved = try thread.step(.{ .now_ms = 12, .data = .{ .tool_result = .{
            .ticket = call.ticket,
            .value = .{ .outcome = if (fails) .failed else .ok, .exit_code = if (fails) 1 else 0, .text = "tail", .truncated = true, .output_path = "/log" },
        } } });
        try testing.expectEqualStrings("\"/log\"", resolved[0].request_model.messages[2].result.value.text);
    }
}

test "cancelling a pending result hook retains status without transferring the raw payload" {
    for ([_]bool{ false, true }) |parallel| {
        var t = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(1), .{ .after_tool_call = .all });
        defer t.deinit();
        const request = (try t.send(1, input))[1].request_model.ticket;
        const calls = try deliver(&t, 2, request, if (parallel) &.{ read, read, .completed } else &.{ read, .completed });
        const ticket = calls[0].invoke_tool.ticket;
        const value: core.Result = .{
            .outcome = .ok,
            .version = 8,
            .text = "raw",
            .output_path = "/tmp/private.log",
            .image = (try model.Image.inspect(@embedFile("codec/fixtures/red.png"))).?,
        };
        const hook = (try t.step(.{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = ticket, .value = value } } }))[0].run_after;
        try testing.expectEqualStrings("raw", hook.value.text);
        const effects = try t.cancel(4, ticket.turn);
        try testing.expectEqual(.cancelled, effects[effects.len - 1].finished.outcome);
        try testing.expectEqualDeep(core.Result{ .outcome = .ok, .version = 8 }, t.history.items[2].result.value);
        try testing.expectEqual(0, (try t.step(.{ .now_ms = 5, .data = .{ .transformed = .{ .ticket = ticket, .text = "late" } } })).len);
    }
}

test "parallel result publication can retry the same event after every allocation failure" {
    for ([_]bool{ false, true }) |cancel| {
        for (0..64) |offset| {
            var failing = std.testing.FailingAllocator.init(testing.allocator, .{});
            var t = core.Thread.initWithOptions(failing.allocator(), @fromBackingInt(1), .{ .after_tool_call = .all });
            defer t.deinit();
            const request = (try t.send(1, input))[1].request_model.ticket;
            const calls = try deliver(&t, 2, request, &.{ read, read, .completed });
            const a = calls[0].invoke_tool.ticket;
            const b = calls[1].invoke_tool.ticket;
            for ([_]core.Ticket{ b, a }) |ticket| {
                const value: core.Result = .{ .outcome = .ok, .text = "original", .output_path = "/tmp/out" };
                _ = try t.step(.{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = ticket, .value = value } } });
            }
            _ = try t.step(.{ .now_ms = 4, .data = .{ .transformed = .{ .ticket = b, .text = "second" } } });
            const event: core.Event = .{ .now_ms = 5, .data = if (cancel) .{ .cancel = a.turn } else .{ .transformed = .{ .ticket = a, .text = "first" } } };
            failing.fail_index = failing.alloc_index + offset;
            failing.resize_fail_index = failing.resize_index;
            const effects = t.step(event) catch |err| retry: {
                try testing.expectEqual(error.OutOfMemory, err);
                try testing.expectEqual(4, t.now_ms);
                try testing.expectEqual(.parallel, t.phase);
                try testing.expectEqual(1, t.history.items.len);
                try testing.expectEqual(.after, t.parallel[0].stage);
                try testing.expectEqualStrings("original", t.parallel[0].result.?.text);
                try testing.expectEqual(.done, t.parallel[1].stage);
                failing.fail_index = std.math.maxInt(usize);
                failing.resize_fail_index = std.math.maxInt(usize);
                break :retry try t.step(event);
            };
            try testing.expectEqual(5, t.history.items.len);
            try testing.expectEqualStrings(if (cancel) "" else "first", t.history.items[2].result.value.text);
            try testing.expectEqualStrings("second", t.history.items[4].result.value.text);
            if (cancel) {
                try testing.expectEqual(a, effects[0].cancel_operation);
                try testing.expectEqual(.cancelled, effects[1].finished.outcome);
            } else try testing.expect(effects[0] == .request_model);
            if (!failing.has_induced_failure) {
                try testing.expect(offset >= 2);
                break;
            }
        } else return error.FailureSweepIncomplete;
    }
}

test "failed reconfiguration rolls back every parallel script settlement before retry" {
    // Leave one glob hook pending so the test can inspect the replay journal
    // before QuickJS consumes the settlements.
    const code =
        \\const calls = Array.from({length: 31}, (_,i) => tools.read({path:String(i)}));
        \\calls.push(tools.glob({pattern:"*"}));
        \\return (await Promise.allSettled(calls)).length;
    ;
    const patch: core.Configuration = .{ .tools = .{ .read = false } };
    for (0..64) |offset| {
        var failing = testing.FailingAllocator.init(testing.allocator, .{});
        var t = core.Thread.initWithOptions(failing.allocator(), @fromBackingInt(1), .{ .before_tool_call = .all });
        defer t.deinit();
        const parent = (try scriptCall(&t, code))[0].run_hook.ticket;
        const children = try resolveHook(&t, parent, .proceed);
        try testing.expectEqual(32, children.len);
        const last = children[31].run_hook.ticket;
        // Give settlements a fresh arena so earlier parsing allocations do
        // not determine how many child allocator calls this test exercises.
        try t.batches.append(t.gpa, std.heap.ArenaAllocator.init(t.gpa));
        failing.fail_index = failing.alloc_index + offset;
        failing.resize_fail_index = failing.resize_index;
        const revoked = t.configure(6, patch) catch |err| retry: {
            try testing.expectEqual(error.OutOfMemory, err);
            try testing.expect(t.options.tools.read);
            try testing.expectEqual(0, t.config_revision);
            try testing.expectEqual(0, t.script.?.entries.items.len);
            try testing.expectEqual(0, t.script.?.bytes);
            for (t.parallel) |slot| try testing.expectEqual(.hook, slot.stage);
            failing.fail_index = std.math.maxInt(usize);
            failing.resize_fail_index = std.math.maxInt(usize);
            break :retry try t.configure(6, patch);
        };
        try testing.expectEqual(31, revoked.len);
        try testing.expectEqual(31, t.script.?.entries.items.len);
        for (t.script.?.entries.items, 0..) |entry, i| {
            try testing.expectEqual(i, entry.id);
            try testing.expectEqual(t.parallel[i].ticket, revoked[i].cancel_operation);
        }
        try testing.expectEqual(last, t.parallel[31].ticket);
        try testing.expectEqual(.hook, t.parallel[31].stage);
        if (!failing.has_induced_failure) {
            try testing.expect(offset > 1);
            break;
        }
    } else return error.FailureSweepIncomplete;
}

fn injectStep(t: *core.Thread, failing: *testing.FailingAllocator, offset: usize, event: core.Event) ![]const core.Effect {
    const ticket = t.ticket();
    const phase = t.phase;
    const time = t.now_ms;
    const history = t.history.items.len;
    const batches = t.batches.items.len;
    const script = t.script;
    const entries = if (script) |s| s.entries.items.len else 0;
    const pending = if (script) |s| s.pending else null;
    failing.fail_index = failing.alloc_index + offset;
    failing.resize_fail_index = failing.resize_index;
    const effects = t.step(event) catch |err| {
        try testing.expectEqual(error.OutOfMemory, err);
        try testing.expectEqual(ticket, t.ticket());
        try testing.expectEqual(phase, t.phase);
        try testing.expectEqual(time, t.now_ms);
        try testing.expectEqual(history, t.history.items.len);
        try testing.expectEqual(batches, t.batches.items.len);
        try testing.expectEqual(script, t.script);
        if (script) |s| {
            try testing.expectEqual(entries, s.entries.items.len);
            try testing.expectEqualDeep(pending, s.pending);
        }
        if (phase == .after) try testing.expectEqualStrings("saved", t.resumeAfter().?.run_after.value.text);
        if (phase == .model_request) try testing.expectEqual(null, t.context_state.measurement);
        if (phase == .parallel) {
            try testing.expectEqual(.done, t.parallel[0].stage);
            try testing.expectEqual(.tool, t.parallel[1].stage);
        }
        failing.fail_index = std.math.maxInt(usize);
        failing.resize_fail_index = std.math.maxInt(usize);
        return t.step(event);
    };
    try testing.expect(!failing.has_induced_failure);
    return effects;
}

test "internal history and script replay roll back the entire model batch on allocation failure" {
    const calls = [_]model.Call{
        .{ .name = "read", .arguments =
        \\{"path":"history://c1"}
        },
        .{ .name = "execute", .arguments =
        \\{"code":"const hits=await tools.history.search('typo'); return (await tools.read({path:hits.structuredContent.items[0].uri})).structuredContent.text"}
        },
    };
    for (0..256) |offset| {
        var failing = testing.FailingAllocator.init(testing.allocator, .{});
        var t = core.Thread.init(failing.allocator(), @fromBackingInt(1));
        defer t.deinit();
        const ticket = (try t.send(1, input))[1].request_model.ticket;
        const data: model.Response = .{ .calls = &calls, .usage_basis = 7, .usage = .{ .input = 32 } };
        const effects = try injectStep(&t, &failing, offset, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = data } } });
        try testing.expectEqual(1, effects.len);
        const messages = effects[0].request_model.messages;
        try testing.expectEqual(5, messages.len);
        try testing.expectEqualStrings(input.text, messages[2].result.value.text);
        try testing.expectEqualStrings("\"Fix the typo\"", messages[4].result.value.text);
        try testing.expectEqual(1, t.batches.items.len);
        try testing.expect(t.context_state.measurement != null);
        if (!failing.has_induced_failure) break;
    } else return error.FailureSweepIncomplete;
}

test "retrying a write receipt or result hook after replay allocation failure never reissues the write" {
    for ([_]bool{ false, true }) |hook| {
        for (0..256) |offset| {
            var failing = testing.FailingAllocator.init(testing.allocator, .{});
            var t = core.Thread.initWithOptions(failing.allocator(), @fromBackingInt(1), .{ .after_tool_call = if (hook) .mutations else .none });
            defer t.deinit();
            const issued = (try scriptCall(&t,
                \\await tools.write({path:"config",content:"changed",version:0});
                \\return (await tools.read({path:"config"})).structuredContent.text
            ))[0].invoke_tool;
            try testing.expect(issued.action == .write);
            const receipt: core.Event = .{ .now_ms = 11, .data = .{ .tool_result = .{ .ticket = issued.ticket, .value = .{ .outcome = .ok, .version = 1, .text = "saved" } } } };
            if (hook) _ = try t.step(receipt);
            const event = if (hook) core.Event{ .now_ms = 12, .data = .{ .transformed = .{ .ticket = issued.ticket, .text = "confirmed" } } } else receipt;
            const effects = try injectStep(&t, &failing, offset, event);
            try testing.expectEqual(1, effects.len);
            const next = effects[0].invoke_tool;
            try testing.expect(next.action == .read);
            try testing.expectEqual(1, t.script.?.entries.items.len);
            try testing.expectEqual(0, (try t.step(receipt)).len);
            if (!failing.has_induced_failure) break;
        } else return error.FailureSweepIncomplete;
    }
}

test "last parallel script receipt restores the previous delivery order on allocation failure" {
    for (0..256) |offset| {
        var failing = testing.FailingAllocator.init(testing.allocator, .{});
        var t = core.Thread.init(failing.allocator(), @fromBackingInt(1));
        defer t.deinit();
        const batch = try scriptCall(&t,
            \\const pair=await Promise.all([tools.read({path:"a"}),tools.read({path:"b"})]);
            \\return pair.map(item=>item.structuredContent.text);
        );
        const a = batch[0].invoke_tool.ticket;
        const b = batch[1].invoke_tool.ticket;
        _ = try t.step(.{ .now_ms = 11, .data = .{ .tool_result = .{ .ticket = a, .value = .{ .outcome = .ok, .text = "a" } } } });
        const effects = try injectStep(&t, &failing, offset, .{ .now_ms = 12, .data = .{ .tool_result = .{ .ticket = b, .value = .{ .outcome = .ok, .text = "b" } } } });
        try testing.expectEqualStrings("[\"a\",\"b\"]", effects[0].request_model.messages[2].result.value.text);
        if (!failing.has_induced_failure) break;
    } else return error.FailureSweepIncomplete;
}

test "Code Mode yields a complete job slice before dispatch and keeps the live VM" {
    var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
    defer t.deinit();
    const effects = try scriptCall(&t,
        \\const a=tools.read({path:"a"});
        \\for (let i=0;i<270;i++) await 0;
        \\return (await Promise.all([a,tools.read({path:"b"})])).length;
    );
    try testing.expectEqual(1, effects.len);
    const first = effects[0].schedule_timer;
    try testing.expectEqual(128, first.jobs);
    const machine = t.machine.?;
    const second = (try t.step(.{ .now_ms = 11, .data = .{ .timer_fired = first } }))[0].schedule_timer;
    try testing.expectEqual(256, second.jobs);
    try testing.expectEqual(machine, t.machine.?);
    try testing.expectEqual(0, (try t.step(.{ .now_ms = 12, .data = .{ .timer_fired = first } })).len);
    try testing.expectEqual(256, machine.jobs);
    const calls = try t.step(.{ .now_ms = 13, .data = .{ .timer_fired = second } });
    try testing.expectEqual(2, calls.len);
    try testing.expectEqualStrings("a", calls[0].invoke_tool.action.read.path);
    try testing.expectEqualStrings("b", calls[1].invoke_tool.action.read.path);
    try testing.expect(t.machine == null);
    const left = calls[0].invoke_tool.ticket;
    const right = calls[1].invoke_tool.ticket;
    for ([_]core.Ticket{ right, left }) |ticket| {
        _ = try t.step(.{ .now_ms = 14, .data = .{ .tool_result = .{ .ticket = ticket, .value = .{ .outcome = .ok } } } });
    }
    try testing.expectEqualStrings("2", t.history.items[2].result.value.text);
}

test "timer cancellation and total job exhaustion release the engine without dispatch" {
    for ([_]bool{ false, true }) |cancel| {
        var t = core.Thread.init(testing.allocator, @fromBackingInt(1));
        defer t.deinit();
        var effect = (try scriptCall(&t, "const x=tools.write({path:'x',content:'later',version:0}); while(true) await 1"))[0];
        const first = effect.schedule_timer;
        if (cancel) {
            const cancelled = try t.cancel(11, first.ticket.turn);
            try testing.expectEqual(first.ticket, cancelled[0].cancel_operation);
            try testing.expectEqual(.cancelled, cancelled[1].finished.outcome);
        } else {
            for (1..8) |slice| {
                try testing.expectEqual(128 * slice, effect.schedule_timer.jobs);
                effect = (try t.step(.{ .now_ms = 10 + slice, .data = .{ .timer_fired = effect.schedule_timer } }))[0];
            }
            try testing.expectEqualStrings("JobLimit", effect.request_model.messages[2].result.value.text);
        }
        try testing.expect(t.machine == null);
        try testing.expectEqual(0, (try t.step(.{ .now_ms = 20, .data = .{ .timer_fired = first } })).len);
    }
}

test "schema-invalid calls retain identity while valid siblings alone enter hooks" {
    var t = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(1), .{ .before_tool_call = .all, .after_tool_call = .all });
    defer t.deinit();
    const ticket = (try t.send(1, input))[1].request_model.ticket;
    const bad: model.Event = .{ .call = .{ .name = "write", .arguments = "{\"path\":\"config\",\"content\":\"discard\",\"version\":\"0\"}" } };
    const batch = try deliver(&t, 2, ticket, &.{ bad, read, bad, .completed });
    try testing.expectEqual(1, batch.len);
    const hook = batch[0].run_hook;
    try testing.expect(hook.action == .read);
    const request = (try resolveHook(&t, hook.ticket, .skip))[0].request_model;
    try testing.expectEqual(7, request.messages.len);
    for ([_]usize{ 1, 5 }) |i| {
        const call = request.messages[i].call;
        const failed = request.messages[i + 1].result;
        try testing.expectEqual(call.id, failed.id);
        try testing.expectEqualStrings("write", call.action.invalid.name);
        try testing.expectEqualStrings(bad.call.arguments, call.action.invalid.arguments);
        try testing.expectEqual(.invalid_arguments, failed.value.rejection.?);
        try testing.expect(std.mem.find(u8, failed.value.text, "ExpectedInteger") != null);
        try testing.expectEqual(i == 5, failed.batch_end);
    }
    try testing.expect(request.messages[1].call.id != request.messages[5].call.id);
    try testing.expectEqual(.skipped, request.messages[4].result.value.rejection.?);
    const corrected = (try deliver(&t, 4, request.ticket, &.{ write, .completed }))[0].run_hook;
    try testing.expect(corrected.action == .write);
}

test "flat schemas reject coercion but allow many JSON escapes in a single value" {
    var arena = std.heap.ArenaAllocator.init(testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const content: [200]u8 = @splat('\n');
    const many = try std.json.Stringify.valueAlloc(a, core.Write{ .path = "file", .version = 0, .content = &content }, .{});
    const action = try core.admitCall(a, .{ .name = "write", .arguments = many });
    try testing.expectEqual(200, action.write.content.len);
    for ([_][]const u8{ "{}", "[]", "null", "{\"path\":[97]}", "{\"path\":\"x\",\"limit\":0}", "{\"path\":\"x\",\"offset\":\"1\"}", "{\"path\":\"x\",\"extra\":true}" }) |args| {
        const rejected = try core.admitCall(a, .{ .name = "read", .arguments = args });
        try testing.expect(rejected == .invalid);
    }
    try testing.expectError(error.InvalidArguments, core.admitCall(a, .{ .name = "read", .arguments = "{\"path\":" }));
}

test "scripts catch invalid built-in and external arguments and can correct a call" {
    var t = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(1), .{ .bindings = &.{.{ .name = "fixture", .version = 1, .input_schema =
        \\{"type":"object","required":["id"],"properties":{"id":{"type":"integer"}}}
    }} });
    defer t.deinit();
    const issued = (try scriptCall(&t,
        \\for (const f of [()=>tools.read({}),()=>tools.fixture({id:"wrong"})]) {
        \\  try {await f();throw Error("accepted")} catch(e){if (!e.message.includes("Invalid arguments")) throw e}
        \\}
        \\return (await tools.fixture({id:1})).structuredContent.text
    ))[0].invoke_tool;
    try testing.expectEqualStrings("{\"id\":1}", issued.action.external.arguments);
    try testing.expectEqual(2, t.script.?.entries.items.len);
    const req = (try t.step(.{ .now_ms = 11, .data = .{ .tool_result = .{ .ticket = issued.ticket, .value = .{ .outcome = .ok, .text = "ok" } } } }))[0].request_model;
    try testing.expectEqual(3, req.messages.len);
    try testing.expectEqualStrings("\"ok\"", req.messages[2].result.value.text);
}
