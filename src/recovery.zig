//! RFC-0000..0004 cross-module durability, recovery, reconciliation and fork tests.
const std = @import("std");
const testing = std.testing;
const core = @import("thread.zig");
const Journal = @import("journal.zig").Journal;
const id = core.ThreadId.fromU128(711);
const gpa = testing.allocator;

fn script(j: *Journal, t: *core.Thread, source: []const u8) ![]const core.Effect {
    const req = (try j.step(t, .{ .now_ms = 1, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(1), .text = "Run" } } } }, .none))[1].model;
    const args = try std.json.Stringify.valueAlloc(gpa, .{ .code = source }, .{});
    defer gpa.free(args);
    return j.step(t, .{ .now_ms = 2, .data = .{ .result = .{ .model_response = .{ .ticket = req.ticket, .value = .{ .calls = &.{.{ .name = "execute", .arguments = args }} } } } } }, .none);
}

fn toolResult(ticket: core.Ticket, text: []const u8) core.Delivery {
    return .{ .now_ms = 5, .data = .{ .result = .{ .tool_result = .{ .ticket = ticket, .value = .{ .outcome = .ok, .text = text } } } } };
}

test "RFC-0000: receipt not in memory queries committed log without creating duplicate turn" {
    var t = try core.Thread.initWithOptions(gpa, id, .{ .durable = true });
    defer t.deinit();
    var j = Journal.init(id);
    defer j.deinit(gpa);

    const e1 = try j.step(&t, .{ .now_ms = 1, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(1), .text = "first" } } } }, .none);
    _ = try j.step(&t, .{ .now_ms = 2, .data = .{ .result = .{ .model_response = .{ .ticket = e1[1].model.ticket, .value = .{ .text = "done" } } } } }, .none);

    // Simulate a Thread whose in-memory receipts cache was evicted (only max_input_id retained).
    var fresh = try core.Thread.initWithOptions(gpa, id, .{ .durable = true });
    defer fresh.deinit();
    fresh.max_input_id = 1;
    fresh.committed_seq = t.committed_seq;
    fresh.applied_seq = t.applied_seq;

    // Resubmitting InputId 1 triggers a committed receipt lookup.
    const lookup = try fresh.prompt(3, .{ .id = core.InputId.fromU64(1), .text = "first" });
    try testing.expectEqual(1, lookup.len);
    try testing.expect(lookup[0] == .load);

    // Same InputId arriving during lookup returns Busy (never creates a second turn).
    try testing.expectError(error.Busy, fresh.prompt(4, .{ .id = core.InputId.fromU64(1), .text = "first" }));
    // Conflicting text during lookup returns InputConflict.
    try testing.expectError(error.InputConflict, fresh.prompt(4, .{ .id = core.InputId.fromU64(1), .text = "different" }));

    // Resolve lookup from committed Store -> emits original Receipt with TurnId 1, stays idle!
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const reply = try j.store.handleEffect(gpa, arena.allocator(), lookup[0], .none);
    const done = try fresh.step(.{ .now_ms = 5, .data = .{ .result = reply } });
    try testing.expectEqual(1, done.len);
    try testing.expectEqual(core.TurnId.fromU64(1), done[0].emit.input_accepted.turn);
    try testing.expectEqual(core.Status.idle, fresh.status());
}

