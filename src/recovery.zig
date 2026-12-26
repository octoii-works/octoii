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

test "an unavailable external binding preserves the pending child hook and completed read" {
    var j = Journal.init(id);
    defer j.deinit(gpa);
    const opts: core.Options = .{ .before_tool_call = .mutations, .bindings = &.{.{ .name = "host.label", .version = 7 }} };
    var hook: core.Ticket = undefined;
    {
        var t = core.Thread.initWithOptions(gpa, id, opts);
        defer t.deinit();
        const read = (try script(&j, &t,
            \\const data = await tools.read({path:'p'});
            \\await tools['host.label']({});
            \\return data.structuredContent.text;
        ))[0].invoke_tool;
        hook = (try j.step(&t, result(read.ticket, "original"), .none))[0].run_hook.ticket;
    }
    const rev = j.revision();
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    for (0..2) |_| {
        try testing.expectError(error.BindingMismatch, j.restoreWindow(gpa, .{ .before_tool_call = .mutations }));
        const saved = try j.restoreRequirements(arena.allocator());
        try testing.expectEqual(.hook, saved.phase);
        try testing.expectEqual(1, saved.options.bindings.len);
        try testing.expectEqualStrings("host.label", saved.options.bindings[0].name);
        try testing.expectEqual(7, saved.options.bindings[0].version);
        try testing.expectEqual(rev, j.revision());
    }
    var t = try j.restoreWindow(gpa, opts);
    defer t.deinit();
    const pending = try j.step(&t, restart, .none);
    try testing.expectEqual(1, pending.len);
    try testing.expectEqual(hook, pending[0].run_hook.ticket);
    const dispatch = try j.step(&t, .{ .now_ms = 5, .data = .{ .hook_resolved = .{ .ticket = hook, .outcome = .proceed } } }, .none);
    try testing.expectEqual(1, dispatch.len);
    const call = dispatch[0].invoke_tool;
    try testing.expectEqual(7, call.action.external.version);
    const done = try j.step(&t, result(call.ticket, "ok"), .none);
    try testing.expectEqualStrings("\"original\"", done[0].request_model.messages[2].result.value.text);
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

test "a dispatched edit survives loss of the process before publication of its result" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const Workspace = @import("native.zig").Workspace;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const ws: Workspace = .{ .arena = arena.allocator(), .root = tmp.dir, .io = testing.io };
    const opts: core.Options = .{ .before_tool_call = .mutations };
    try tmp.dir.writeFile(testing.io, .{ .sub_path = "note", .data = "before" });
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, id);
        defer j.deinit(gpa);
        var t = core.Thread.initWithOptions(gpa, id, opts);
        defer t.deinit();
        const code = try std.fmt.allocPrint(arena.allocator(), "await tools.edit({{path:'note',version:{d},old:'before',new:'after'}})", .{(try ws.read("note")).version});
        const hook = (try script(&j, &t, code))[0].run_hook;
        j.evidence.expected_file = .{ .ticket = hook.ticket, .digest = try ws.expected(hook.action) };
        const call = (try j.step(&t, .{ .now_ms = 3, .data = .{ .hook_resolved = .{ .ticket = hook.ticket, .outcome = .proceed } } }, .none))[0].invoke_tool;
        try testing.expectEqual(.ok, (try ws.execute(call.action)).outcome);
    }
    var j = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j.deinit(gpa);
    var t = try j.restore(gpa, opts);
    defer t.deinit();
    try testing.expectEqual(0, (try j.step(&t, restart, .none)).len);
    const evidence = j.evidence.expected_file.?;
    const pending = t.pending().?;
    try testing.expectEqual(pending.ticket, evidence.ticket);
    const observed = try ws.reconcile(pending.action, evidence.digest);
    try testing.expectEqualStrings("after", (try ws.read("note")).text);
    const next = try j.step(&t, .{ .now_ms = 5, .data = .{ .tool_result = .{ .ticket = pending.ticket, .value = observed } } }, .none);
    try testing.expect(next[0] == .request_model);
    try tmp.dir.writeFile(testing.io, .{ .sub_path = "note", .data = "other" });
    try testing.expectError(error.ReconciliationRequired, ws.reconcile(pending.action, evidence.digest));
}

