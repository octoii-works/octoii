const std = @import("std");
const t = std.testing;
const io = t.io;
const Thread = @import("../thread.zig").Thread;
const Output = @import("../thread.zig").Output;
const Disk = @import("../native/store.zig").DiskStore;
const ids = @import("../ids.zig");
const s = @import("../storage.zig");
const id = ids.ThreadId.init(0x019b8a120000, 1);

fn init() !Thread {
    return Thread.init(t.allocator, .{ .id = id, .model = .{ .provider = "example", .id = "model" }, .durable = true });
}

fn prompt(th: *Thread, key: ?[]const u8, text: []const u8) ![]const Output {
    return th.step(.{ .prompt = .{ .timestamp = 42, .request_id = key, .content = &.{.{ .text = .{ .text = text } }} } });
}

fn answer(th: *Thread, ticket: ids.Ticket, text: []const u8) !s.Commit {
    const batch = try th.step(.{ .model_event = .{ .ticket = ticket, .timestamp = 43, .data = .{ .finished = .{
        .content = &.{.{ .text = .{ .text = text } }},
        .usage = .{ .input = 2, .output = 1 },
    } } } });
    return batch[0].effect.commit;
}

fn ack(disk: *Disk, th: *Thread, c: s.Commit) ![]const Output {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    return th.step(.{ .committed = try disk.commit(arena.allocator(), c) });
}

fn load(disk: *Disk, th: *Thread, request: s.Load) ![]const Output {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    return th.step(.{ .loaded = try disk.load(arena.allocator(), request) });
}

fn restore(disk: *Disk, th: *Thread) ![]const Output {
    return load(disk, th, (try th.restore(70))[0].effect.load);
}

fn uncertain(th: *Thread, c: s.Commit) !s.Load {
    const outputs = try th.step(.{ .commit_failed = .{ .ticket = c.ticket, .kind = .unknown } });
    return outputs[0].effect.load;
}

test "durable input waits for a matching receipt and preserves exact retry bytes" {
    var th = try init();
    defer th.deinit();
    const outputs = try prompt(&th, "a", "first");
    try t.expectEqual(1, outputs.len);
    const c = outputs[0].effect.commit;
    try t.expectEqual(.waiting, th.status());
    try t.expectEqual(0, th.history().len);
    try t.expectError(error.Busy, prompt(&th, "b", "second"));
    var wrong = c.receipt();
    wrong.position.offset += 1;
    try t.expectEqual(0, (try th.step(.{ .committed = wrong })).len);
    const retry = (try th.step(.{ .commit_failed = .{ .ticket = c.ticket, .kind = .unpublished } }))[0].effect.commit;
    try t.expectEqualStrings(c.state, retry.state);
    try t.expectEqualStrings(c.history, retry.history);
    try t.expectEqual(try c.ticket.retry(), retry.ticket);
    try t.expectEqual(0, (try th.step(.{ .committed = c.receipt() })).len);
    const receipt = retry.receipt();
    const done = try th.step(.{ .committed = receipt });
    try t.expectEqual(5, done.len);
    try t.expectEqual(2, done[0].event.committed.entries.len);
    try t.expectEqual(done[1].event.input_accepted.turn, done[2].event.turn_start);
    try t.expectEqual(done[3].event.step_start, done[4].effect.model.ticket);
    try t.expectEqual(0, (try th.step(.{ .committed = receipt })).len);
}