test "RFC-0000: parallel reads with B committed and steering queued replay only A in declaration order" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var old_a: core.Ticket = undefined;
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, id);
        defer j.deinit(gpa);
        var t = try core.Thread.initWithOptions(gpa, id, .{ .durable = true });
        defer t.deinit();
        const e1 = try j.step(&t, .{ .now_ms = 1, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(1), .text = "check" } } } }, .none);
        const batch = try j.step(&t, .{ .now_ms = 2, .data = .{ .result = .{ .model_response = .{
            .ticket = e1[1].model.ticket,
            .value = .{ .calls = &.{
                .{ .name = "read", .arguments = "{\"path\":\"a\"}" },
                .{ .name = "read", .arguments = "{\"path\":\"b\"}" },
            } },
        } } } }, .none);
        try testing.expectEqual(2, batch.len);
        old_a = batch[0].tool.ticket;
        const b = batch[1].tool.ticket;
        // B finishes in memory, then steering prompt arrives (flushing model_response + B + steering!).
        _ = try j.step(&t, toolResult(b, "B"), .none);
        const steer = try j.step(&t, .{ .now_ms = 3, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(2), .text = "focus" } } } }, .none);
        try testing.expectEqual(core.TurnId.fromU64(1), steer[0].emit.input_accepted.turn);
    }

    var j2 = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j2.deinit(gpa);
    var restored = try j2.restore(gpa, .{});
    defer restored.deinit();
    const resumed = try restored.resumePending();
    // Only A is replayed; B is already committed!
    try testing.expectEqual(1, resumed.len);
    try testing.expectEqualStrings("a", resumed[0].tool.action.read.path);
    try testing.expectEqual(old_a.operation, resumed[0].tool.ticket.operation);
    try testing.expectEqual(old_a.attempt + 1, resumed[0].tool.ticket.attempt);
    // Late reply on old attempt ignored.
    try testing.expectEqual(0, (try j2.step(&restored, toolResult(old_a, "stale"), .none)).len);
    // A finishes -> next model request sees A, B in declaration order, then steering once!
    const next = try j2.step(&restored, toolResult(resumed[0].tool.ticket, "A"), .none);
    const msgs = next[0].model.messages;
    try testing.expectEqual(6, msgs.len);
    try testing.expectEqualStrings("A", msgs[2].result.value.text);
    try testing.expectEqualStrings("B", msgs[4].result.value.text);
    try testing.expectEqualStrings("focus", msgs[5].user.text);
    try testing.expect(restored.locations.items[4].seq.value > 0);
    try testing.expect(restored.locations.items[4].seq.value < restored.locations.items[2].seq.value);
}

test "RFC-0000: crash after actual tool result committed recovers only after_tool_call transformation" {
    var j = Journal.init(id);
    defer j.deinit(gpa);
    const opts: core.Options = .{ .durable = true, .after_tool_call = .all };
    var tool_ticket: core.Ticket = undefined;
    {
        var t = try core.Thread.initWithOptions(gpa, id, opts);
        defer t.deinit();
        const e1 = try j.step(&t, .{ .now_ms = 1, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(1), .text = "read" } } } }, .none);
        const call = (try j.step(&t, .{ .now_ms = 2, .data = .{ .result = .{ .model_response = .{
            .ticket = e1[1].model.ticket,
            .value = .{ .calls = &.{.{ .name = "read", .arguments = "{\"path\":\"x\"}" }} },
        } } } }, .none))[0].tool;
        tool_ticket = call.ticket;
        // Real result submitted -> commits actual result and emits after hook!
        const after_hook = try j.step(&t, toolResult(call.ticket, "raw-secret"), .none);
        try testing.expectEqual(1, after_hook.len);
        try testing.expect(after_hook[0] == .hook and after_hook[0].hook.stage == .after);
        // Crash BEFORE transformed arrives!
    }

    var restored = try j.restore(gpa, opts);
    defer restored.deinit();
    const resumed = try restored.resumePending();
    // Only re-emits after_tool_call hook — NEVER re-runs the tool!
    try testing.expectEqual(1, resumed.len);
    try testing.expect(resumed[0] == .hook and resumed[0].hook.stage == .after);
    try testing.expectEqual(tool_ticket, resumed[0].hook.call.ticket);
    try testing.expectEqualStrings("raw-secret", resumed[0].hook.actual.?.text);

    const next = try j.step(&restored, .{ .now_ms = 6, .data = .{ .result = .{ .transformed = .{
        .ticket = tool_ticket,
        .text = "redacted",
    } } } }, .none);
    try testing.expectEqualStrings("redacted", next[0].model.messages[2].result.value.text);
}