const log_options: core.Options = .{ .tools = .{ .shell = true } };

fn loggedTurn(j: *Journal, t: *core.Thread, input_id: u64, deadline: ?u64) !void {
    const request = (try j.step(t, .{ .now_ms = 1, .data = .{ .input = .{ .id = @fromBackingInt(input_id), .text = "build" } } }, .none))[1].request_model;
    const call = (try j.step(t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = request.ticket, .value = .{ .calls = &.{.{
        .name = "shell",
        .arguments = "{\"command\":\"fixture\"}",
    }} } } } }, .none))[0].invoke_tool;
    const dir = try @import("shell_log.zig").directory(&j.disk.?, true);
    defer dir.close(testing.io);
    var capture = try @import("shell_output.zig").Capture.init(gpa, testing.io, dir, 65536);
    defer capture.deinit(gpa, testing.io);
    try capture.push(testing.io, "FIRST\n" ++ @as([2100]u8, @splat(10)) ++ "END", false);
    var out = try capture.finish(gpa, testing.io, 0);
    defer out.deinit(gpa);
    try j.recordShell(t, call.ticket, out, deadline);
    const next = (try j.step(t, .{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = call.ticket, .value = out.result() } } }, .none))[0].request_model;
    _ = try j.step(t, .{ .now_ms = 4, .data = .{ .response = .{ .ticket = next.ticket, .value = .{ .text = "done" } } } }, .none);
}

test "expiry is per log, preserves fork dependencies and survives an uncertain commit" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var copy = testing.tmpDir(.{});
    defer copy.cleanup();
    var original: []u8 = undefined;
    var source_path: []u8 = undefined;
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, id);
        defer j.deinit(gpa);
        var t = core.Thread.initWithOptions(gpa, id, log_options);
        defer t.deinit();
        try loggedTurn(&j, &t, 1, 100);
        try loggedTurn(&j, &t, 2, null);
        try testing.expectEqualSlices(u8, &j.outputs.items[0].digest, &j.outputs.items[1].digest);
        try testing.expectEqual(4, j.outputs.items[0].record);
        try j.expireOutputs(&t, 101, .none);
        try testing.expectEqual(0, j.outputs.items[0].expired_seq);
        {
            var dest = try Journal.open(gpa, testing.io, copy.dir, @fromBackingInt(712));
            defer dest.deinit(gpa);
            var child = try j.forkInto(&t, &dest, log_options);
            defer child.deinit();
            try dest.hydrate(&child);
            const path = child.history.items[2].result.value.output_path.?;
            try testing.expect(!std.mem.eql(u8, path, t.history.items[2].result.value.output_path.?));
            try dest.checkOutput(gpa, path);
        }
        t.context_state = .{ .through_seq = 8, .pins = &.{3}, .summary = "past" };
        try j.saveIdle(&t);
        try j.expireOutputs(&t, 101, .none);
        try testing.expectEqual(0, j.outputs.items[0].expired_seq);
        t.context_state.pins = &.{};
        try j.saveIdle(&t);
        try j.expireOutputs(&t, 99, .none);
        try testing.expectEqual(0, j.outputs.items[0].expired_seq);
        original = try j.window(gpa, j.revision(), 1, 13);
        source_path = try gpa.dupe(u8, t.history.items[2].result.value.output_path.?);
        try testing.expectError(error.OutcomeUnknown, j.expireOutputs(&t, 100, .lost_ack));
        try testing.expectError(error.PendingCommit, j.collectOutputs());
        try tmp.dir.access(testing.io, source_path, .{});
        try testing.expect(t.history.items[2].result.value.output_path != null);
        _ = try j.publish(&t, .none);
        try testing.expectEqual(14, j.outputs.items[0].expired_seq);
        try testing.expect(t.history.items[2].result.value.output_expired.?);
    }
    defer gpa.free(source_path);
    defer gpa.free(original);
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, id);
        defer j.deinit(gpa);
        var t = try j.restoreWindow(gpa, log_options);
        defer t.deinit();
        try j.hydrate(&t);
        try testing.expectEqual(8, t.history.items.len);
        try testing.expect(t.history.items[2].result.value.output_path == null);
        try testing.expectError(error.Expired, j.checkOutput(gpa, source_path));
        _ = try j.collect(gpa);
        try testing.expectEqual(1, try j.collectOutputs());
        try testing.expectEqual(0, try j.collectOutputs());
        try testing.expectError(error.FileNotFound, tmp.dir.access(testing.io, source_path, .{}));
        try j.checkOutput(gpa, t.history.items[6].result.value.output_path.?);
        const immutable = try j.window(gpa, j.revision(), 1, 13);
        defer gpa.free(immutable);
        try testing.expectEqualStrings(original, immutable);
        const event = try j.window(gpa, j.revision(), 14, 14);
        defer gpa.free(event);
        try testing.expect(std.mem.indexOf(u8, event, "\"target\":\"4\"") != null);
        try loggedTurn(&j, &t, 3, null);
        var reopened = try j.restore(gpa, log_options);
        defer reopened.deinit();
        try testing.expectEqual(12, reopened.history.items.len);
        try testing.expectEqual(3, reopened.receipts.items.len);
        try testing.expect(reopened.history.items[2].result.value.output_expired.?);
    }
    var dest = try Journal.open(gpa, testing.io, copy.dir, @fromBackingInt(712));
    defer dest.deinit(gpa);
    var child = try dest.restore(gpa, log_options);
    defer child.deinit();
    try dest.checkOutput(gpa, child.history.items[2].result.value.output_path.?);
}