test "native commits recover from both sides of the publication boundary" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    {
        var disk = try Disk.open(io, tmp.dir, id);
        defer disk.deinit();
        try t.expectError(error.WriterBusy, Disk.open(io, tmp.dir, id));
        var th = try init();
        defer th.deinit();
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const first = (try prompt(&th, "a", "hello"))[0].effect.commit;
        disk.interrupt = .after_history;
        try t.expectError(error.OutcomeUnknown, disk.commit(arena.allocator(), first));
        const verification = try uncertain(&th, first);
        try t.expectEqual(0, (try th.step(.{ .committed = first.receipt() })).len);
        const retry = (try load(&disk, &th, verification))[0].effect.commit;
        const ticket = (try ack(&disk, &th, retry))[4].effect.model.ticket;
        const end = try answer(&th, ticket, "hello again");
        disk.interrupt = .after_rename;
        try t.expectError(error.OutcomeUnknown, disk.commit(arena.allocator(), end));
        const released = try load(&disk, &th, try uncertain(&th, end));
        try t.expectEqual(.completed, released[4].event.turn_end.status);
    }
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var th = try init();
    defer th.deinit();
    try t.expectEqual(0, (try restore(&disk, &th)).len);
    try t.expectEqual(4, th.history().len);
    try t.expectEqual(2, th.usage.input.?);
    try t.expectEqual(1, (try prompt(&th, "a", "hello")).len);
    try t.expectEqual(.request_conflict, (try prompt(&th, "a", "changed"))[0].event.input_rejected.kind);
    const next = try ack(&disk, &th, (try prompt(&th, null, "continue"))[0].effect.commit);
    try t.expectEqualStrings("hello again", next[4].effect.model.items[1].assistant.content[0].text.text);
}

test "steering survives restart, stale attempts and abandoned complete lines" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var original: ids.Ticket = undefined;
    var queued: ids.EntryId = undefined;
    {
        var disk = try Disk.open(io, tmp.dir, id);
        defer disk.deinit();
        var th = try init();
        defer th.deinit();
        original = (try ack(&disk, &th, (try prompt(&th, "a", "first"))[0].effect.commit))[4].effect.model.ticket;
        const p = th.position;
        queued = (try ack(&disk, &th, (try prompt(&th, "b", "extra"))[0].effect.commit))[1].event.input_accepted.entry;
        try t.expectEqual(p.offset, th.position.offset);
        disk.interrupt = .after_history;
        try t.expectError(error.OutcomeUnknown, ack(&disk, &th, try answer(&th, original, "not published")));
    }
    {
        var disk = try Disk.open(io, tmp.dir, id);
        defer disk.deinit();
        var th = try init();
        defer th.deinit();
        const retry = (try restore(&disk, &th))[0].effect.commit;
        try t.expectEqual(0, retry.history.len);
        const release = try ack(&disk, &th, retry);
        try t.expectEqual(3, release.len);
        const request = release[2].effect.model;
        try t.expectEqual(1, request.items.len);
        try t.expectEqual(try original.retry(), request.ticket);
        const ticket = request.ticket;
        try t.expectEqual(queued, (try prompt(&th, "b", "extra"))[0].event.input_accepted.entry);
        try t.expectEqual(0, (try th.step(.{ .model_event = .{ .ticket = original, .timestamp = 0, .data = .{ .finished = .{} } } })).len);
        const continued = try ack(&disk, &th, try answer(&th, ticket, "published"));
        try t.expectEqual(ticket, continued[0].event.retry_end);
        const next = continued[continued.len - 1].effect.model;
        try t.expectEqual(queued, next.cutoff);
        try t.expectEqualStrings("extra", next.items[2].user.content[0].text.text);
        _ = try ack(&disk, &th, try answer(&th, next.ticket, "done"));
    }
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var th = try init();
    defer th.deinit();
    _ = try restore(&disk, &th);
    try t.expectEqual(6, th.history().len);
    try t.expectEqualStrings("published", th.history()[2].data.message.assistant.content[0].text.text);
    try t.expectEqual(queued, th.history()[3].id);
}