test "RFC-0000: disabling tool after restored hook invalidates late hook resolution" {
    var j = Journal.init(id);
    defer j.deinit(gpa);
    const opts: core.Options = .{ .durable = true, .before_tool_call = .mutations };
    var hook_ticket: core.Ticket = undefined;
    {
        var t = try core.Thread.initWithOptions(gpa, id, opts);
        defer t.deinit();
        const e1 = try j.step(&t, .{ .now_ms = 1, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(1), .text = "create" } } } }, .none);
        const h = (try j.step(&t, .{ .now_ms = 2, .data = .{ .result = .{ .model_response = .{
            .ticket = e1[1].model.ticket,
            .value = .{ .calls = &.{.{ .name = "write", .arguments = "{\"path\":\"f\",\"condition\":\"missing\",\"content\":\"x\"}" }} },
        } } } }, .none))[0].hook;
        hook_ticket = h.call.ticket;
    }

    var restored = try j.restore(gpa, opts);
    defer restored.deinit();
    const resumed = try restored.resumePending();
    try testing.expectEqual(hook_ticket, resumed[0].hook.call.ticket);
    // Disable write tool -> cancels hook!
    _ = try j.step(&restored, .{ .now_ms = 5, .data = .{ .command = .{ .configure = .{ .tools = .{ .write = false } } } } }, .none);
    // Late hook_resolved(.proceed) MUST NOT dispatch write!
    const late = try j.step(&restored, .{ .now_ms = 6, .data = .{ .result = .{ .hook_resolved = .{ .ticket = hook_ticket, .outcome = .proceed } } } }, .none);
    try testing.expectEqual(0, late.len);
}

test "RFC-0000: cancelled shell after dispatch stays waiting and reconciles across restarts" {
    var j = Journal.init(id);
    defer j.deinit(gpa);
    const opts: core.Options = .{ .durable = true, .workspace = .{ .shell = true }, .tools = .{ .shell = true } };
    var shell_ticket: core.Ticket = undefined;
    {
        var t = try core.Thread.initWithOptions(gpa, id, opts);
        defer t.deinit();
        const e1 = try j.step(&t, .{ .now_ms = 1, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(1), .text = "build" } } } }, .none);
        const call = (try j.step(&t, .{ .now_ms = 2, .data = .{ .result = .{ .model_response = .{
            .ticket = e1[1].model.ticket,
            .value = .{ .calls = &.{.{ .name = "shell", .arguments = "{\"command\":\"echo hi\"}" }} },
        } } } }, .none))[0].tool;
        shell_ticket = call.ticket;
        const c = try j.step(&t, .{ .now_ms = 3, .data = .{ .command = .{ .cancel = core.TurnId.fromU64(1) } } }, .none);
        try testing.expectEqual(shell_ticket, c[0].cancel);
        try testing.expectEqual(core.Status.waiting, t.status());
    }

    // Two consecutive restarts must both emit reconciliation only, never re-execute!
    for (0..2) |_| {
        var restored = try j.restore(gpa, opts);
        defer restored.deinit();
        try testing.expectEqual(core.Status.waiting, restored.status());
        const res = try restored.resumePending();
        try testing.expectEqual(1, res.len);
        try testing.expect(res[0] == .tool and res[0].tool.reconcile);
        try testing.expectEqual(shell_ticket, res[0].tool.ticket);
    }

    var final = try j.restore(gpa, opts);
    defer final.deinit();
    _ = try final.resumePending();
    const settled = try j.step(&final, toolResult(shell_ticket, "verified"), .none);
    try testing.expectEqual(core.Outcome.cancelled, settled[0].emit.turn_finished.outcome);
    try testing.expectEqual(core.Status.idle, final.status());
}