test "a missing unexpired log is corruption, never a successful expiry" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var j = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j.deinit(gpa);
    var t = core.Thread.initWithOptions(gpa, id, log_options);
    defer t.deinit();
    try loggedTurn(&j, &t, 1, 5);
    const path = t.history.items[2].result.value.output_path.?;
    try tmp.dir.deleteFile(testing.io, path);
    try testing.expectError(error.Corrupt, j.checkOutput(gpa, path));
    t.context_state = .{ .through_seq = 4, .summary = "past" };
    try j.saveIdle(&t);
    try testing.expectError(error.Corrupt, j.expireOutputs(&t, 5, .none));
    try testing.expectEqual(0, j.outputs.items[0].expired_seq);
}

test "expiry defers physical deletion for a reader and refuses changed bytes" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var j = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j.deinit(gpa);
    var t = core.Thread.initWithOptions(gpa, id, log_options);
    defer t.deinit();
    try loggedTurn(&j, &t, 1, 10);
    const path = try gpa.dupe(u8, t.history.items[2].result.value.output_path.?);
    defer gpa.free(path);
    t.context_state = .{ .through_seq = 4, .summary = "past" };
    try j.saveIdle(&t);
    {
        const reader = try tmp.dir.openFile(testing.io, path, .{ .lock = .shared });
        defer reader.close(testing.io);
        try testing.expectError(error.OutcomeUnknown, j.expireOutputs(&t, 11, .before_publish));
        try testing.expect(t.history.items[2].result.value.output_path != null);
        try testing.expectError(error.PendingCommit, j.collectOutputs());
        _ = try j.publish(&t, .none);
        try testing.expectEqual(0, try j.collectOutputs());
        try tmp.dir.access(testing.io, path, .{});
    }
    const preview = try @import("history.zig").read(gpa, t.history.items, "history://c3");
    defer gpa.free(preview);
    try testing.expect(std.mem.startsWith(u8, preview, "[Full output expired"));
    try testing.expect(std.mem.endsWith(u8, preview, "END"));
    const changed = try gpa.alloc(u8, @intCast(j.outputs.items[0].size));
    defer gpa.free(changed);
    @memset(changed, 'z');
    try tmp.dir.writeFile(testing.io, .{ .sub_path = path, .data = changed });
    try testing.expectError(error.Corrupt, j.collectOutputs());
    try tmp.dir.access(testing.io, path, .{});
    var dest = Journal.init(@fromBackingInt(1024));
    defer dest.deinit(gpa);
    var child = try j.forkInto(&t, &dest, log_options);
    defer child.deinit();
    try testing.expectEqual(0, dest.outputs.items.len);
    try testing.expectEqual(0, child.history.items.len);
    try testing.expectEqualStrings("past", child.context_state.summary);
}