test "restart after cancellation intent only publishes terminal facts" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var unprocessed: ids.EntryId = undefined;
    {
        var th = try init();
        defer th.deinit();
        const turn = (try ack(&disk, &th, (try prompt(&th, null, "start"))[0].effect.commit))[2].event.turn_start;
        unprocessed = (try ack(&disk, &th, (try prompt(&th, "q", "extra"))[0].effect.commit))[1].event.input_accepted.entry;
        const intent = try th.step(.{ .cancel = .{ .turn = turn, .timestamp = 11 } });
        try t.expectEqual(1, intent.len);
        const out = try ack(&disk, &th, intent[0].effect.commit);
        try t.expectEqual(3, out.len);
        try t.expect(out[1].effect == .cancel);
        try t.expect(out[2].effect == .commit);
    }
    {
        var th = try init();
        defer th.deinit();
        const end = try ack(&disk, &th, (try restore(&disk, &th))[0].effect.commit);
        for (end) |output| try t.expect(output == .event);
        try t.expectEqual(.cancelled, end[end.len - 1].event.turn_end.status);
        try t.expectEqual(unprocessed, end[end.len - 1].event.turn_end.unprocessed[0]);
    }
    var th = try init();
    defer th.deinit();
    try t.expectEqual(0, (try restore(&disk, &th)).len);
    try t.expectEqual(unprocessed, (try prompt(&th, "q", "extra"))[0].event.input_accepted.entry);
    const request = (try ack(&disk, &th, (try prompt(&th, null, "new"))[0].effect.commit))[4].effect.model;
    try t.expectEqual(2, request.items.len);
}

test "real 8 MiB split rolls a whole commit and recovers the first receipt" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    const text = try t.allocator.alloc(u8, 940 * 1024);
    defer t.allocator.free(text);
    @memset(text, 'a');
    {
        var th = try init();
        defer th.deinit();
        for (0..9) |i| {
            const input = (try prompt(&th, if (i == 0) "first" else null, text))[0].effect.commit;
            const ticket = (try ack(&disk, &th, input))[4].effect.model.ticket;
            _ = try ack(&disk, &th, try answer(&th, ticket, "ok"));
        }
        try t.expectEqual(2, th.position.segment);
    }
    var th = try init();
    defer th.deinit();
    try t.expectEqual(0, (try restore(&disk, &th)).len);
    try t.expectEqual(28, th.history().len);
    try t.expectEqual(1, @backingInt((try prompt(&th, "first", text))[0].event.input_accepted.entry));
    try t.expectEqual(2, th.position.segment);
}

test "lost acknowledgement checks bytes even for a same-size replacement" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var th = try init();
    defer th.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const first = (try prompt(&th, "id", "hello"))[0].effect.commit;
    _ = try disk.commit(arena.allocator(), first);
    const verify = try uncertain(&th, first);
    const file = try disk.history.openFile(io, "000001.jsonl", .{ .mode = .read_write });
    defer file.close(io);
    try file.writePositionalAll(io, "j", std.mem.find(u8, first.history, "hello").?);
    try t.expectError(error.Conflict, load(&disk, &th, verify));
    try t.expectEqual(.waiting, th.status());
    try t.expectEqual(0, th.history().len);
    try file.setLength(io, 4);
    var second = try init();
    defer second.deinit();
    try t.expectError(error.Corrupt, restore(&disk, &second));
}

test "fuzz bounded state and history decoders" {
    try t.fuzz({}, struct {
        fn check(_: void, smith: *t.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(t.allocator);
            defer arena.deinit();
            var bytes: [1024]u8 = undefined;
            const input = bytes[0..smith.slice(&bytes)];
            _ = s.codec.decodeState(arena.allocator(), input) catch {};
            _ = s.codec.decodeLine(arena.allocator(), input) catch {};
        }
    }.check, .{});
}

test "missing state cannot authorize replacing an existing history" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    {
        var disk = try Disk.open(io, tmp.dir, id);
        defer disk.deinit();
        var thread = try init();
        defer thread.deinit();
        _ = try ack(&disk, &thread, (try prompt(&thread, null, "preserve"))[0].effect.commit);
        try disk.dir.deleteFile(io, "state.json");
    }
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var fresh = try init();
    defer fresh.deinit();
    try t.expectError(error.MissingState, ack(&disk, &fresh, (try prompt(&fresh, null, "replace"))[0].effect.commit));
    const data = try disk.history.readFileAlloc(io, "000001.jsonl", t.allocator, .limited(4096));
    defer t.allocator.free(data);
    try t.expect(std.mem.find(u8, data, "preserve") != null);
}

