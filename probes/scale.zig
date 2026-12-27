//! Exercise real disk publication and bounded window reads without network I/O.
const std = @import("std");
const api = @import("octoii");
const core = api.thread;
const ev = api.events;
const t = std.testing;

test "reopen a committed window after 100000 events" {
    const gpa = t.allocator;
    var dir = t.tmpDir(.{});
    defer dir.cleanup();
    const tid = core.ThreadId.fromU128(77);
    const opts: core.Options = .{ .durable = true };
    {
        var j = try api.journal.Journal.open(gpa, t.io, dir.dir, tid);
        defer j.deinit(gpa);
        var thread = try core.Thread.initWithOptions(gpa, tid, opts);
        defer thread.deinit();
        const events = try gpa.alloc(ev.PersistedEvent, 400);
        defer gpa.free(events);
        const inputs = try gpa.alloc(core.InputId, 100);
        defer gpa.free(inputs);
        for (0..250) |page| {
            for (inputs, 0..) |*id, i| {
                const n = page * 100 + i + 1;
                id.* = core.InputId.fromU64(n);
                const turn = core.TurnId.fromU64(n);
                const op = core.OperationId.fromU64(n);
                const seq = (n - 1) * 4;
                events[i * 4 + 0] = .{ .seq = .{ .value = seq + 1 }, .data = .{ .input_accepted = .{ .input = id.*, .turn = turn, .text = switch (n) {
                    300 => "boundary",
                    12501 => "middle",
                    24995 => "last",
                    else => "input",
                }, .started_turn = true } } };
                events[i * 4 + 1] = .{ .seq = .{ .value = seq + 2 }, .data = .{ .request_prepared = .{ .operation = op, .turn = turn, .inputs = inputs[i .. i + 1] } } };
                events[i * 4 + 2] = .{ .seq = .{ .value = seq + 3 }, .data = .{ .model_response = .{ .operation = op, .attempt = 1, .text = "reply" } } };
                events[i * 4 + 3] = .{ .seq = .{ .value = seq + 4 }, .data = .{ .turn_finished = .{ .turn = turn, .outcome = .ok } } };
            }
            const batch = try ev.encodeBatch(gpa, thread.prefix_digest, thread.committed_seq, events, &.{});
            defer gpa.free(batch.jsonl);
            try j.disk.?.commit(batch.expected_seq, batch.end_seq, batch.digest, batch.jsonl, &.{}, .none);
            for (events) |event| try thread.apply(event);
            thread.committed_seq = batch.end_seq;
            thread.prefix_digest = ev.advancePrefixDigest(thread.prefix_digest, batch.digest);
        }
        try j.commitCompaction(&thread, 1, 49990, &.{}, "earlier", .{}, 1);
    }
    {
        var j = try api.journal.Journal.open(gpa, t.io, dir.dir, tid);
        defer j.deinit(gpa);
        var restored = try j.restoreWindow(gpa, opts);
        defer restored.deinit();
        try t.expectEqual(100001, restored.committed_seq);
        try t.expectEqual(49990, restored.history_ids.cut);
        try t.expectEqual(10, restored.history.items.len);
        try t.expectEqual(10, restored.locations.items.len);
        try t.expectEqual(49991, restored.history_ids.id(1));
        try t.expectEqual(5, restored.receipts.items.len);
        try t.expectEqualStrings("reply", restored.history.getLast().assistant);
        const disk = &j.disk.?;
        const cache = try dir.dir.statFile(t.io, "checkpoint.json", .{});
        try t.expect(cache.size < 16384);
        try t.expect(disk.segments.items.len > 2);
        try t.expectEqual(1, disk.history_reads.segments);
        std.debug.print("segments={d} read={d} bytes={d} checkpoint={d}\n", .{ disk.segments.items.len, disk.history_reads.segments, disk.history_reads.bytes, cache.size });

        const req = (try j.step(&restored, .{ .now_ms = 2, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(25001), .text = "search" } } } }, .none))[1].model;
        const code =
            \\const first=(await tools.history.search("input",0,1)).structuredContent;
            \\const second=(await tools.history.search("input",first.next_offset,1)).structuredContent;
            \\const hit=second.items[0];
            \\return [first.items[0].seq,hit.seq,first.through===second.through,(await tools.read({path:hit.uri})).structuredContent.text]
        ;
        const args = try std.json.Stringify.valueAlloc(gpa, .{ .code = code }, .{});
        defer gpa.free(args);
        const next = try j.step(&restored, .{ .now_ms = 3, .data = .{ .result = .{ .model_response = .{ .ticket = req.ticket, .value = .{ .calls = &.{.{ .name = "execute", .arguments = args }} } } } } }, .none);
        const messages = next[0].model.messages;
        try t.expectEqualStrings("[1,3,true,\"input\"]", messages[messages.len - 1].result.value.text);
        try t.expectEqual(13, restored.history.items.len);

        _ = try j.step(&restored, .{ .now_ms = 4, .data = .{ .result = .{ .model_response = .{ .ticket = next[0].model.ticket, .value = .{ .text = "done" } } } } }, .none);
        try j.saveCheckpoint(&restored);
    }
    // The first read after reopening must use the restored index, without
    // relying on the preceding search or its short-lived text cache.
    var j = try api.journal.Journal.open(gpa, t.io, dir.dir, tid);
    defer j.deinit(gpa);
    var restored = try j.restoreWindow(gpa, opts);
    defer restored.deinit();
    const disk = &j.disk.?;
    try t.expectEqual(1, disk.history_reads.segments);
    const indexed = try dir.dir.statFile(t.io, "checkpoint.json", .{});
    try t.expect(indexed.size < 32768);
    std.debug.print("reopened points={d} checkpoint={d}\n", .{ j.archive_index.points.items.len, indexed.size });
    const prompt = (try j.step(&restored, .{ .now_ms = 5, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(25002), .text = "read" } } } }, .none))[1].model;
    const reads = disk.history_reads.segments;
    const random =
        \\const read=async n=>(await tools.read({path:"history://"+n})).structuredContent.text;
        \\return [await read(599),await read(600),await read(25001),await read(49989)]
    ;
    const lookup = try std.json.Stringify.valueAlloc(gpa, .{ .code = random }, .{});
    defer gpa.free(lookup);
    const follow = try j.step(&restored, .{ .now_ms = 6, .data = .{ .result = .{ .model_response = .{ .ticket = prompt.ticket, .value = .{ .calls = &.{.{ .name = "execute", .arguments = lookup }} } } } } }, .none);
    const replies = follow[0].model.messages;
    try t.expectEqualStrings("[\"boundary\",\"reply\",\"middle\",\"last\"]", replies[replies.len - 1].result.value.text);
    const count = disk.history_reads.segments - reads;
    std.debug.print("four indexed reads: {d} segments\n", .{count});
    try t.expect(count >= 4 and count <= 8);
}