test "script read + mutation survives restart with replay prefix and image blob intact" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    const opts: core.Options = .{
        .durable = true,
        .bindings = &.{.{ .name = "host.label", .version = 7 }},
    };
    const bytes = @embedFile("codec/fixtures/red.png");
    var ext_ticket: core.Ticket = undefined;
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, id);
        defer j.deinit(gpa);
        var t = try core.Thread.initWithOptions(gpa, id, opts);
        defer t.deinit();
        const read_call = (try script(&j, &t, "image((await tools.read({path:'p'})).structuredContent);await tools['host.label']({})"))[0].tool;
        var delivery = toolResult(read_call.ticket, "");
        delivery.data.result.tool_result.value.image = (try @import("model.zig").Image.inspect(bytes)).?;
        const next = (try j.step(&t, delivery, .none))[0].tool;
        try testing.expectEqual(7, next.action.external.version);
        ext_ticket = next.ticket;
    }

    var j2 = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j2.deinit(gpa);
    // Delete checkpoint to verify full JSONL + blob fold!
    tmp.dir.deleteFile(testing.io, "checkpoint.json") catch {};
    var restored = try j2.restore(gpa, opts);
    defer restored.deinit();
    const resumed = try restored.resumePending();
    try testing.expectEqual(1, resumed.len);
    try testing.expect(resumed[0].tool.reconcile);
    try testing.expectEqual(ext_ticket, resumed[0].tool.ticket);
    const out = try j2.step(&restored, toolResult(ext_ticket, "labeled"), .none);
    try testing.expectEqualSlices(u8, bytes, out[0].model.messages[2].result.value.image.?.data);
    _ = try j2.step(&restored, .{ .now_ms = 6, .data = .{ .result = .{ .model_response = .{ .ticket = out[0].model.ticket, .value = .{ .text = "done" } } } } }, .none);
    try completeTurn(&j2, &restored, 2, "recent");
    try j2.commitCompaction(&restored, 8, 4, &.{}, "summary", .{}, 1);
    var window = try j2.restoreWindow(gpa, opts);
    defer window.deinit();
    try runWindowScript(&j2, &window, 3, "return (await tools.read({path:'history://3'})).structuredContent.text.includes('blob://3')", "true");
    try testing.expectEqual(0, window.blob_store.blobs.count());
}

fn completeTurn(j: *Journal, t: *core.Thread, n: u64, text: []const u8) !void {
    const start = try j.step(t, .{ .now_ms = n * 2, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(n), .text = text } } } }, .none);
    const ticket = start[1].model.ticket;
    _ = try j.step(t, .{ .now_ms = n * 2 + 1, .data = .{ .result = .{ .model_response = .{ .ticket = ticket, .value = .{ .text = "ok" } } } } }, .none);
}

test "disk rejects a valid checkpoint from a divergent journal with identical identity and sequence" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var temp = testing.tmpDir(.{});
    defer temp.cleanup();
    const opts: core.Options = .{ .durable = true };
    var j = try Journal.open(gpa, testing.io, temp.dir, id);
    defer j.deinit(gpa);
    var t = try core.Thread.initWithOptions(gpa, id, opts);
    defer t.deinit();
    var foreign = Journal.init(id);
    defer foreign.deinit(gpa);
    var other = try core.Thread.initWithOptions(gpa, id, opts);
    defer other.deinit();
    try completeTurn(&j, &t, 1, "actual");
    try completeTurn(&foreign, &other, 1, "cached");
    try testing.expectEqual(t.committed_seq, other.committed_seq);
    try j.saveCheckpoint(&other);
    var restored = try j.restoreWindow(gpa, opts);
    defer restored.deinit();
    try testing.expectEqualStrings("actual", restored.history.items[0].user.text);
    try j.saveCheckpoint(&t);
    const cp = try t.exportCheckpoint(gpa);
    defer gpa.free(cp);
    cp[std.mem.indexOf(u8, cp, "actual").?] = 'X';
    try j.disk.?.writeCheckpoint(cp);
    var repaired = try j.restoreWindow(gpa, opts);
    defer repaired.deinit();
    try testing.expectEqualStrings("actual", repaired.history.items[0].user.text);
}

test "native window omits compacted input bodies, preserves pins and resolves old receipts without steering" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var temp = testing.tmpDir(.{});
    defer temp.cleanup();
    const opts: core.Options = .{ .durable = true };
    {
        var j = try Journal.open(gpa, testing.io, temp.dir, id);
        defer j.deinit(gpa);
        var t = try core.Thread.initWithOptions(gpa, id, opts);
        defer t.deinit();
        try completeTurn(&j, &t, 1, "pin");
        try completeTurn(&j, &t, 2, "covered");
        try completeTurn(&j, &t, 3, "suffix");
        try j.commitCompaction(&t, 9, 4, &.{1}, "summary", .{}, 1);
        const cache = try temp.dir.readFileAlloc(testing.io, "checkpoint.json", gpa, .limited(65536));
        defer gpa.free(cache);
        try testing.expect(std.mem.indexOf(u8, cache, "covered") == null);
    }
    var j = try Journal.open(gpa, testing.io, temp.dir, id);
    defer j.deinit(gpa);
    var t = try j.restoreWindow(gpa, opts);
    defer t.deinit();
    // The live driver recorded the turn boundaries without an archive scan.
    try testing.expectEqual(2, j.archive_index.points.items.len);
    try testing.expectEqual(6, j.archive_index.points.getLast().position);
    try testing.expectEqual(4, t.history_ids.cut);
    try testing.expectEqualStrings("pin", t.history.items[0].user.text);
    try testing.expectEqualStrings("suffix", t.history.items[1].user.text);
    const dup = try j.step(&t, .{ .now_ms = 10, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(2), .text = "covered" } } } }, .none);
    try testing.expectEqual(2, dup[0].emit.input_accepted.turn.toU64());
    try testing.expectEqual(t.consumed, t.receipts.items.len);
    try completeTurn(&j, &t, 4, "continue");
    try j.hydrate(&t);
    try testing.expectEqualStrings("covered", t.history.items[2].user.text);
    try testing.expectEqual(8, t.history.items.len);
}