test "a script log survives a pending child and binds to the eventual result after restart" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, id);
        defer j.deinit(gpa);
        var t = core.Thread.initWithOptions(gpa, id, log_options);
        defer t.deinit();
        const shell = (try script(&j, &t,
            \\const log = await tools.shell({command:"fixture"});
            \\await tools.read({path:"another"});
            \\return log.structuredContent.outputPath;
        ))[0].invoke_tool;
        const dir = try @import("shell_log.zig").directory(&j.disk.?, true);
        defer dir.close(testing.io);
        var capture = try @import("shell_output.zig").Capture.init(gpa, testing.io, dir, 65536);
        defer capture.deinit(gpa, testing.io);
        try capture.push(testing.io, "FIRST\n" ++ @as([2100]u8, @splat(10)) ++ "END", false);
        var out = try capture.finish(gpa, testing.io, 0);
        defer out.deinit(gpa);
        try j.recordShell(&t, shell.ticket, out, 12);
        const read = (try j.step(&t, .{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = shell.ticket, .value = out.result() } } }, .none))[0].invoke_tool;
        try testing.expect(read.action == .read);
        try testing.expectEqual(0, j.outputs.items[0].record);
        _ = try j.step(&t, .{ .now_ms = 4, .data = .{ .input = .{ .id = @fromBackingInt(2), .text = "continue" } } }, .none);
        try testing.expectError(error.WrongThread, j.expireOutputs(&t, 20, .none));
    }
    var j = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j.deinit(gpa);
    var t = try j.restoreWindow(gpa, log_options);
    defer t.deinit();
    const read = (try j.step(&t, restart, .none))[0].invoke_tool;
    try testing.expect(read.action == .read);
    const next = (try j.step(&t, result(read.ticket, "ok"), .none))[0].request_model;
    try testing.expectEqual(5, j.outputs.items[0].record);
    try testing.expectEqual(3, j.outputs.items[0].message);
    try testing.expect(std.mem.indexOf(u8, next.messages[2].result.value.text, &j.outputs.items[0].name()) != null);
    _ = try j.step(&t, .{ .now_ms = 6, .data = .{ .response = .{ .ticket = next.ticket, .value = .{ .text = "done" } } } }, .none);
    var copy = testing.tmpDir(.{});
    defer copy.cleanup();
    var dest = try Journal.open(gpa, testing.io, copy.dir, @fromBackingInt(713));
    defer dest.deinit(gpa);
    var branch = try j.forkInto(&t, &dest, log_options);
    defer branch.deinit();
    const path = try std.json.parseFromSlice([]const u8, gpa, branch.history.items[2].result.value.text, .{});
    defer path.deinit();
    try testing.expect(!std.mem.eql(u8, branch.history.items[2].result.value.text, t.history.items[2].result.value.text));
    try copy.dir.access(testing.io, path.value, .{});
}