test "state golden, wrong version and same-position confirmation" {
    var th = try init();
    defer th.deinit();
    const first = (try prompt(&th, "x", "hello"))[0].effect.commit;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const state = try s.codec.decodeState(a, first.state);
    try t.expectEqualStrings(first.state, try s.codec.stateBytes(a, state));
    try t.expectEqualStrings(
        \\{"version":1,"id":"019b8a12000070008000000000000001","position":{"revision":"1","segment":1,"offset":"0"},"nextId":"1","updatedAt":42,"config":{"revision":"0"},"usage":{},"compaction":null,"codeStore":null,"execution":null}
    , try s.codec.stateBytes(a, .{ .id = id, .position = .{ .revision = 1 }, .next_id = 1, .updated_at = 42, .usage = .{}, .execution = null }));
    const bad = try a.dupe(u8, first.state);
    bad[11] = '9';
    try t.expectError(error.UnsupportedVersion, s.codec.decodeState(a, bad));
    const confirm = first.receipt();
    _ = try th.step(.{ .committed = confirm });
    const second = (try prompt(&th, "y", "more"))[0].effect.commit;
    try t.expectEqual(confirm.position.offset, second.position.offset);
    try t.expectEqual(0, (try th.step(.{ .committed = confirm })).len);
    try t.expectEqual(.waiting, th.status());
    _ = try th.step(.{ .committed = second.receipt() });
    try t.expectEqual(.running, th.status());
}

fn allocationScenario(gpa: std.mem.Allocator) !void {
    const options = @import("../thread.zig").Options{
        .id = id,
        .model = .{ .provider = "example", .id = "model" },
        .durable = true,
    };
    var th = try Thread.init(gpa, options);
    defer th.deinit();
    const c = (try prompt(&th, "test", "message"))[0].effect.commit;
    var restored = try Thread.init(gpa, options);
    defer restored.deinit();
    const request = (try restored.restore(54))[0].effect.load;
    const retry = (try restored.step(.{ .loaded = .{ .ticket = request.ticket, .result = .{
        .snapshot = .{ .state = c.state, .segments = &.{c.history} },
    } } }))[0].effect.commit;
    const released = try restored.step(.{ .committed = retry.receipt() });
    try t.expectEqual(2, released[2].effect.model.ticket.attempt);
    _ = try answer(&restored, released[2].effect.model.ticket, "done");
}

test "candidate and restore allocation failures release both arenas" {
    try t.checkAllAllocationFailures(t.allocator, allocationScenario, .{});
}

test "repeated restart keeps one logical call and stops after five retries" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var th = try init();
    defer th.deinit();
    const c = (try prompt(&th, "question", "hello"))[0].effect.commit;
    var state = c.state;
    const original = (try s.codec.decodeState(a, state)).execution.?.ticket;
    for (1..7) |attempt| {
        var fresh = try init();
        defer fresh.deinit();
        const load_request = (try fresh.restore(120))[0].effect.load;
        const action = try fresh.step(.{ .loaded = .{ .ticket = load_request.ticket, .result = .{
            .snapshot = .{ .state = state, .segments = &.{c.history} },
        } } });
        try t.expectEqual(1, action.len);
        const commit = action[0].effect.commit;
        state = try a.dupe(u8, commit.state);
        const outputs = try fresh.step(.{ .committed = commit.receipt() });
        if (attempt == 6) {
            try t.expectEqual(.failed, outputs[outputs.len - 1].event.turn_end.status);
            try t.expect((try s.codec.decodeState(a, state)).execution == null);
            for (outputs) |item| try t.expect(item == .event);
        } else {
            const next = outputs[2].effect.model.ticket;
            try t.expectEqual(original.id, next.id);
            try t.expectEqual(attempt + 1, next.attempt);
        }
    }
}