test "script checkpoint includes a source location for the parent call before a nested hook" {
    const opts: core.Options = .{ .durable = true, .before_tool_call = .mutations };
    var j = Journal.init(id);
    defer j.deinit(gpa);
    var t = try core.Thread.initWithOptions(gpa, id, opts);
    defer t.deinit();
    const read = (try script(&j, &t, "await tools.read({path:'a'}); await tools.write({path:'b',condition:'missing',content:'copy'})"))[0].tool;
    const effects = try j.step(&t, toolResult(read.ticket, "original"), .none);
    try testing.expect(effects[0] == .hook);
    try testing.expectEqual(t.history.items.len, t.locations.items.len);
    try j.saveCheckpoint(&t);
    var cached = try j.restore(gpa, opts);
    defer cached.deinit();
    try j.store.saveCheckpoint(gpa, "{}");
    var full = try j.restore(gpa, opts);
    defer full.deinit();
    try testing.expectEqualSlices(@import("events.zig").Location, full.locations.items, cached.locations.items);
}

fn runWindowScript(j: *Journal, t: *core.Thread, n: u64, code: []const u8, expected: []const u8) !void {
    const req = (try j.step(t, .{ .now_ms = n * 10, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(n), .text = "script" } } } }, .none))[1].model;
    const args = try std.json.Stringify.valueAlloc(gpa, .{ .code = code }, .{});
    defer gpa.free(args);
    const next = try j.step(t, .{ .now_ms = n * 10 + 1, .data = .{ .result = .{ .model_response = .{ .ticket = req.ticket, .value = .{ .calls = &.{.{ .name = "execute", .arguments = args }} } } } } }, .none);
    try testing.expectEqual(1, next.len);
    try testing.expect(next[0] == .model);
    const msgs = next[0].model.messages;
    const result = msgs[msgs.len - 1].result.value;
    try testing.expectEqualStrings(expected, result.text);
    _ = try j.step(t, .{ .now_ms = n * 10 + 2, .data = .{ .result = .{ .model_response = .{ .ticket = next[0].model.ticket, .value = .{ .text = "ok" } } } } }, .none);
}