test "fork inherits only the latest window and never hydrates a covered log" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const history = @import("history.zig");
    const summary =
        \\{"Rules":[],"Facts":[{"text":"summary only","sources":[4]}],"Decisions":[],"Progress":[],"Pending":[]}
    ;
    var parent = testing.tmpDir(.{});
    defer parent.cleanup();
    var child = testing.tmpDir(.{});
    defer child.cleanup();
    {
        var j = try Journal.open(gpa, testing.io, parent.dir, id);
        defer j.deinit(gpa);
        var t = core.Thread.initWithOptions(gpa, id, log_options);
        defer t.deinit();
        try loggedTurn(&j, &t, 1, null);
        try loggedTurn(&j, &t, 2, null);
        t.context_state = .{ .summary = summary, .through_seq = 4, .pins = &.{1} };
        try j.saveIdle(&t);
        // The missing covered dependency must never be opened by a fork.
        try parent.dir.deleteFile(testing.io, t.history.items[2].result.value.output_path.?);
    }
    const new_id: core.ThreadId = @fromBackingInt(714);
    {
        var j = try Journal.open(gpa, testing.io, parent.dir, id);
        defer j.deinit(gpa);
        var t = try j.restoreWindow(gpa, log_options);
        defer t.deinit();
        try testing.expectEqual(4, j.deferred_through);
        const reads = j.disk.?.history_reads;
        var dest = try Journal.open(gpa, testing.io, child.dir, new_id);
        defer dest.deinit(gpa);
        t.context_state.summary = "unpublished";
        try testing.expectError(error.UncommittedWindow, j.forkInto(&t, &dest, log_options));
        t.context_state.summary = summary;
        var fork = try j.forkInto(&t, &dest, log_options);
        defer fork.deinit();
        try testing.expectEqual(reads, j.disk.?.history_reads);
        try testing.expectEqual(4, j.deferred_through);
        try testing.expectEqual(5, fork.history.items.len);
        try testing.expectEqual(0, fork.receipts.items.len);
        try testing.expectEqual(1, dest.outputs.items.len);
        try testing.expectEqual(4, dest.outputs.items[0].message);
        try testing.expectEqual(4, dest.outputs.items[0].record);
        try testing.expectEqual(1, fork.context_state.through_seq);
        try testing.expectEqualSlices(usize, &.{1}, fork.context_state.pins);
        try testing.expectEqualStrings(summary, fork.context_state.summary);
        try testing.expectEqualStrings("build", fork.history.items[0].user.text);
        try testing.expectEqual(fork.history.items[2].call.id, fork.history.items[3].result.id);
        const log = fork.history.items[3].result.value.output_path.?;
        try testing.expect(!std.mem.eql(u8, log, t.history.items[6].result.value.output_path.?));
        try dest.checkOutput(gpa, log);
        const rows = try dest.window(gpa, dest.revision(), 1, 5);
        defer gpa.free(rows);
        try testing.expect(std.mem.indexOf(u8, rows, &j.outputs.items[0].name()) == null);
        try testing.expect(std.mem.indexOf(u8, rows, &j.outputs.items[1].name()) != null);
    }
    var j = try Journal.open(gpa, testing.io, child.dir, new_id);
    defer j.deinit(gpa);
    var fork = try j.restore(gpa, log_options);
    defer fork.deinit();
    try testing.expectEqualStrings("done", try history.readWithIds(fork.history_ids, gpa, fork.history.items, "history://c8"));
    try testing.expectError(error.NotFound, history.readWithIds(fork.history_ids, gpa, fork.history.items, "history://c4"));
    try testing.expectError(error.NotFound, history.attachmentWithIds(fork.history_ids, fork.history.items, "blob://c3"));
    var scratch = std.heap.ArenaAllocator.init(gpa);
    defer scratch.deinit();
    const found = try history.searchWithIds(fork.history_ids, scratch.allocator(), fork.history.items, "done", 0, 1);
    try testing.expect(std.mem.indexOf(u8, found, "history://c8") != null);
    try testing.expect(std.mem.indexOf(u8, found, "history://c4") == null);
    const request = (try j.step(&fork, .{ .now_ms = 9, .data = .{ .input = .{ .id = @fromBackingInt(1), .text = "new task" } } }, .none))[1].request_model;
    try testing.expectEqual(9, fork.history_ids.id(request.messages.len));
    _ = try j.step(&fork, .{ .now_ms = 10, .data = .{ .response = .{ .ticket = request.ticket, .value = .{ .text = "child answer" } } } }, .none);
    fork.context_state = .{ .summary = summary, .through_seq = 5, .pins = &.{2} };
    try j.saveIdle(&fork);
    var grandchild = Journal.init(@fromBackingInt(715));
    defer grandchild.deinit(gpa);
    var branch = try j.forkInto(&fork, &grandchild, log_options);
    defer branch.deinit();
    try testing.expectEqual(3, branch.history.items.len);
    try testing.expectEqual(5, branch.history_ids.id(1));
    try testing.expectEqual(9, branch.history_ids.id(2));
    try testing.expectEqual(10, branch.history_ids.id(3));
    try testing.expectEqual(id, branch.inherited.get(1).?.thread);
    try testing.expectEqual(new_id, branch.inherited.get(2).?.thread);
    try testing.expectEqual(0, grandchild.outputs.items.len);
    try testing.expectError(error.NotFound, history.readWithIds(branch.history_ids, gpa, branch.history.items, "history://c8"));
}