test "wrong bindings and invalid snapshots do not install partially restored data" {
    var th = try init();
    defer th.deinit();
    const c = (try prompt(&th, null, "hello"))[0].effect.commit;
    var second = try Thread.init(t.allocator, .{
        .id = id,
        .model = .{ .provider = "example", .id = "different" },
        .durable = true,
    });
    defer second.deinit();
    const request = (try second.restore(13))[0].effect.load;
    const snapshot: s.Snapshot = .{ .state = c.state, .segments = &.{c.history} };
    try t.expectError(error.BindingMismatch, second.step(.{ .loaded = .{
        .ticket = request.ticket,
        .result = .{ .snapshot = snapshot },
    } }));
    try t.expectEqual(0, second.history().len);
    try t.expectEqual(.waiting, second.status());
    const bad = try t.allocator.dupe(u8, c.history);
    defer t.allocator.free(bad);
    bad[bad.len - 1] = ' ';
    try t.expectError(error.Corrupt, second.step(.{ .loaded = .{
        .ticket = request.ticket,
        .result = .{ .snapshot = .{ .state = c.state, .segments = &.{bad} } },
    } }));
    try t.expectEqual(0, second.history().len);
}

test "failed attempt usage survives a reload without replaying the failure" {
    var th = try init();
    defer th.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const start = (try prompt(&th, "a", "question"))[0].effect.commit;
    const history = try a.dupe(u8, start.history);
    const ticket = (try th.step(.{ .committed = start.receipt() }))[4].effect.model.ticket;
    const failed = (try th.step(.{ .model_event = .{
        .ticket = ticket,
        .timestamp = 2,
        .data = .{ .finished = .{ .status = .failed, .usage = .{ .input = 15, .output = 0 } } },
    } }))[0].effect.commit;
    var fresh = try init();
    defer fresh.deinit();
    const request = (try fresh.restore(10))[0].effect.load;
    const output = try fresh.step(.{ .loaded = .{ .ticket = request.ticket, .result = .{ .snapshot = .{
        .state = failed.state,
        .segments = &.{try std.mem.concat(a, u8, &.{ history, failed.history })},
    } } } });
    try t.expectEqual(0, output.len);
    try t.expectEqual(15, fresh.usage.input.?);
    try t.expectEqual(0, fresh.usage.output.?);
    try t.expectEqual(.failed, fresh.history()[3].data.turn_end.status);
}

test "a definitive storage rejection cannot be acknowledged as the next prompt" {
    var th = try init();
    defer th.deinit();
    const stale = (try prompt(&th, "q", "hello"))[0].effect.commit.receipt();
    const out = try th.step(.{ .commit_failed = .{ .ticket = stale.ticket, .kind = .unpublished, .retry = false } });
    try t.expectEqual(.storage, out[0].event.input_rejected.kind);
    try t.expectEqual(.idle, th.status());
    try t.expectEqual(0, th.history().len);
    const next = (try prompt(&th, "q", "hello"))[0].effect.commit;
    try t.expect(stale.ticket.id != next.ticket.id);
    try t.expectEqual(0, (try th.step(.{ .committed = stale })).len);
    const turn = (try th.step(.{ .committed = next.receipt() }))[2].event.turn_start;
    const extra = (try prompt(&th, "extra", "guide"))[0].effect.commit;
    _ = try th.step(.{ .commit_failed = .{ .ticket = extra.ticket, .kind = .unpublished, .retry = false } });
    try t.expectEqual(turn, th.currentTurn().?);
    try t.expectEqual(0, th.steering.items.len);
}