test "dense windows preserve references through two cuts and consult the archive only on demand" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var j = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j.deinit(gpa);
    const opts: core.Options = .{ .durable = true };
    {
        var t = try core.Thread.initWithOptions(gpa, id, opts);
        defer t.deinit();
        try completeTurn(&j, &t, 1, "anchor");
        try completeTurn(&j, &t, 2, "archived");
        try completeTurn(&j, &t, 3, "recent");
        try j.commitCompaction(&t, 8, 4, &.{1}, "summary", .{}, 1);
    }
    {
        var w = try j.restoreWindow(gpa, opts);
        defer w.deinit();
        try testing.expectEqual(3, w.history.items.len);
        const reads = j.disk.?.history_reads.segments;
        try runWindowScript(&j, &w, 4, "return 42", "42");
        try runWindowScript(&j, &w, 5, "return (await tools.read({path:'history://5'})).structuredContent.text", "\"recent\"");
        try testing.expectEqual(reads, j.disk.?.history_reads.segments);
        try j.commitCompaction(&w, 53, 7, &.{2}, "next", .{}, 2);
    }
    var w = try j.restoreWindow(gpa, opts);
    defer w.deinit();
    try testing.expectEqual(10, w.history_ids.cut);
    try testing.expectEqual(5, w.history.items.len);
    try testing.expectEqual(5, w.history_ids.id(1));
    try testing.expectEqual(11, w.history_ids.id(2));
    const reads = j.disk.?.history_reads.segments;
    try runWindowScript(&j, &w, 6, "return (await tools.read({path:'history://3'})).structuredContent.text", "\"archived\"");
    try testing.expect(j.disk.?.history_reads.segments > reads);
    try testing.expectEqual(9, w.history.items.len);
    const before_search = j.disk.?.history_reads.segments;
    try runWindowScript(&j, &w, 7,
        \\const hits=await tools.history.search("archived");
        \\const uri=hits.structuredContent.items[0].uri;
        \\return [uri,(await tools.read({path:uri})).structuredContent.text]
    , "[\"history://3\",\"archived\"]");
    try testing.expectEqual(before_search + 1, j.disk.?.history_reads.segments);
    try testing.expectEqual(13, w.history.items.len);
    var full = try j.restore(gpa, opts);
    defer full.deinit();
    try testing.expectEqual(22, full.history.items.len);
    try testing.expectEqual(10, full.context_state.through_seq);
    try testing.expectEqualSlices(usize, &.{5}, full.context_state.pins);

    // No result may escape a mismatched range after later appends.
    try testing.expect(j.archive_index.points.getLast().position >= w.history_ids.cut);
    try runWindowScript(&j, &w, 8, "return (await tools.read({path:'history://3'})).structuredContent.text", "\"archived\"");
    j.archive_index.points.items[j.archive_index.points.items.len - 1].prefix.bytes[0] ^= 1;
    try testing.expectError(error.Corrupt, runWindowScript(&j, &w, 9, "return (await tools.read({path:'history://3'})).structuredContent.text", "\"archived\""));
}

fn restoreCacheUnderPressure(allocator: std.mem.Allocator, bytes: []const u8) !void {
    var arena = std.heap.ArenaAllocator.init(allocator);
    defer arena.deinit();
    const cp = try core.Checkpoint.decode(arena.allocator(), bytes, id);
    var candidate = try core.Thread.initWithOptions(allocator, id, .{ .durable = true });
    defer candidate.deinit();
    try candidate.loadCheckpoint(cp);
    try testing.expectEqual(3, candidate.history.items.len);
    try testing.expectEqual(5, candidate.history_ids.id(2));
    const encoded = try candidate.windowCheckpoint(allocator);
    defer allocator.free(encoded);
    try testing.expectEqualStrings(bytes, encoded);
}

test "a dense checkpoint can be decoded and re-encoded under allocation failure" {
    var j = Journal.init(id);
    defer j.deinit(gpa);
    var t = try core.Thread.initWithOptions(gpa, id, .{ .durable = true });
    defer t.deinit();
    try completeTurn(&j, &t, 1, "anchor");
    try completeTurn(&j, &t, 2, "earlier");
    try completeTurn(&j, &t, 3, "current");
    try j.commitCompaction(&t, 7, 4, &.{1}, "summary", .{}, 1);
    const bytes = try t.windowCheckpoint(gpa);
    defer gpa.free(bytes);
    try testing.checkAllAllocationFailures(gpa, restoreCacheUnderPressure, .{bytes});
}