test "asynchronous publication verifies the head and gates delivery during receipt lookup" {
    const storage = @import("storage.zig");
    var remote: storage.Store = .{ .thread = id };
    defer remote.deinit(gpa);
    var j = Journal.init(id);
    defer j.deinit(gpa);
    var t = core.Thread.init(gpa, id);
    defer t.deinit();
    const first: core.Event = .{ .now_ms = 1, .data = .{ .input = .{ .id = @fromBackingInt(1), .text = "first" } } };
    const later: core.Event = .{ .now_ms = 2, .data = .{ .input = .{ .id = @fromBackingInt(2), .text = "later" } } };
    const send = (try j.begin(&t, first)).storage.commit;
    try testing.expectEqual(0, j.revision());
    try testing.expectEqual(.idle, t.status());
    try testing.expectError(error.PendingCommit, j.publish(&t, .none));
    try testing.expectError(error.PendingCommit, t.step(later));
    const ack = try remote.commit(gpa, send.change);
    var wrong = ack;
    wrong.revision += 1;
    try testing.expectError(error.CommitConflict, j.storageReply(&t, .{ .committed = .{ .request = send.request, .ack = wrong } }));
    const check = (try j.storageReply(&t, .{ .commit_failed = .{ .request = send.request, .outcome = .unknown } })).storage.load;
    try testing.expect(check.target == .head);
    try testing.expectEqual(.waiting, t.status());
    try testing.expectError(error.Busy, j.continueStorage(&t));
    const stale: storage.Event = .{ .committed = .{ .request = send.request, .ack = ack } };
    try testing.expectError(error.StaleReply, j.storageReply(&t, stale));
    var bad = try remote.headState();
    bad.digest.?[0] ^= 1;
    try testing.expectError(error.CommitConflict, j.storageReply(&t, .{ .loaded = .{ .request = check.request, .result = .{ .head = bad } } }));
    try testing.expectEqual(0, j.revision());
    const probe = (try j.continueStorage(&t)).storage.load;
    const confirmed: storage.Event = .{ .loaded = .{ .request = probe.request, .result = .{ .head = try remote.headState() } } };
    const released = (try j.storageReply(&t, confirmed)).actions;
    try testing.expectEqual(2, released.len);
    const accepted = released[0].accepted;
    const ticket = released[1].request_model.ticket;
    try testing.expectError(error.StaleReply, j.storageReply(&t, confirmed));
    try testing.expectEqual(1, j.revision());

    const lookup = (try j.begin(&t, first)).storage.load;
    try testing.expectError(error.PendingCommit, j.begin(&t, later));
    try testing.expectError(error.PendingCommit, j.begin(&t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .text = "done" } } } }));
    try testing.expectError(error.NotFound, j.storageReply(&t, .{ .loaded = .{ .request = lookup.request, .result = .missing } }));
    try testing.expectError(error.PendingCommit, j.step(&t, later, .none));
    const retry = (try j.continueStorage(&t)).storage.load;
    const page = try remote.load(.{ .thread = id, .operation = retry.request.operation, .revision = retry.request.revision, .page_revision = retry.target.page });
    const receipt = (try j.storageReply(&t, .{ .loaded = .{ .request = retry.request, .result = .{ .page = page } } })).actions;
    try testing.expectEqual(1, receipt.len);
    try testing.expectEqual(accepted, receipt[0].accepted);
    try testing.expectEqual(1, j.revision());

    const candidate = (try j.begin(&t, later)).storage.commit;
    const digest = candidate.change.digest();
    const query = (try j.storageReply(&t, .{ .commit_failed = .{ .request = candidate.request, .outcome = .unknown } })).storage.load;
    try testing.expectError(error.CommitFailed, j.storageReply(&t, .{ .loaded = .{ .request = query.request, .result = .{ .head = try remote.headState() } } }));
    const repeat = (try j.continueStorage(&t)).storage.commit;
    try testing.expectEqual(digest, repeat.change.digest());
    const saved = try remote.commit(gpa, repeat.change);
    const guide = (try j.storageReply(&t, .{ .committed = .{ .request = repeat.request, .ack = saved } })).actions;
    try testing.expectEqual(1, guide.len);
    try testing.expectEqual(accepted.turn, guide[0].accepted.turn);
    try testing.expectEqual(2, j.revision());
}