test "a persisted retry restores its deadline and frozen options before the next dispatch" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var options = @import("../thread.zig").Options{
        .id = id,
        .model = .{ .provider = "demo", .id = "a" },
        .durable = true,
        .source = "provider-source-a",
        .model_options = .{ .max_output_tokens = 1024 },
        .retry_policy = .{ .max_retries = 2 },
    };
    var th = try Thread.init(t.allocator, options);
    defer th.deinit();
    const start = (try prompt(&th, "id", "hello"))[0].effect.commit;
    const initial = try a.dupe(u8, start.history);
    const first = (try th.step(.{ .committed = start.receipt() }))[4].effect.model;
    const scheduled = try th.step(.{ .model_event = .{ .ticket = first.ticket, .timestamp = 100, .data = .{ .finished = .{
        .failure = .{ .kind = .overloaded, .message = "busy" },
        .status = .failed,
        .usage = .{ .input = 1, .cost = .{ .source = .provider, .total = 0.01 } },
    } } } });
    try t.expectEqual(1, scheduled.len);
    const wait = scheduled[0].effect.commit;
    const snapshot: s.Snapshot = .{ .state = try a.dupe(u8, wait.state), .segments = &.{try std.mem.concat(a, u8, &.{ initial, wait.history })} };
    const timer = (try th.step(.{ .committed = wait.receipt() }))[2].effect.timer;
    options.model_options.max_output_tokens = 12;
    options.retry_policy.max_retries = 0;
    var fresh = try Thread.init(t.allocator, options);
    defer fresh.deinit();
    const request = (try fresh.restore(2000))[0].effect.load;
    const restored = try fresh.step(.{ .loaded = .{ .ticket = request.ticket, .result = .{ .snapshot = snapshot } } });
    try t.expectEqual(timer, restored[0].effect.timer);
    const wake = (try fresh.step(.{ .wake = .{ .ticket = timer.ticket, .timestamp = 2100 } }))[0].effect.commit;
    const retried = (try fresh.step(.{ .committed = wake.receipt() }))[2].effect.model;
    try t.expectEqual(first.cutoff, retried.cutoff);
    try t.expectEqual(1024, retried.options.max_output_tokens.?);
    try t.expectEqual(2, fresh.active.?.policy.max_retries);
    try t.expectEqual(0.01, fresh.usage.provider_usd.?);
    const complete = try answer(&fresh, retried.ticket, "done");
    _ = try fresh.step(.{ .committed = complete.receipt() });
    const another = (try prompt(&fresh, null, "new"))[0].effect.commit;
    const next = (try fresh.step(.{ .committed = another.receipt() }))[4].effect.model;
    try t.expectEqual(12, next.options.max_output_tokens.?);
    try t.expectEqual(0, fresh.active.?.policy.max_retries);
    options.source = "provider-source-b";
    var wrong = try Thread.init(t.allocator, options);
    defer wrong.deinit();
    const wrong_load = (try wrong.restore(99))[0].effect.load;
    try t.expectError(error.BindingMismatch, wrong.step(.{ .loaded = .{ .ticket = wrong_load.ticket, .result = .{ .snapshot = snapshot } } }));
}