test "archived images retain text links and load only on blob reads" {
    const opts: core.Options = .{ .durable = true };
    var j = Journal.init(id);
    defer j.deinit(gpa);
    const bytes = @embedFile("codec/fixtures/red.png");
    {
        var t = try core.Thread.initWithOptions(gpa, id, opts);
        defer t.deinit();
        const call = (try script(&j, &t, "image((await tools.read({path:'p'})).structuredContent)"))[0].tool;
        var delivery = toolResult(call.ticket, "");
        delivery.data.result.tool_result.value.image = (try @import("model.zig").Image.inspect(bytes)).?;
        const req = (try j.step(&t, delivery, .none))[0].model;
        _ = try j.step(&t, .{ .now_ms = 6, .data = .{ .result = .{ .model_response = .{ .ticket = req.ticket, .value = .{ .text = "done" } } } } }, .none);
        try completeTurn(&j, &t, 2, "recent");
        try j.commitCompaction(&t, 8, 4, &.{}, "summary", .{}, 1);
        const window = try t.windowCheckpoint(gpa);
        defer gpa.free(window);
        try j.store.saveCheckpoint(gpa, window);
    }
    var w = try j.restoreWindow(gpa, opts);
    defer w.deinit();
    try testing.expectEqual(2, w.history.items.len);
    try runWindowScript(&j, &w, 3, "return (await tools.read({path:'history://3'})).structuredContent.text.includes('blob://3')", "true");
    try testing.expectEqual(0, w.blob_store.blobs.count());
    const req = (try j.step(&w, .{ .now_ms = 40, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(4), .text = "read image" } } } }, .none))[1].model;
    const args = try std.json.Stringify.valueAlloc(gpa, .{ .code = "image((await tools.read({path:'blob://3'})).structuredContent)" }, .{});
    defer gpa.free(args);
    const next = try j.step(&w, .{ .now_ms = 41, .data = .{ .result = .{ .model_response = .{ .ticket = req.ticket, .value = .{ .calls = &.{.{ .name = "execute", .arguments = args }} } } } } }, .none);
    const msgs = next[0].model.messages;
    try testing.expectEqualSlices(u8, bytes, msgs[msgs.len - 1].result.value.image.?.data);
}

test "invalid sparse points are discarded without losing the compacted window" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    const opts: core.Options = .{ .durable = true };
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, id);
        defer j.deinit(gpa);
        var t = try core.Thread.initWithOptions(gpa, id, opts);
        defer t.deinit();
        try completeTurn(&j, &t, 1, "past");
        try completeTurn(&j, &t, 2, "recent");
        try j.commitCompaction(&t, 5, 2, &.{}, "summary", .{}, 1);
        // A valid checksum must not make a future boundary usable.
        j.archive_index.points.items[1].seq.value = t.committed_seq + 1;
        try j.saveCheckpoint(&t);
    }
    var j = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j.deinit(gpa);
    var t = try j.restoreWindow(gpa, opts);
    defer t.deinit();
    try testing.expectEqual(2, t.history.items.len);
    try testing.expectEqual(0, j.archive_index.points.items.len);
    try runWindowScript(&j, &t, 3, "return (await tools.read({path:'history://1'})).structuredContent.text", "\"past\"");
    try testing.expect(j.archive_index.points.items.len >= 2);
}

test "cancelling a mutation restored from a checkpoint waits for its original ticket" {
    var j = Journal.init(id);
    defer j.deinit(gpa);
    const opts: core.Options = .{ .durable = true };
    var ticket: core.Ticket = undefined;
    {
        var t = try core.Thread.initWithOptions(gpa, id, opts);
        defer t.deinit();
        ticket = (try script(&j, &t, "await tools.write({path:'a',condition:'missing',content:'once'})"))[0].tool.ticket;
        try j.saveCheckpoint(&t);
    }
    {
        var t = try j.restoreWindow(gpa, opts);
        defer t.deinit();
        const reconcile = (try j.resumePending(&t, 3))[0].tool;
        try testing.expect(reconcile.reconcile);
        try testing.expectEqual(ticket, reconcile.ticket);
        const cancelled = try j.step(&t, .{ .now_ms = 4, .data = .{ .command = .{ .cancel = core.TurnId.fromU64(1) } } }, .none);
        try testing.expectEqual(1, cancelled.len);
        try testing.expectEqual(ticket, cancelled[0].cancel);
        try testing.expectEqual(.resolving_mutation, t.phase);
    }
    var restored = try j.restoreWindow(gpa, opts);
    defer restored.deinit();
    try testing.expectEqual(.resolving_mutation, restored.phase);
    const next = (try j.resumePending(&restored, 5))[0].tool;
    try testing.expect(next.reconcile);
    try testing.expectEqual(ticket, next.ticket);
    const done = try j.step(&restored, toolResult(ticket, "verified"), .none);
    try testing.expectEqual(.cancelled, done[0].emit.turn_finished.outcome);
    try testing.expectEqual(.idle, restored.status());
}