test "configuration, turn and compaction markers survive restart without becoming messages" {
    var j = Journal.init(id);
    defer j.deinit(gpa);
    var t = core.Thread.init(gpa, id);
    defer t.deinit();
    const req = (try j.step(&t, .{ .now_ms = 1, .data = .{ .input = .{ .id = @fromBackingInt(1), .text = "go" } } }, .none))[1].request_model;
    const patch: core.Configuration = .{ .tools = .{ .edit = false }, .binding = .{ .provider_identity = @splat(3), .image_input = false } };
    _ = try j.step(&t, .{ .now_ms = 2, .data = .{ .configure = patch } }, .none);
    try testing.expectError(error.OutcomeUnknown, j.step(&t, .{ .now_ms = 3, .data = .{ .response = .{ .ticket = req.ticket, .value = .{ .text = "done" } } } }, .lost_ack));
    _ = try j.publish(&t, .none);
    t.context_state = .{ .through_seq = 2, .summary = "complete" };
    try j.saveIdle(&t);
    try j.saveIdle(&t);
    try testing.expectEqualSlices(u64, &.{ 3, 5, 6 }, j.markers.items);
    const config = j.store_data.entries.items[1].change.jsonl;
    try testing.expect(std.mem.indexOf(u8, config, "\"revision\":\"1\"") != null);
    try testing.expect(std.mem.indexOf(u8, config, "\"deferred\":true") != null);
    const end = j.store_data.entries.items[2].change.jsonl;
    try testing.expect(std.mem.indexOf(u8, end, "\"turn_finished\":{\"turn\":\"1\",\"outcome\":\"ok\"}") != null);
    const compact = j.store_data.entries.items[3].change.jsonl;
    try testing.expect(std.mem.indexOf(u8, compact, "\"through_seq\":\"2\"") != null);
    try testing.expect(std.mem.indexOf(u8, compact, "complete") == null);
    var restored = try j.restore(gpa, t.options);
    defer restored.deinit();
    try testing.expectEqual(2, restored.history.items.len);
    try testing.expectEqualStrings("done", restored.history.items[1].assistant);
    try j.saveIdle(&restored);
    try testing.expectEqual(0, j.store_data.entries.items[5].change.jsonl.len);
}

test "asynchronous result commit exposes verified attachments and holds the next request" {
    const storage = @import("storage.zig");
    var remote: storage.Store = .{ .thread = id };
    defer remote.deinit(gpa);
    var j = Journal.init(id);
    defer j.deinit(gpa);
    var t = core.Thread.init(gpa, id);
    defer t.deinit();
    const first = (try j.begin(&t, .{ .now_ms = 1, .data = .{ .input = .{ .id = @fromBackingInt(1), .text = "inspect" } } })).storage.commit;
    const ticket = (try j.storageReply(&t, .{ .committed = .{ .request = first.request, .ack = try remote.commit(gpa, first.change) } })).actions[1].request_model.ticket;
    const call = (try j.begin(&t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .calls = &.{.{ .name = "read", .arguments = "{\"path\":\"p\"}" }} } } } })).storage.commit;
    const read = (try j.storageReply(&t, .{ .committed = .{ .request = call.request, .ack = try remote.commit(gpa, call.change) } })).actions[0].invoke_tool;
    const bytes = @embedFile("codec/fixtures/red.png");
    var event = result(read.ticket, "");
    event.data.tool_result.value.image = (try @import("model.zig").Image.inspect(bytes)).?;
    const pending = (try j.begin(&t, event)).storage.commit;
    const object = try pending.attachments.objectAt(0);
    try testing.expectEqualSlices(u8, bytes, object.bytes);
    try testing.expectError(error.NotFound, pending.attachments.objectAt(1));
    try testing.expectError(error.CommitFailed, j.storageReply(&t, .{ .commit_failed = .{ .request = pending.request, .outcome = .unpublished } }));
    try testing.expectEqual(.waiting, t.status());
    const retry = (try j.continueStorage(&t)).storage.commit;
    try testing.expectEqual(object.ref, (try retry.attachments.objectAt(0)).ref);
    const released = (try j.storageReply(&t, .{ .committed = .{ .request = retry.request, .ack = try remote.commit(gpa, retry.change) } })).actions;
    try testing.expectEqualSlices(u8, bytes, released[0].request_model.messages[2].result.value.image.?.data);
}