test "summary marker is atomic, restart reads the suffix and fork owns local coordinates" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var th = try init();
    defer th.deinit();
    for ([_][]const u8{ "first", "second", "third" }) |text| {
        const start = try ack(&disk, &th, (try prompt(&th, text, text))[0].effect.commit);
        _ = try ack(&disk, &th, try answer(&th, start[4].effect.model.ticket, text));
    }
    const begin = (try th.step(.{ .compact = .{ .timestamp = 51, .keep_recent_tokens = 1 } }))[0].effect.commit;
    const launch = try ack(&disk, &th, begin);
    try t.expectEqual(.summary, launch[2].effect.model.purpose);
    try t.expectEqual(4, launch[2].effect.model.items.len);
    try t.expectEqual(0, launch[2].effect.model.tools.len);
    var resumed = try init();
    defer resumed.deinit();
    const interrupted = try ack(&disk, &resumed, (try restore(&disk, &resumed))[0].effect.commit);
    try t.expectEqual(1, interrupted.len);
    try t.expectEqual(.interrupted, interrupted[0].event.committed.entries[0].data.usage.status);
    try t.expectEqual(.idle, resumed.status());
    try t.expectEqual(6, resumed.context.items.len);
    const manual = try ack(&disk, &resumed, (try resumed.step(.{ .compact = .{ .timestamp = 52, .keep_recent_tokens = 1 } }))[0].effect.commit);
    const req = manual[2].effect.model;
    try t.expect(req.ticket.id != launch[2].effect.model.ticket.id);
    const publish = try answer(&resumed, req.ticket, "  ## Progress\nBoth done.  ");
    try t.expect(resumed.compaction == null);
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    _ = try disk.commit(arena.allocator(), publish);
    const done = try load(&disk, &resumed, try uncertain(&resumed, publish));
    try t.expectEqual(.completed, done[1].event.compaction_end);
    try t.expectEqual(8, resumed.usage.input.?);
    try t.expectEqual(3, resumed.context.items.len);
    var fresh = try init();
    defer fresh.deinit();
    const loaded = try disk.load(arena.allocator(), (try fresh.restore(52))[0].effect.load);
    try t.expect(loaded.result.snapshot.start.offset > 0);
    try t.expectEqual(0, (try fresh.step(.{ .loaded = loaded })).len);
    try t.expectEqualStrings("<summary>\n## Progress\nBoth done.\n</summary>", fresh.context.items[0].user.content[0].text.text);
    try t.expectEqualStrings("third", fresh.context.items[1].user.content[0].text.text);
    const old = try load(&disk, &fresh, (try prompt(&fresh, "first", "first"))[0].effect.load);
    try t.expectEqual(1, @backingInt(old[0].event.input_accepted.entry));
    const changed = try load(&disk, &fresh, (try prompt(&fresh, "first", "changed"))[0].effect.load);
    try t.expectEqual(.request_conflict, changed[0].event.input_rejected.kind);
    const child_id = ids.ThreadId.init(100, 7);
    const opts = @import("../thread.zig").Options{ .id = child_id, .model = fresh.model, .durable = true };
    var child_disk = try Disk.open(io, tmp.dir, child_id);
    defer child_disk.deinit();
    var child = try Thread.init(t.allocator, opts);
    defer child.deinit();
    const copy = (try child.forkFrom(&fresh, 55))[0].effect.commit;
    try t.expectEqual(1, (try ack(&child_disk, &child, copy)).len);
    try t.expectEqual(3, child.history().len);
    try t.expect(child.history()[0].request_id == null);
    try t.expectEqual(0, child.history()[2].data.compaction.from.offset);
    try t.expectEqual(null, child.usage.input);
    var reopened = try Thread.init(t.allocator, opts);
    defer reopened.deinit();
    try t.expectEqual(0, (try restore(&child_disk, &reopened)).len);
    const next = try ack(&child_disk, &reopened, (try prompt(&reopened, "third", "new"))[0].effect.commit);
    try t.expectEqual(4, next[4].effect.model.items.len);
    try t.expectEqualStrings("new", next[4].effect.model.items[3].user.content[0].text.text);
    try t.expectEqual(3, fresh.context.items.len);
    const again = try ack(&disk, &fresh, (try fresh.step(.{ .compact = .{ .timestamp = 60, .keep_recent_tokens = 0 } }))[0].effect.commit);
    const final = try answer(&fresh, again[2].effect.model.ticket, "New summary");
    _ = try ack(&disk, &fresh, final);
    var empty = try init();
    defer empty.deinit();
    _ = try restore(&disk, &empty);
    try t.expectEqual(1, empty.context.items.len);
    try t.expectEqualStrings("<summary>\nNew summary\n</summary>", empty.context.items[0].user.content[0].text.text);
    try t.expectError(error.NothingToCompact, empty.step(.{ .compact = .{ .timestamp = 61 } }));
}

test "summary JSONL golden vector" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const line =
        \\{"id":"128","timestamp":42,"type":"compaction","summary":"## Goal\nTest","from":{"segment":2,"offset":"32768"}}
    ;
    const row = try s.codec.decodeLine(arena.allocator(), line);
    try t.expectEqualStrings(line ++ "\n", try s.codec.historyBytes(arena.allocator(), &.{row}));
}