test "an uncertain commit ignores duplicate failures until the original head probe resolves" {
    var t = try core.Thread.initWithOptions(gpa, id, .{ .durable = true });
    defer t.deinit();
    const commit = (try t.prompt(1, .{ .id = core.InputId.fromU64(1), .text = "once" }))[0].commit;
    const probe = (try t.step(.{ .now_ms = 2, .data = .{ .result = .{ .commit_failed = .{ .ticket = commit.ticket, .outcome = .unknown } } } }))[0].load.ticket;
    for ([_]@FieldType(core.CommitFailure, "outcome"){ .unknown, .unpublished }) |outcome| {
        const stale = try t.step(.{ .now_ms = 3, .data = .{ .result = .{ .commit_failed = .{ .ticket = commit.ticket, .outcome = outcome } } } });
        try testing.expectEqual(0, stale.len);
        try testing.expectEqual(.waiting, t.status());
    }
    const retry = (try t.step(.{ .now_ms = 4, .data = .{ .result = .{ .loaded = .{ .ticket = probe, .result = .{ .head = .{ .seq = 0 } } } } } }))[0].commit;
    try testing.expectEqual(commit.ticket.attempt + 1, retry.ticket.attempt);
    try testing.expectEqualStrings(commit.jsonl, retry.jsonl);
    const ack = try t.step(.{ .now_ms = 5, .data = .{ .result = .{ .committed = .{ .ticket = retry.ticket, .expected_seq = retry.expected_seq, .end_seq = retry.end_seq, .digest = retry.digest } } } });
    try testing.expectEqual(2, ack.len);
    try testing.expect(ack[1] == .model);
}

test "an outstanding receipt lookup owns its input and excludes model reissue and resume" {
    var j = Journal.init(id);
    defer j.deinit(gpa);
    const opts: core.Options = .{ .durable = true };
    var original = try core.Thread.initWithOptions(gpa, id, opts);
    defer original.deinit();
    try completeTurn(&j, &original, 1, "old");
    _ = try j.step(&original, .{ .now_ms = 4, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(2), .text = "new" } } } }, .none);
    var t = try j.restore(gpa, opts);
    defer t.deinit();
    const removed = t.receipts.orderedRemove(0);
    gpa.free(removed.input.text);
    t.consumed -= 1;
    var text = "old".*;
    const first = (try t.prompt(5, .{ .id = core.InputId.fromU64(1), .text = &text }))[0].load;
    text[0] = 'X';
    try testing.expectError(error.Busy, t.reissue());
    try testing.expectError(error.Busy, t.resumePending());
    try testing.expectError(error.Busy, t.exportCheckpoint(gpa));
    const new_head = t.committed_seq + 1;
    const second = (try t.step(.{ .now_ms = 6, .data = .{ .result = .{ .loaded = .{ .ticket = first.ticket, .result = .{ .receipt = .{ .head_seq = new_head, .entry = null } } } } } }))[0].load;
    try testing.expectEqual(new_head, second.target.receipt.up_to_seq);
    try testing.expect(!std.meta.eql(first.ticket, second.ticket));
    const entry = core.LoadedReceipt{ .input = core.InputId.fromU64(1), .turn = core.TurnId.fromU64(1), .text = "old", .seq = 1 };
    const found = try t.step(.{ .now_ms = 7, .data = .{ .result = .{ .loaded = .{ .ticket = second.ticket, .result = .{ .receipt = .{ .head_seq = new_head, .entry = entry } } } } } });
    try testing.expectEqual(entry.turn, found[0].emit.input_accepted.turn);
    const resumed = try j.resumePending(&t, 8);
    try testing.expectEqual(2, resumed[0].model.ticket.attempt);
    try testing.expectEqual(0, (try t.resumePending()).len);
}

test "checkpoint phases require their corresponding pending state" {
    for ([_]core.Phase{ .timer, .hook, .tool, .after, .uncertain, .resolving_mutation, .parallel }) |phase| {
        var t = try core.Thread.initWithOptions(gpa, id, .{ .durable = true });
        defer t.deinit();
        try testing.expectError(error.Corrupt, t.loadCheckpoint(.{ .threadId = id, .endSeq = .{ .value = 1 }, .prefixDigest = .{ .bytes = @splat(0) }, .phase = phase }));
    }
}
