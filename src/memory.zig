//! Deterministic in-memory Workspace adapter and core Thread behavior suite.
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
        .write => |w| try ws.write(gpa, w.path, w.condition, w.version, w.content),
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
const input: core.Input = .{ .id = core.InputId.fromU64(1), .text = "Fix the typo" };

/// Feed a fixed provider trace into one attempt. EOF without a terminal
/// event invalidates the whole attempt, including any complete tool arguments.
pub fn deliver(t: *core.Thread, now_ms: u64, ticket: core.Ticket, events: []const model.Event) ![]const core.Effect {
    var builder: model.Builder = .{};
    defer builder.deinit(t.gpa);
    for (events, 0..) |event, index| {
        const result = builder.push(t.gpa, event) catch |err| switch (err) {
            error.OutOfMemory => return error.OutOfMemory,
            else => return t.step(.{ .now_ms = now_ms, .data = .{ .result = .{ .model_failed = .{
                .ticket = ticket,
                .reason = .interrupted,
                .usage = builder.usage,
            } } } }),
        };
        if (result) |value| {
            if (index + 1 != events.len) break;
            return t.step(.{ .now_ms = now_ms, .data = .{ .result = .{ .model_response = .{ .ticket = ticket, .value = value } } } });
        }
    }
    return t.step(.{ .now_ms = now_ms, .data = .{ .result = .{ .model_failed = .{
        .ticket = ticket,
        .reason = .interrupted,
        .usage = builder.usage,
    } } } });
}

fn firstModel(effects: []const core.Effect) core.ModelRequestEffect {
    for (effects) |e| if (e == .model) return e.model;
    unreachable;
}

fn firstFinished(effects: []const core.Effect) @FieldType(core.PublicEvent, "turn_finished") {
    for (effects) |e| if (e == .emit and e.emit == .turn_finished) return e.emit.turn_finished;
    unreachable;
}

const v1_hex = core.FileVersion.fromU128(1).formatHex();
const read: model.Event = .{ .call = .{ .name = "read", .arguments =
    \\{"path":"config"}
} };
const edit: model.Event = .{ .call = .{ .name = "edit", .arguments = "{\"path\":\"config\",\"version\":\"" ++ v1_hex ++ "\",\"old\":\"flase\",\"new\":\"false\"}" } };
const write_create: model.Event = .{ .call = .{ .name = "write", .arguments =
    \\{"path":"config","condition":"missing","content":"created"}
} };

fn roundTrip(gpa: Allocator) !void {
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "config", "enabled=flase");
    var t = try core.Thread.init(gpa, core.ThreadId.fromU128(1));
    defer t.deinit();
    const first = firstModel(try t.prompt(1, input)).ticket;
    var effects = try deliver(&t, 2, first, &.{ read, .completed });
    for ([_][]const u8{ "enabled=flase", "enabled=false", "enabled=false" }, 0..) |expected, i| {
        const call = effects[0].tool;
        try testing.expectEqual(2 + 2 * i, call.ticket.operation.toU64());
        const value = try execute(gpa, &ws, call.action);
        try testing.expectEqual(.ok, value.outcome);
        effects = try t.step(.{ .now_ms = 2, .data = .{ .result = .{ .tool_result = .{ .ticket = call.ticket, .value = value } } } });
        const req = firstModel(effects);
        const result = req.messages[req.messages.len - 1].result;
        try testing.expectEqual(call.ticket.operation, result.id);
        try testing.expectEqualStrings(expected, result.value.text);
        effects = try deliver(&t, 2, req.ticket, switch (i) {
            0 => &.{ edit, .completed },
            1 => &.{ read, .completed },
            else => &.{ .{ .text = "Verified" }, .completed },
        });
    }
    try testing.expectEqualStrings("Verified", firstFinished(effects).text);
    try testing.expectEqual(core.Status.idle, t.status());
    try testing.expect(core.FileVersion.fromU128(2).eql((try ws.read("config")).version));
    try testing.expectEqualStrings("enabled=flase", t.history.items[2].result.value.text);
}

test "read, edit, verify and finish deterministically" {
    try roundTrip(testing.allocator);
    try roundTrip(testing.allocator);
}

