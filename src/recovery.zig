const std = @import("std");
const testing = std.testing;
const core = @import("thread.zig");
const Journal = @import("journal.zig").Journal;
const id: core.ThreadId = @fromBackingInt(711);
const gpa = testing.allocator;
const restart: core.Event = .{ .now_ms = 4, .data = .resume_pending };

fn script(j: *Journal, t: *core.Thread, source: []const u8) ![]const core.Effect {
    const req = (try j.step(t, .{ .now_ms = 1, .data = .{ .input = .{ .id = @fromBackingInt(1), .text = "Run" } } }, .none))[1].request_model;
    const args = try std.json.Stringify.valueAlloc(gpa, .{ .code = source }, .{});
    defer gpa.free(args);
    return j.step(t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = req.ticket, .value = .{ .calls = &.{.{ .name = "execute", .arguments = args }} } } } }, .none);
}

fn result(ticket: core.Ticket, text: []const u8) core.Event {
    return .{ .now_ms = 5, .data = .{ .tool_result = .{ .ticket = ticket, .value = .{ .outcome = .ok, .text = text } } } };
}

test "disk restart retries only the missing parallel read and preserves the race winner" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var old: core.Ticket = undefined;
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, id);
        defer j.deinit(gpa);
        var t = core.Thread.init(gpa, id);
        defer t.deinit();
        const batch = try script(&j, &t,
            \\const a=tools.read({path:"a"}),b=tools.read({path:"b"});
            \\const first=await Promise.race([a,b]);
            \\return [first.structuredContent.text,...(await Promise.all([a,b])).map(r=>r.structuredContent.text)]
        );
        try testing.expectEqual(2, batch.len);
        old = batch[0].invoke_tool.ticket;
        const b = batch[1].invoke_tool.ticket;
        try testing.expectError(error.OutcomeUnknown, j.step(&t, result(b, "B"), .lost_ack));
    }
    var j = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j.deinit(gpa);
    var t = try j.restoreWindow(gpa, .{});
    defer t.deinit();
    const resumed = try j.step(&t, restart, .none);
    try testing.expectEqual(1, resumed.len);
    const retry = resumed[0].invoke_tool;
    try testing.expectEqualStrings("a", retry.action.read.path);
    try testing.expectEqual(old.operation, retry.ticket.operation);
    try testing.expectEqual(old.attempt + 1, retry.ticket.attempt);
    try testing.expectEqual(0, (try j.step(&t, restart, .none)).len);
    try testing.expectEqual(0, (try j.step(&t, result(old, "stale"), .none)).len);
    const out = try j.step(&t, result(retry.ticket, "A"), .none);
    try testing.expectEqualStrings("[\"B\",\"A\",\"B\"]", out[0].request_model.messages[2].result.value.text);
}

test "an uncertain script mutation cannot be retried by resume" {
    var j = Journal.init(id);
    defer j.deinit(gpa);
    var t = core.Thread.init(gpa, id);
    defer t.deinit();
    const write = (try script(&j, &t, "await tools.write({path:'a',version:0,content:'value'})"))[0].invoke_tool;
    var recovered = try j.restore(gpa, .{});
    defer recovered.deinit();
    try testing.expectEqual(0, (try j.step(&recovered, restart, .none)).len);
    try testing.expectEqual(write.ticket, recovered.pending().?.ticket);
    const out = try j.step(&recovered, result(write.ticket, "saved"), .none);
    try testing.expect(out[0] == .request_model);
}

test "script attachment and frozen external version survive a disk restart" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    const opts: core.Options = .{ .bindings = &.{.{ .name = "host.label", .version = 7 }} };
    const bytes = @embedFile("codec/fixtures/red.png");
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, id);
        defer j.deinit(gpa);
        var t = core.Thread.initWithOptions(gpa, id, opts);
        defer t.deinit();
        const read = (try script(&j, &t, "image((await tools.read({path:'p'})).structuredContent);await tools['host.label']({})"))[0].invoke_tool;
        var event = result(read.ticket, "");
        event.data.tool_result.value.image = (try @import("model.zig").Image.inspect(bytes)).?;
        const next = (try j.step(&t, event, .none))[0].invoke_tool;
        try testing.expectEqual(7, next.action.external.version);
    }
    var j = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j.deinit(gpa);
    try testing.expectError(error.BindingMismatch, j.restore(gpa, .{ .bindings = &.{.{ .name = "host.label", .version = 8 }} }));
    var t = try j.restore(gpa, opts);
    defer t.deinit();
    try testing.expectEqual(0, (try j.step(&t, restart, .none)).len);
    const out = try j.step(&t, result(t.pending().?.ticket, "label"), .none);
    try testing.expectEqualSlices(u8, bytes, out[0].request_model.messages[2].result.value.image.?.data);
}