test "input deduplication and steering preserve tool pairs" {
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const first = firstModel(try t.prompt(1, input)).ticket;
    try testing.expectEqual(1, (try t.prompt(1, input)).len);
    try testing.expectError(error.InputConflict, t.prompt(1, .{ .id = input.id, .text = "different" }));
    const call = (try deliver(&t, 2, first, &.{ read, .completed }))[0].tool;
    _ = try t.prompt(2, .{ .id = core.InputId.fromU64(2), .text = "Stop after reading" });
    const result: core.Delivery = .{ .now_ms = 3, .data = .{ .result = .{ .tool_result = .{ .ticket = call.ticket, .value = .{ .outcome = .ok } } } } };
    const messages = firstModel(try t.step(result)).messages;
    try testing.expectEqual(4, messages.len);
    try testing.expectEqual(call.ticket.operation, messages[2].result.id);
    try testing.expectEqualStrings("Stop after reading", messages[3].user.text);
    try testing.expectEqual(0, (try t.step(result)).len);
}

test "interruption and late events cannot dispatch edits" {
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const first = firstModel(try t.prompt(1, input)).ticket;
    const stopped = try deliver(&t, 2, first, &.{ edit, .interrupted });
    try testing.expectEqual(core.Outcome.failed, firstFinished(stopped).outcome);
    const second_eff = try t.prompt(3, .{ .id = core.InputId.fromU64(2), .text = "new" });
    const second_turn = second_eff[0].emit.input_accepted.turn;
    try testing.expectEqual(core.TurnId.fromU64(2), second_turn);
    try testing.expectEqual(0, (try deliver(&t, 2, first, &.{ edit, .completed })).len);
    try testing.expectEqual(0, (try t.cancel(4, core.TurnId.fromU64(1))).len);
    const cancelled = try t.cancel(5, second_turn);
    try testing.expectEqual(.cancelled, firstFinished(cancelled).outcome);
    try testing.expectEqual(.idle, t.status());
}

test "cancelling an edit waits for its real outcome and skips the rest of the batch" {
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const first = firstModel(try t.prompt(1, input)).ticket;
    const call = (try deliver(&t, 2, first, &.{ edit, read, .completed }))[0].tool;
    try testing.expectEqual(call.ticket, (try t.cancel(3, core.TurnId.fromU64(1)))[0].cancel);
    try testing.expectEqual(.waiting, t.status());
    try testing.expectEqual(0, (try t.cancel(4, core.TurnId.fromU64(1))).len);
    const done = try t.step(.{ .now_ms = 5, .data = .{ .result = .{ .tool_result = .{ .ticket = call.ticket, .value = .{ .outcome = .ok } } } } });
    try testing.expectEqual(.cancelled, firstFinished(done).outcome);
    try testing.expectEqual(.ok, t.history.items[2].result.value.outcome);
    try testing.expectEqual(.cancelled, t.history.items[4].result.value.outcome);
}

test "malformed argument JSON invalidates the whole response before any edit" {
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const first = firstModel(try t.prompt(0, input)).ticket;
    const bad: model.Event = .{ .call = .{ .name = "read", .arguments = "{" } };
    const ended = try deliver(&t, 2, first, &.{ edit, bad, .completed });
    try testing.expectEqual(.failed, firstFinished(ended).outcome);
    try testing.expectEqual(1, t.history.items.len);
    try testing.expectEqual(.idle, t.status());
}

test "a stale workspace version cannot overwrite a concurrent change" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "config", "enabled=flase");
    try ws.put(gpa, "config", "enabled=true");
    var t = try core.Thread.init(gpa, core.ThreadId.fromU128(1));
    defer t.deinit();
    const first = firstModel(try t.prompt(0, input)).ticket;
    const call = (try deliver(&t, 2, first, &.{ edit, .completed }))[0].tool;
    const result = try execute(gpa, &ws, call.action);
    try testing.expectEqual(.failed, result.outcome);
    try testing.expectEqualStrings("VersionConflict", result.text);
    try testing.expectEqualStrings("enabled=true", (try ws.read("config")).text);
}

test "read edit verify releases memory at every allocation failure" {
    try testing.checkAllAllocationFailures(testing.allocator, roundTrip, .{});
}

test "EOF without a terminal signal never releases a tool call" {
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const first = firstModel(try t.prompt(0, input)).ticket;
    const ended = try deliver(&t, 1, first, &.{edit});
    try testing.expectEqual(.failed, firstFinished(ended).outcome);
    try testing.expectEqual(1, t.history.items.len);
}

test "fuzz fragmented edit arguments through stream and schema validation" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
            defer t.deinit();
            var bytes: [1024]u8 = undefined;
            const n = smith.slice(&bytes);
            const first = firstModel(try t.prompt(0, input)).ticket;
            const effects = try deliver(&t, 1, first, &.{
                .{ .call = .{ .name = "edit", .arguments = bytes[0 .. n / 2] } },
                .{ .arguments = bytes[n / 2 .. n] },
                .completed,
            });
            switch (effects[0]) {
                .tool => |call| try testing.expect(call.action == .edit),
                .model => |req| try testing.expectEqual(.invalid_arguments, req.messages[2].result.value.rejection.?),
                .emit => |em| try testing.expect(em == .turn_finished and em.turn_finished.outcome == .failed),
                else => return error.UnexpectedEffect,
            }
        }
    }.check, .{});
}

fn resolveHook(t: *core.Thread, ticket: core.Ticket, outcome: core.HookOutcome) ![]const core.Effect {
    return t.step(.{ .now_ms = 3, .data = .{ .result = .{ .hook_resolved = .{ .ticket = ticket, .outcome = outcome } } } });
}

test "a hook result is bound to one attempt and cannot be resolved by a tool result" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    var t = try core.Thread.initWithOptions(gpa, core.ThreadId.fromU128(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const first = firstModel(try t.prompt(0, input)).ticket;
    const hook = (try deliver(&t, 1, first, &.{ write_create, read, .completed }))[0].hook.call;
    try testing.expectEqualStrings("created", hook.action.write.content);
    var wrong = hook.ticket;
    wrong.attempt += 1;
    try testing.expectEqual(0, (try resolveHook(&t, wrong, .proceed)).len);
    try testing.expectEqual(0, (try t.step(.{ .now_ms = 3, .data = .{ .result = .{ .tool_result = .{
        .ticket = hook.ticket,
        .value = .{ .outcome = .ok },
    } } } })).len);
    try testing.expectEqual(.waiting, t.status());
    const dispatched = (try resolveHook(&t, hook.ticket, .proceed))[0].tool;
    try testing.expectEqual(0, (try resolveHook(&t, hook.ticket, .proceed)).len);
    const value = try execute(gpa, &ws, dispatched.action);
    try testing.expectEqual(.ok, value.outcome);
    try testing.expect(core.FileVersion.fromU128(1).eql(value.version.?));
    const next = (try t.step(.{ .now_ms = 4, .data = .{ .result = .{ .tool_result = .{
        .ticket = dispatched.ticket,
        .value = value,
    } } } }))[0].hook.call;
    try testing.expect(next.action == .read);
    try testing.expectEqual(0, (try resolveHook(&t, hook.ticket, .proceed)).len);
    const request = firstModel(try resolveHook(&t, next.ticket, .skip));
    try testing.expectEqual(.skipped, request.messages[4].result.value.rejection.?);
    try testing.expectEqualStrings("created", (try ws.read("config")).text);
}

test "a delayed hook cannot overwrite a file created during the wait" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    var t = try core.Thread.initWithOptions(gpa, core.ThreadId.fromU128(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const first = firstModel(try t.prompt(0, input)).ticket;
    const hook = (try deliver(&t, 1, first, &.{ write_create, .completed }))[0].hook.call;
    try ws.put(gpa, "config", "concurrent");
    const dispatched = (try resolveHook(&t, hook.ticket, .proceed))[0].tool;
    const value = try execute(gpa, &ws, dispatched.action);
    try testing.expectEqual(.failed, value.outcome);
    try testing.expectEqualStrings("VersionConflict", value.text);
    try testing.expectEqualStrings("concurrent", (try ws.read("config")).text);
}

test "revocation invalidates pending before-hook immediately" {
    var t = try core.Thread.initWithOptions(testing.allocator, core.ThreadId.fromU128(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const first = firstModel(try t.prompt(0, input)).ticket;
    const hook = (try deliver(&t, 1, first, &.{ edit, .completed }))[0].hook.call;
    const effects = try t.configure(3, .{ .tools = .{ .edit = false, .write = false } });
    try testing.expectEqual(hook.ticket, effects[0].cancel);
    try testing.expectEqual(0, (try resolveHook(&t, hook.ticket, .proceed)).len);
}

test "hook failure and cancellation never fall through to dispatch" {
    var t = try core.Thread.initWithOptions(testing.allocator, core.ThreadId.fromU128(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const first = firstModel(try t.prompt(0, input)).ticket;
    const hook = (try deliver(&t, 1, first, &.{ read, edit, .completed }))[0].hook.call;
    const next = (try resolveHook(&t, hook.ticket, .failed))[0].hook.call;
    try testing.expectEqual(.hook_failed, t.history.items[2].result.value.rejection.?);
    const effects = try t.cancel(4, core.TurnId.fromU64(1));
    try testing.expectEqual(next.ticket, effects[0].cancel);
    try testing.expectEqual(.cancelled, firstFinished(effects).outcome);
    try testing.expectEqual(.idle, t.status());
    try testing.expectEqual(0, (try resolveHook(&t, next.ticket, .proceed)).len);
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
    try testing.expect(page.version.?.eql(last.version.?));
    try testing.expectEqualStrings("third", last.text);
    try testing.expect(last.next_offset == null);
}

test "glob and grep respect the same admission pipeline as file tools" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "src/test.zig", "const answer = 42;");
    var t = try core.Thread.initWithOptions(gpa, core.ThreadId.fromU128(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const first = firstModel(try t.prompt(0, input)).ticket;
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
    const tickets = [_]core.Ticket{ effects[1].hook.call.ticket, effects[0].hook.call.ticket };
    for ([_][]const u8{ "answer = 42;", "src/test.zig" }, tickets) |expected, ticket| {
        const call = (try resolveHook(&t, ticket, .proceed))[0].tool;
        const result = try execute(gpa, &ws, call.action);
        try testing.expectEqual(.ok, result.outcome);
        try testing.expect(std.mem.find(u8, result.text, expected) != null);
        effects = try t.step(.{ .now_ms = 4, .data = .{ .result = .{ .tool_result = .{ .ticket = call.ticket, .value = result } } } });
    }
    try testing.expectEqual(5, firstModel(effects).messages.len);
    try testing.expect(std.mem.find(u8, t.history.items[2].result.value.text, "answer") == null);
}

test "shell is opt-in and cancellation after dispatch needs reconciliation" {
    const command: model.Event = .{ .call = .{ .name = "shell", .arguments =
        \\{"command":"printf ok","timeoutMs":500}
    } };
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const first = firstModel(try t.prompt(0, input)).ticket;
    const next = firstModel(try deliver(&t, 1, first, &.{ command, .completed }));
    try testing.expect(!next.tools.shell);
    try testing.expectEqual(.disabled, next.messages[2].result.value.rejection.?);
    var host = try core.Thread.initWithOptions(testing.allocator, core.ThreadId.fromU128(2), .{
        .before_tool_call = .all,
        .workspace = .{ .shell = true },
        .tools = .{ .shell = true },
    });
    defer host.deinit();
    const enabled = firstModel(try host.prompt(0, input)).ticket;
    const hook = (try deliver(&host, 1, enabled, &.{ command, .completed }))[0].hook.call;
    const call = (try resolveHook(&host, hook.ticket, .proceed))[0].tool;
    try testing.expectEqual(500, call.action.shell.timeoutMs);
    _ = try host.cancel(4, core.TurnId.fromU64(1));
    try testing.expectEqual(.waiting, host.status());
}

const gif = "GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff" ++
    "\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b";

fn imageRoundTrip(gpa: Allocator) !void {
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "config", gif);
    var t = try core.Thread.initWithOptions(gpa, core.ThreadId.fromU128(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const ticket = firstModel(try t.prompt(0, input)).ticket;
    const hook = (try deliver(&t, 1, ticket, &.{ read, .completed }))[0].hook.call;
    const invocation = (try resolveHook(&t, hook.ticket, .proceed))[0].tool;
    const value = try execute(gpa, &ws, invocation.action);
    try testing.expectEqualStrings("image/gif", value.image.?.format.mimeType());
    const effects = try t.step(.{ .now_ms = 4, .data = .{ .result = .{ .tool_result = .{ .ticket = invocation.ticket, .value = value } } } });
    try ws.put(gpa, "config", "replacement");
    const recorded = firstModel(effects).messages[2].result;
    try testing.expectEqual(invocation.ticket.operation, recorded.id);
    try testing.expect(core.FileVersion.fromU128(1).eql(recorded.value.version.?));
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
    var t = try core.Thread.initWithOptions(gpa, core.ThreadId.fromU128(1), .{
        .model = .{ .capabilities = .{ .image_input = false } },
    });
    defer t.deinit();
    const first = firstModel(try t.prompt(0, input)).ticket;
    const call = (try deliver(&t, 1, first, &.{ read, .completed }))[0].tool;
    const value = try execute(gpa, &ws, call.action);
    const effects = try t.step(.{ .now_ms = 2, .data = .{ .result = .{ .tool_result = .{ .ticket = call.ticket, .value = value } } } });
    const result = firstModel(effects).messages[2].result.value;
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
        try testing.expect(original.version.eql(result.version.?));
        try testing.expectEqualSlices(u8, source, (try ws.read("picture")).text);
    }
}

fn scriptCall(t: *core.Thread, code: []const u8) ![]const core.Effect {
    const ticket = firstModel(try t.prompt(0, input)).ticket;
    const args = try std.json.Stringify.valueAlloc(t.gpa, .{ .code = code }, .{});
    defer t.gpa.free(args);
    return deliver(t, 10, ticket, &.{ .{ .call = .{ .name = "execute", .arguments = args } }, .completed });
}

test "Code Mode admits every child, replays one write and pairs only its parent" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    var t = try core.Thread.initWithOptions(gpa, core.ThreadId.fromU128(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const code =
        \\const path = String(Date.now()) + Math.random();
        \\await tools.write({path, condition:"missing", content:"once"});
        \\const file = await tools.read({path});
        \\return file.structuredContent.text;
    ;
    const parent = (try scriptCall(&t, code))[0].hook.call;
    try testing.expect(parent.parent == null);
    var effects = try resolveHook(&t, parent.ticket, .proceed);
    for (0..2) |i| {
        const hook = effects[0].hook.call;
        try testing.expectEqual(parent.ticket.operation, hook.parent.?);
        try testing.expect(if (i == 0) hook.action == .write else hook.action == .read);
        const call = (try resolveHook(&t, hook.ticket, .proceed))[0].tool;
        const value = try execute(gpa, &ws, call.action);
        try testing.expectEqual(.ok, value.outcome);
        try testing.expect(core.FileVersion.fromU128(1).eql(value.version.?));
        effects = try t.step(.{ .now_ms = 100 + i, .data = .{ .result = .{ .tool_result = .{ .ticket = call.ticket, .value = value } } } });
    }
    const messages = firstModel(effects).messages;
    try testing.expectEqual(3, messages.len);
    try testing.expectEqual(parent.ticket.operation, messages[2].result.id);
    try testing.expectEqualStrings("\"once\"", messages[2].result.value.text);
    try testing.expectEqual(1, ws.files.count());
}

test "script catches a skipped child without leaking it as a direct model call" {
    var t = try core.Thread.initWithOptions(testing.allocator, core.ThreadId.fromU128(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const parent = (try scriptCall(&t, "try { await tools.read({path:'a'}) } catch(e) {return e.message}"))[0].hook.call;
    const child = (try resolveHook(&t, parent.ticket, .proceed))[0].hook.call;
    const req = firstModel(try resolveHook(&t, child.ticket, .skip));
    try testing.expectEqualStrings("\"skipped\"", req.messages[2].result.value.text);
    try testing.expectEqual(0, (try resolveHook(&t, child.ticket, .proceed)).len);
}

test "external registration is callable only through Code Mode" {
    var t = try core.Thread.initWithOptions(testing.allocator, core.ThreadId.fromU128(1), .{ .external = &.{"repo.lookup"} });
    defer t.deinit();
    const call = (try scriptCall(&t, "const r = await tools['repo.lookup']({q:3}); return r.structuredContent.text;"))[0].tool;
    try testing.expectEqualStrings("repo.lookup", call.action.external.name);
    try testing.expectEqualStrings("{\"q\":3}", call.action.external.arguments);
    const req = firstModel(try t.step(.{ .now_ms = 100, .data = .{ .result = .{ .tool_result = .{ .ticket = call.ticket, .value = .{ .outcome = .ok, .text = "found" } } } } }));
    try testing.expectEqualStrings("\"found\"", req.messages[2].result.value.text);
    const out = try deliver(&t, 101, req.ticket, &.{ .{ .call = .{ .name = "external", .arguments = "{}" } }, .completed });
    try testing.expectEqual(.failed, firstFinished(out).outcome);
}

test "cancel during a script mutation waits and cannot run the following child" {
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const call = (try scriptCall(&t, "await tools.write({path:'p',condition:'missing',content:'once'});await tools.read({path:'p'});"))[0].tool;
    try testing.expectEqual(1, (try t.cancel(20, core.TurnId.fromU64(1))).len);
    try testing.expectEqual(.waiting, t.status());
    const out = try t.step(.{ .now_ms = 21, .data = .{ .result = .{ .tool_result = .{ .ticket = call.ticket, .value = .{ .outcome = .ok } } } } });
    try testing.expectEqual(.cancelled, firstFinished(out).outcome);
    try testing.expectEqual(call.parent.?, t.history.items[2].result.id);
    try testing.expectEqual(.idle, t.status());
}

test "scripts cannot dispatch recursively, hang, or abandon queued writes" {
    for ([_][]const u8{
        "await tools.execute({code:'return 0'})",
        "for(;;){}",
        "await new Promise(()=>{})",
        "tools.write({path:'a',condition:'missing',content:'x'});return 1",
    }) |code| {
        var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
        defer t.deinit();
        const req = firstModel(try scriptCall(&t, code));
        try testing.expectEqual(.failed, req.messages[2].result.value.outcome);
    }
}

test "parallel scripted reads deliver in completion order and keep Promise.all order" {
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const batch = try scriptCall(&t,
        \\const a=tools.read({path:"a"}),b=tools.read({path:"b"});
        \\const first=await Promise.race([a,b]);
        \\return [first.structuredContent.text,...(await Promise.all([a,b])).map(r=>r.structuredContent.text)]
    );
    try testing.expectEqual(2, batch.len);
    const a = batch[0].tool.ticket;
    const b = batch[1].tool.ticket;
    const finished: core.Delivery = .{ .now_ms = 2, .data = .{ .result = .{ .tool_result = .{ .ticket = b, .value = .{ .outcome = .ok, .text = "B" } } } } };
    try testing.expectEqual(0, (try t.step(finished)).len);
    try testing.expectEqual(0, (try t.step(finished)).len);
    const out = try t.step(.{ .now_ms = 3, .data = .{ .result = .{ .tool_result = .{ .ticket = a, .value = .{ .outcome = .ok, .text = "A" } } } } });
    try testing.expectEqualStrings("[\"B\",\"A\",\"B\"]", firstModel(out).messages[2].result.value.text);
}

test "history search and read stay inside the active Thread" {
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const response = firstModel(try scriptCall(&t,
        \\const hits=await tools.history.search("typo");
        \\const original=await tools.read({path:hits.structuredContent.items[0].uri});
        \\return original.structuredContent.text
    ));
    try testing.expectEqualStrings("\"Fix the typo\"", response.messages[2].result.value.text);
}

test "rewritten child arguments require a new hook attempt and replay the original request" {
    var t = try core.Thread.initWithOptions(testing.allocator, core.ThreadId.fromU128(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const parent = (try scriptCall(&t, "return (await tools.read({path:'a'})).structuredContent.text"))[0].hook.call;
    const original = (try resolveHook(&t, parent.ticket, .proceed))[0].hook.call;
    var change: core.Delivery = .{ .now_ms = 11, .data = .{ .result = .{ .hook_resolved = .{ .ticket = original.ticket, .outcome = .proceed, .arguments = "{\"path\":\"\"}" } } } };
    try testing.expectError(error.InvalidPath, t.step(change));
    change.data.result.hook_resolved.arguments = "{\"path\":\"b\"}";
    const replacement = (try t.step(change))[0].hook.call;
    try testing.expectEqualStrings("b", replacement.action.read.path);
    try testing.expectEqual(0, (try resolveHook(&t, original.ticket, .proceed)).len);
    const dispatched = (try resolveHook(&t, replacement.ticket, .proceed))[0].tool;
    try testing.expectEqualStrings("b", dispatched.action.read.path);
    const out = try t.step(.{ .now_ms = 12, .data = .{ .result = .{ .tool_result = .{ .ticket = dispatched.ticket, .value = .{ .outcome = .ok, .text = "B" } } } } });
    try testing.expectEqualStrings("\"B\"", firstModel(out).messages[2].result.value.text);
}

test "out of order direct results enter history in declaration order" {
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const req = firstModel(try t.prompt(0, input));
    const batch = try deliver(&t, 1, req.ticket, &.{
        .{ .call = .{ .name = "read", .arguments = "{\"path\":\"a\"}" } },
        .{ .call = .{ .name = "read", .arguments = "{\"path\":\"b\"}" } },
        .completed,
    });
    const a = batch[0].tool.ticket;
    const b = batch[1].tool.ticket;
    try testing.expectEqual(0, (try t.step(.{ .now_ms = 2, .data = .{ .result = .{ .tool_result = .{ .ticket = b, .value = .{ .outcome = .ok, .text = "B" } } } } })).len);
    const out = firstModel(try t.step(.{ .now_ms = 3, .data = .{ .result = .{ .tool_result = .{ .ticket = a, .value = .{ .outcome = .ok, .text = "A" } } } } }));
    try testing.expectEqualStrings("A", out.messages[2].result.value.text);
    try testing.expectEqualStrings("B", out.messages[4].result.value.text);
}

test "a disabled child stops a script before any parallel calls are issued" {
    var t = try core.Thread.initWithOptions(testing.allocator, core.ThreadId.fromU128(1), .{});
    defer t.deinit();
    const first = (try scriptCall(&t,
        \\await tools.read({path:"first"});
        \\return await Promise.all([tools.read({path:"second"}),tools.read({path:"third"})]);
    ))[0].tool;
    t.active_tools.read = false;
    const next = try t.step(.{ .now_ms = 12, .data = .{ .result = .{ .tool_result = .{ .ticket = first.ticket, .value = .{ .outcome = .ok } } } } });
    const messages = firstModel(next).messages;
    try testing.expectEqualStrings("ToolDisabled", messages[messages.len - 1].result.value.text);
    try testing.expectEqual(0, t.parallel.len);
}

test "direct history reads settle locally even beside host reads" {
    const history_read = model.Event{ .call = .{ .name = "read", .arguments =
        \\{"path":"history://1"}
    } };
    for ([_]bool{ false, true }) |mixed| {
        var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
        defer t.deinit();
        const first = firstModel(try t.prompt(0, input)).ticket;
        var effects = try deliver(&t, 1, first, if (mixed) &.{ history_read, read, history_read, .completed } else &.{ history_read, .completed });
        if (mixed) {
            try testing.expectEqual(1, effects.len);
            try testing.expect(effects[0] == .tool);
            try testing.expectEqualStrings("config", effects[0].tool.action.read.path);
            effects = try t.step(.{ .now_ms = 2, .data = .{ .result = .{ .tool_result = .{ .ticket = effects[0].tool.ticket, .value = .{ .outcome = .ok, .text = "file" } } } } });
        }
        try testing.expectEqual(1, effects.len);
        try testing.expect(effects[0] == .model);
        const messages = effects[0].model.messages;
        try testing.expectEqual(@as(usize, if (mixed) 7 else 3), messages.len);
        for (1..messages.len / 2 + 1) |i| {
            const call = messages[2 * i - 1].call;
            const result = messages[2 * i].result;
            try testing.expectEqual(call.id, result.id);
            try testing.expectEqualStrings(if (i == 2) "file" else input.text, result.value.text);
            try testing.expectEqual(2 * i + 1 == messages.len, result.batch_end);
        }
    }
}

test "Code Mode drains a full sequence of local reads in one step" {
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const effects = try scriptCall(&t,
        \\let text;
        \\for(let i=0;i<32;i++) text=(await tools.read({path:"history://1"})).structuredContent.text;
        \\return text;
    );
    try testing.expectEqual(1, effects.len);
    try testing.expect(effects[0] == .model);
    try testing.expectEqualStrings("\"Fix the typo\"", effects[0].model.messages[2].result.value.text);
}

test "a direct history read passes its local result through both hooks" {
    var t = try core.Thread.initWithOptions(testing.allocator, core.ThreadId.fromU128(1), .{ .before_tool_call = .all, .after_tool_call = .all });
    defer t.deinit();
    const req = firstModel(try t.prompt(0, input));
    const before = (try deliver(&t, 1, req.ticket, &.{
        .{ .call = .{ .name = "read", .arguments = "{\"path\":\"history://1\"}" } },
        .completed,
    }))[0].hook;
    try testing.expectEqual(.before, before.stage);
    const after = (try resolveHook(&t, before.call.ticket, .proceed))[0].hook;
    try testing.expectEqual(.after, after.stage);
    try testing.expectEqual(before.call.ticket, after.call.ticket);
    try testing.expectEqualStrings(input.text, after.actual.?.text);
    const next = firstModel(try t.step(.{ .now_ms = 20, .data = .{ .result = .{ .transformed = .{ .ticket = after.call.ticket, .text = "redacted" } } } }));
    try testing.expectEqualStrings("redacted", next.messages[2].result.value.text);
}

test "parallel cancellation retains completed siblings and rejects late results" {
    var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
    defer t.deinit();
    const req = firstModel(try t.prompt(0, input));
    const batch = try deliver(&t, 1, req.ticket, &.{ read, read, .completed });
    const first = batch[0].tool.ticket;
    const second = batch[1].tool.ticket;
    _ = try t.step(.{ .now_ms = 2, .data = .{ .result = .{ .tool_result = .{ .ticket = second, .value = .{ .outcome = .ok, .text = "done" } } } } });
    _ = try t.prompt(3, .{ .id = core.InputId.fromU64(2), .text = "pending" });
    const out = try t.cancel(4, core.TurnId.fromU64(1));
    try testing.expectEqual(2, out.len);
    try testing.expectEqual(first, out[0].cancel);
    const finished = firstFinished(out);
    try testing.expectEqual(.cancelled, finished.outcome);
    try testing.expectEqualSlices(core.InputId, &.{core.InputId.fromU64(2)}, finished.unprocessed);
    try testing.expectEqual(.cancelled, t.history.items[2].result.value.outcome);
    try testing.expectEqualStrings("done", t.history.items[4].result.value.text);
    try testing.expect(t.locations.items[4].seq.value < t.locations.items[2].seq.value);
    const late = try t.step(.{ .now_ms = 5, .data = .{ .result = .{ .tool_result = .{ .ticket = first, .value = .{ .outcome = .ok } } } } });
    try testing.expectEqual(0, late.len);
    try testing.expectEqual(.idle, t.status());
}

test "revoking the last parallel hooks continues the model request exactly once" {
    var t = try core.Thread.initWithOptions(testing.allocator, core.ThreadId.fromU128(1), .{ .before_tool_call = .all });
    defer t.deinit();
    const req = firstModel(try t.prompt(0, input));
    const batch = try deliver(&t, 1, req.ticket, &.{ read, read, .completed });
    const first = batch[0].hook.call.ticket;
    const second = batch[1].hook.call.ticket;
    const out = try t.configure(2, .{ .tools = .{ .read = false } });
    try testing.expectEqual(4, out.len);
    try testing.expectEqual(first, out[0].cancel);
    try testing.expectEqual(second, out[1].cancel);
    const next = firstModel(out);
    try testing.expectEqual(.disabled, next.messages[2].result.value.rejection.?);
    try testing.expectEqual(.disabled, next.messages[4].result.value.rejection.?);
    try testing.expectEqual(0, (try resolveHook(&t, second, .proceed)).len);
}

test "model retry allows five waits and respects the per-wait server limit" {
    for ([_]u64{ 0, 60_000, 60_001 }) |minimum| {
        var t = try core.Thread.init(testing.allocator, core.ThreadId.fromU128(1));
        defer t.deinit();
        var now: u64 = 1;
        var ticket = firstModel(try t.prompt(now, input)).ticket;
        for ([_]u64{ 2_000, 4_000, 8_000, 16_000, 32_000, 0 }) |delay| {
            const effects = try t.step(.{ .now_ms = now, .data = .{ .result = .{ .model_failed = .{
                .ticket = ticket,
                .reason = .rate_limit,
                .retry_after_ms = minimum,
            } } } });
            if (delay == 0 or minimum > 60_000) {
                try testing.expectEqual(core.Outcome.failed, firstFinished(effects).outcome);
                break;
            }
            const timer = for (effects) |effect| {
                if (effect == .timer) break effect.timer;
            } else return error.MissingRetryTimer;
            now += @max(delay, minimum);
            try testing.expectEqual(now, timer.due_ms);
            ticket = firstModel(try t.step(.{ .now_ms = now, .data = .{ .result = .{ .timer_fired = timer } } })).ticket;
        }
    }
}
