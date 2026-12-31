const std = @import("std");
const t = std.testing;
const io = t.io;
const Thread = @import("../thread.zig").Thread;
const Output = @import("../thread.zig").Output;
const Disk = @import("../native/store.zig").DiskStore;
const ids = @import("../ids.zig");
const s = @import("../storage.zig");
pub const id = ids.ThreadId.init(0x019b8a120000, 1);

pub fn init() !Thread {
    return Thread.init(t.allocator, .{ .id = id, .model = .{ .provider = "example", .id = "model" }, .durable = true });
}

pub fn prompt(th: *Thread, key: ?[]const u8, text: []const u8) ![]const Output {
    return th.step(.{ .prompt = .{ .timestamp = 42, .request_id = key, .content = &.{.{ .text = .{ .text = text } }} } });
}

pub fn answer(th: *Thread, ticket: ids.Ticket, text: []const u8) !s.Commit {
    const batch = try th.step(.{ .model_event = .{ .ticket = ticket, .timestamp = 43, .data = .{ .finished = .{
        .content = &.{.{ .text = .{ .text = text } }},
        .usage = .{ .input = 2, .output = 1 },
    } } } });
    return batch[0].effect.commit;
}

pub fn ack(disk: *Disk, th: *Thread, c: s.Commit) ![]const Output {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    return th.step(.{ .committed = try disk.commit(arena.allocator(), c) });
}

pub fn load(disk: *Disk, th: *Thread, request: s.Load) ![]const Output {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    return th.step(.{ .loaded = try disk.load(arena.allocator(), request) });
}

pub fn restore(disk: *Disk, th: *Thread) ![]const Output {
    return load(disk, th, (try th.restore(70))[0].effect.load);
}

pub fn uncertain(th: *Thread, c: s.Commit) !s.Load {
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
    try t.expectEqual(2, th.store.usage.input.?);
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
        const p = th.store.position;
        queued = (try ack(&disk, &th, (try prompt(&th, "b", "extra"))[0].effect.commit))[1].event.input_accepted.entry;
        try t.expectEqual(p.offset, th.store.position.offset);
        disk.interrupt = .after_history;
        try t.expectError(error.OutcomeUnknown, ack(&disk, &th, try answer(&th, original, "not published")));
    }
    {
        var disk = try Disk.open(io, tmp.dir, id);
        defer disk.deinit();
        var th = try init();
        defer th.deinit();
        const retry = (try restore(&disk, &th))[0].effect.commit;
        try t.expect(std.mem.find(u8, retry.history, "\"interrupted\"") != null);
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
    try t.expectEqual(7, th.history().len);
    try t.expectEqual(.interrupted, th.history()[2].data.usage.status);
    try t.expectEqualStrings("published", th.history()[3].data.message.assistant.content[0].text.text);
    try t.expectEqual(queued, th.history()[4].id);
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
        try t.expectEqual(2, th.store.position.segment);
    }
    var th = try init();
    defer th.deinit();
    try t.expectEqual(0, (try restore(&disk, &th)).len);
    try t.expectEqual(28, th.history().len);
    try t.expectEqual(1, @backingInt((try prompt(&th, "first", text))[0].event.input_accepted.entry));
    try t.expectEqual(2, th.store.position.segment);

    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: @import("../native/fs.zig").NativeFS = .{};
    const root = try disk.history.realPathFileAlloc(io, ".", a);
    const result = try @import("../tools.zig").execute(.{ .fs = fs.interface("disk"), .cwd = root }, io, a, .{
        .name = "grep",
        .ticket = .{ .id = @fromBackingInt(1) },
        .arguments = try std.json.parseFromSliceLeaky(std.json.Value, a,
            \\{"pattern":"first","literal":true,"path":"000001.jsonl"}
        , .{}),
    }, 0);
    try t.expectEqual(.completed, result.status);
    const matches = result.structured_output.?.object.get("matches").?.array.items;
    try t.expectEqual(1, matches.len);
    try t.expect(std.mem.containsAtLeast(u8, matches[0].object.get("text").?.string, 1, "\"requestId\":\"first\""));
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
    var history = c.history;
    const original = (try s.codec.decodeState(a, state)).execution.?.ticket;
    for (1..7) |attempt| {
        var fresh = try init();
        defer fresh.deinit();
        const load_request = (try fresh.restore(120))[0].effect.load;
        const action = try fresh.step(.{ .loaded = .{ .ticket = load_request.ticket, .result = .{
            .snapshot = .{ .state = state, .segments = &.{history} },
        } } });
        try t.expectEqual(1, action.len);
        const commit = action[0].effect.commit;
        state = try a.dupe(u8, commit.state);
        history = try std.mem.concat(a, u8, &.{ history, commit.history });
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
    try t.expectEqual(15, fresh.store.usage.input.?);
    try t.expectEqual(0, fresh.store.usage.output.?);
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
    try t.expectEqual(0, th.store.steering.items.len);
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
    try t.expectEqual(2, fresh.phase.active.policy.max_retries);
    try t.expectEqual(0.01, fresh.store.usage.provider_usd.?);
    const complete = try answer(&fresh, retried.ticket, "done");
    _ = try fresh.step(.{ .committed = complete.receipt() });
    const another = (try prompt(&fresh, null, "new"))[0].effect.commit;
    const next = (try fresh.step(.{ .committed = another.receipt() }))[4].effect.model;
    try t.expectEqual(12, next.options.max_output_tokens.?);
    try t.expectEqual(0, fresh.phase.active.policy.max_retries);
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
    try t.expectEqual(6, resumed.store.context.items.len);
    const manual = try ack(&disk, &resumed, (try resumed.step(.{ .compact = .{ .timestamp = 52, .keep_recent_tokens = 1 } }))[0].effect.commit);
    const req = manual[2].effect.model;
    try t.expect(req.ticket.id != launch[2].effect.model.ticket.id);
    const publish = try answer(&resumed, req.ticket, "  ## Progress\nBoth done.  ");
    try t.expect(resumed.store.compaction == null);
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    _ = try disk.commit(arena.allocator(), publish);
    const done = try load(&disk, &resumed, try uncertain(&resumed, publish));
    try t.expectEqual(.completed, done[1].event.compaction_end);
    try t.expectEqual(8, resumed.store.usage.input.?);
    try t.expectEqual(3, resumed.store.context.items.len);
    var fresh = try init();
    defer fresh.deinit();
    const loaded = try disk.load(arena.allocator(), (try fresh.restore(52))[0].effect.load);
    try t.expect(loaded.result.snapshot.start.offset > 0);
    try t.expectEqual(0, (try fresh.step(.{ .loaded = loaded })).len);
    try t.expectEqualStrings("<summary>\n## Progress\nBoth done.\n</summary>", fresh.store.context.items[0].user.content[0].text.text);
    try t.expectEqualStrings("third", fresh.store.context.items[1].user.content[0].text.text);
    const old = try load(&disk, &fresh, (try prompt(&fresh, "first", "first"))[0].effect.load);
    try t.expectEqual(1, @backingInt(old[0].event.input_accepted.entry));
    const changed = try load(&disk, &fresh, (try prompt(&fresh, "first", "changed"))[0].effect.load);
    try t.expectEqual(.request_conflict, changed[0].event.input_rejected.kind);
    const child_id = ids.ThreadId.init(100, 7);
    const opts = @import("../thread.zig").Options{ .id = child_id, .model = fresh.settings.model, .durable = true };
    var child_disk = try Disk.open(io, tmp.dir, child_id);
    defer child_disk.deinit();
    var child = try Thread.init(t.allocator, opts);
    defer child.deinit();
    const copy = (try child.forkFrom(&fresh, 55))[0].effect.commit;
    try t.expectEqual(1, (try ack(&child_disk, &child, copy)).len);
    try t.expectEqual(3, child.history().len);
    try t.expect(child.history()[0].request_id == null);
    try t.expectEqual(0, child.history()[2].data.compaction.from.offset);
    try t.expectEqual(null, child.store.usage.input);
    var reopened = try Thread.init(t.allocator, opts);
    defer reopened.deinit();
    try t.expectEqual(0, (try restore(&child_disk, &reopened)).len);
    const next = try ack(&child_disk, &reopened, (try prompt(&reopened, "third", "new"))[0].effect.commit);
    try t.expectEqual(4, next[4].effect.model.items.len);
    try t.expectEqualStrings("new", next[4].effect.model.items[3].user.content[0].text.text);
    try t.expectEqual(3, fresh.store.context.items.len);
    const again = try ack(&disk, &fresh, (try fresh.step(.{ .compact = .{ .timestamp = 60, .keep_recent_tokens = 0 } }))[0].effect.commit);
    const final = try answer(&fresh, again[2].effect.model.ticket, "New summary");
    _ = try ack(&disk, &fresh, final);
    var empty = try init();
    defer empty.deinit();
    _ = try restore(&disk, &empty);
    try t.expectEqual(1, empty.store.context.items.len);
    try t.expectEqualStrings("<summary>\nNew summary\n</summary>", empty.store.context.items[0].user.content[0].text.text);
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

test "restart on both sides of publication resumes accepted work once and refreshes instructions" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const Mem = @import("../env/memory.zig").MemoryFS;
    const Env = @import("../env.zig").ExecutionEnv;
    const discover = @import("../env/discovery.zig").discover;
    for ([_]bool{ false, true }) |published| {
        var tmp = t.tmpDir(.{});
        defer tmp.cleanup();
        var disk = try Disk.open(io, tmp.dir, id);
        defer disk.deinit();
        var fs: Mem = .{ .gpa = t.allocator };
        defer fs.deinit();
        const env: Env = .{ .cwd = "/app", .fs = fs.interface("fixture") };
        const opts = @import("../thread.zig").Options{ .id = id, .model = .{ .provider = "example", .id = "model" }, .durable = true, .env = env };
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        var turn: ids.EntryId = undefined;
        var guide: ids.EntryId = undefined;
        var old: ids.Ticket = undefined;
        {
            var th = try Thread.init(t.allocator, opts);
            defer th.deinit();
            const init_query = (try prompt(&th, null, "origin"))[0].effect.discover;
            const c = (try th.step(.{ .discovered = try discover(env, io, a, init_query, 1) }))[0].effect.commit;
            const req = (try ack(&disk, &th, c))[4].effect.model;
            _ = try ack(&disk, &th, try answer(&th, req.ticket, "answer"));
            const summary = (try ack(&disk, &th, (try th.step(.{ .compact = .{ .timestamp = 44, .keep_recent_tokens = 0 } }))[0].effect.commit))[2].effect.model;
            old = summary.ticket;
            const intent = (try prompt(&th, "A", "task"))[0].effect.commit;
            try t.expectEqual(null, th.currentTurn());
            const start = try ack(&disk, &th, intent);
            turn = start[2].event.turn_start;
            const pending = (try prompt(&th, "B", "guide"))[0].effect.commit;
            try t.expectEqual(0, pending.history.len);
            guide = (try ack(&disk, &th, pending))[1].event.input_accepted.entry;
            const candidate = try answer(&th, old, "handoff");
            if (published) _ = try disk.commit(a, candidate);
        }
        var previous: ids.Ticket = undefined;
        {
            var th = try Thread.init(t.allocator, opts);
            defer th.deinit();
            const cleanup = (try restore(&disk, &th))[0].effect.commit;
            const actions = try ack(&disk, &th, cleanup);
            try t.expectEqual(2, actions.len);
            try t.expectEqual(published, th.store.compaction != null);
            try t.expectEqual(turn, th.currentTurn().?);
            try t.expectEqual(guide, th.store.steering.items[0].id);
            try t.expectEqual(if (published) @as(usize, 0) else 1, actions[0].event.committed.entries.len);
            if (!published) try t.expectEqual(.interrupted, actions[0].event.committed.entries[0].data.usage.status);
            previous = actions[1].effect.discover.ticket;
            const extra = (try prompt(&th, null, "more"))[0].effect.commit;
            _ = try ack(&disk, &th, extra);
        }
        try env.fs.write.?(env.fs.context, io, "/app/AGENTS.md", "New instructions");
        var th = try Thread.init(t.allocator, opts);
        defer th.deinit();
        const query = (try ack(&disk, &th, (try restore(&disk, &th))[0].effect.commit))[1].effect.discover;
        try t.expect(previous.id != query.ticket.id);
        var reply = try discover(env, io, a, query, 81);
        reply.ticket = previous;
        try t.expectEqual(0, (try th.step(.{ .discovered = reply })).len);
        reply.ticket = query.ticket;
        const request = try ack(&disk, &th, (try th.step(.{ .discovered = reply }))[0].effect.commit);
        try t.expectEqual(3, request.len);
        const req = request[2].effect.model;
        try t.expectEqual(.conversation, req.purpose);
        try t.expectEqual(1, req.ticket.attempt);
        try t.expect(std.mem.find(u8, req.instructions, "New instructions") != null);
        try t.expectEqual(if (published) @as(usize, 4) else 5, req.items.len);
        for ([_][]const u8{ "task", "guide", "more" }, req.items[req.items.len - 3 ..]) |text, m| try t.expectEqualStrings(text, m.user.content[0].text.text);
        try t.expectEqual(0, (try th.step(.{ .model_event = .{ .ticket = old, .timestamp = 90, .data = .{ .finished = .{} } } })).len);
        try t.expectEqual(guide, (try prompt(&th, "B", "guide"))[0].event.input_accepted.entry);
        _ = try ack(&disk, &th, try answer(&th, req.ticket, "done"));
        var final = try Thread.init(t.allocator, opts);
        defer final.deinit();
        try t.expectEqual(0, (try restore(&disk, &final)).len);
        try t.expectEqual(turn, (try prompt(&final, "A", "task"))[0].event.input_accepted.turn);
    }
}

fn overflowReply(th: *Thread, ticket: ids.Ticket) !s.Commit {
    return (try th.step(.{ .model_event = .{ .ticket = ticket, .timestamp = 60, .data = .{ .finished = .{ .status = .failed, .failure = .{ .kind = .context_overflow, .message = "Input too long" } } } } }))[0].effect.commit;
}

test "turn summary backoff restores the committed deadline and frozen retry budget" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var th = try init();
    defer th.deinit();
    th.settings.retry_policy = .{ .max_retries = 1, .base_delay_ms = 23 };
    const first = (try ack(&disk, &th, (try prompt(&th, null, "old"))[0].effect.commit))[4].effect.model;
    _ = try ack(&disk, &th, try answer(&th, first.ticket, "done"));
    const next = (try ack(&disk, &th, (try prompt(&th, null, "current"))[0].effect.commit))[4].effect.model;
    const outputs = try ack(&disk, &th, try overflowReply(&th, next.ticket));
    const job = outputs[outputs.len - 1].effect.model;
    const failure = @import("../model/stream.zig").Finished{ .status = .failed, .failure = .{ .kind = .network, .message = "offline" } };
    const intent = try th.step(.{ .model_event = .{ .ticket = job.ticket, .timestamp = 61, .data = .{ .finished = failure } } });
    try t.expectEqual(1, intent.len);
    const waiting = try ack(&disk, &th, intent[0].effect.commit);
    const timer = waiting[2].effect.timer;
    try t.expectEqual(84, timer.due_ms);
    try t.expectEqual(try job.ticket.retry(), timer.ticket);
    try t.expectEqual(timer.ticket, waiting[1].event.retry_start.ticket);
    try t.expectEqual(.failed, waiting[0].event.committed.entries[0].data.usage.status);
    _ = try ack(&disk, &th, (try prompt(&th, null, "guidance"))[0].effect.commit);

    var fresh = try init();
    defer fresh.deinit();
    const replay = try restore(&disk, &fresh);
    try t.expectEqual(1, replay.len);
    try t.expectEqual(timer, replay[0].effect.timer);
    try t.expectEqualDeep(th.store.usage, fresh.store.usage);
    try t.expectEqual(0, (try fresh.step(.{ .wake = .{ .ticket = timer.ticket, .timestamp = 83 } })).len);
    const wake = @import("../thread.zig").Input{ .wake = .{ .ticket = timer.ticket, .timestamp = 84 } };
    const pending = try fresh.step(wake);
    try t.expectEqual(1, pending.len);
    try t.expectEqual(0, pending[0].effect.commit.history.len);
    const retry = (try ack(&disk, &fresh, pending[0].effect.commit))[1].effect.model;
    try t.expectEqual(timer.ticket, retry.ticket);
    try t.expectEqualDeep(job.items, retry.items);
    try t.expectEqual(0, (try fresh.step(wake)).len);
    const exhausted = try fresh.step(.{ .model_event = .{ .ticket = retry.ticket, .timestamp = 85, .data = .{ .finished = failure } } });
    const done = try ack(&disk, &fresh, exhausted[0].effect.commit);
    try t.expectEqual(.failed, done[done.len - 1].event.turn_end.status);
    try t.expectEqual(1, done[done.len - 1].event.turn_end.unprocessed.len);
    try t.expectEqual(.idle, fresh.status());
}

test "input overflow rebuilds once across both summary and conversation restarts" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var th = try init();
    defer th.deinit();
    const first = (try ack(&disk, &th, (try prompt(&th, null, "old"))[0].effect.commit))[4].effect.model;
    _ = try ack(&disk, &th, try answer(&th, first.ticket, "done"));
    const next = (try ack(&disk, &th, (try prompt(&th, null, "current"))[0].effect.commit))[4].effect.model;
    const turn = th.currentTurn().?;
    const outputs = try ack(&disk, &th, try overflowReply(&th, next.ticket));
    const job = outputs[outputs.len - 1].effect.model;
    try t.expectEqual(.summary, job.purpose);
    try t.expectEqual(2, job.items.len);
    _ = try ack(&disk, &th, (try prompt(&th, null, "guidance"))[0].effect.commit);
    var fresh = try init();
    defer fresh.deinit();
    const retry = try ack(&disk, &fresh, (try restore(&disk, &fresh))[0].effect.commit);
    try t.expectEqual(2, retry.len);
    try t.expectEqual(.interrupted, retry[0].event.committed.entries[0].data.usage.status);
    try t.expectEqual(turn, retry[0].event.committed.entries[0].turn.?);
    const second = retry[1].effect.model;
    try t.expectEqual(try job.ticket.retry(), second.ticket);
    const done = try ack(&disk, &fresh, try answer(&fresh, second.ticket, "handoff"));
    const req = done[done.len - 1].effect.model;
    try t.expectEqual(.conversation, req.purpose);
    try t.expectEqual(3, req.items.len);
    try t.expectEqualStrings("current", req.items[1].user.content[0].text.text);
    try t.expectEqualStrings("guidance", req.items[2].user.content[0].text.text);
    var again = try init();
    defer again.deinit();
    const replay = try ack(&disk, &again, (try restore(&disk, &again))[0].effect.commit);
    const conversation = replay[replay.len - 1].effect.model;
    try t.expectEqual(try req.ticket.retry(), conversation.ticket);
    const failure = try ack(&disk, &again, try overflowReply(&again, conversation.ticket));
    try t.expectEqual(.failed, failure[failure.len - 1].event.turn_end.status);
    try t.expectEqual(.idle, again.status());
    try t.expect(!again.settings.control.overflow);
}

test "a queued compact survives restart, drops an entire completed step and preserves the turn" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var th = try init();
    defer th.deinit();
    _ = try ack(&disk, &th, (try prompt(&th, null, "task"))[0].effect.commit);
    const turn = th.currentTurn().?;
    _ = try ack(&disk, &th, (try prompt(&th, null, "guide"))[0].effect.commit);
    _ = try ack(&disk, &th, (try th.step(.{ .compact = .{ .timestamp = 60, .keep_recent_tokens = 0 } }))[0].effect.commit);
    var fresh = try init();
    defer fresh.deinit();
    const resumed = try ack(&disk, &fresh, (try restore(&disk, &fresh))[0].effect.commit);
    const replies = try ack(&disk, &fresh, try answer(&fresh, resumed[resumed.len - 1].effect.model.ticket, "done"));
    const summary = replies[replies.len - 1].effect.model;
    try t.expectEqual(.summary, summary.purpose);
    try t.expectEqual(2, summary.items.len);
    const done = try ack(&disk, &fresh, try answer(&fresh, summary.ticket, "handoff"));
    try t.expectEqual(2, done[done.len - 1].effect.model.items.len);
    var again = try init();
    defer again.deinit();
    const after = try ack(&disk, &again, (try restore(&disk, &again))[0].effect.commit);
    const req = after[after.len - 1].effect.model;
    try t.expectEqualStrings("guide", req.items[1].user.content[0].text.text);
    try t.expectEqual(turn, again.currentTurn().?);
    _ = try ack(&disk, &again, try answer(&again, req.ticket, "final"));
    var idle = try init();
    defer idle.deinit();
    _ = try restore(&disk, &idle);
    try t.expectEqual(.idle, idle.status());
}

test "a recovered summary chunk retries only its frozen step and publishes one current summary" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var th = try init();
    defer th.deinit();
    const body: [1100]u8 = @splat('x');
    for (0..3) |_| {
        const req = (try ack(&disk, &th, (try prompt(&th, null, &body))[0].effect.commit))[4].effect.model;
        _ = try ack(&disk, &th, try answer(&th, req.ticket, "ok"));
    }
    const opts = @import("../thread.zig").Options{ .id = id, .model = th.settings.model, .durable = true, .context_window = 900, .keep_recent_tokens = 0 };
    var fresh = try Thread.init(t.allocator, opts);
    defer fresh.deinit();
    _ = try restore(&disk, &fresh);
    const task = try ack(&disk, &fresh, (try prompt(&fresh, null, "current"))[0].effect.commit);
    const first = task[task.len - 1].effect.model;
    try t.expectEqual(.summary, first.purpose);
    try t.expectEqual(2, first.items.len);
    const part = try ack(&disk, &fresh, try answer(&fresh, first.ticket, "candidate 1"));
    const second = part[1].effect.model;
    try t.expectEqual(null, fresh.store.compaction);
    var resumed = try Thread.init(t.allocator, opts);
    defer resumed.deinit();
    const replay = try ack(&disk, &resumed, (try restore(&disk, &resumed))[0].effect.commit);
    const retry = replay[1].effect.model;
    try t.expectEqual(try second.ticket.retry(), retry.ticket);
    try t.expectEqual(second.cutoff, retry.cutoff);
    try t.expectEqualStrings("<summary>\ncandidate 1\n</summary>", retry.items[0].user.content[0].text.text);
    const resumed_chunk = try ack(&disk, &resumed, try answer(&resumed, retry.ticket, "candidate 2"));
    try t.expectEqual(retry.ticket, resumed_chunk[1].event.retry_end);
    const third = resumed_chunk[2].effect.model;
    const published = try ack(&disk, &resumed, try answer(&resumed, third.ticket, "only final"));
    const next = published[published.len - 1].effect.model;
    try t.expectEqual(.conversation, next.purpose);
    try t.expectEqual(2, next.items.len);
    try t.expectEqualStrings("<summary>\nonly final\n</summary>", next.items[0].user.content[0].text.text);
    try t.expectEqualStrings("current", next.items[1].user.content[0].text.text);
    var check = std.heap.ArenaAllocator.init(t.allocator);
    defer check.deinit();
    const history = try s.codec.historyBytes(check.allocator(), resumed.history());
    try t.expect(std.mem.find(u8, history, "candidate") == null);
    _ = try ack(&disk, &resumed, try answer(&resumed, next.ticket, "done"));
    var done = try Thread.init(t.allocator, opts);
    defer done.deinit();
    _ = try restore(&disk, &done);
    try t.expectEqual(3, done.store.context.items.len);
}

test "model preferences publish only on confirmation and survive a lost first receipt" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var th = try init();
    defer th.deinit();
    var name = "selected".*;
    const first = (try th.step(.{ .configure = .{
        .binding = .{ .ref = .{ .provider = "example", .id = &name }, .source = "resolved", .context_window = 64000 },
        .timestamp = 44,
    } }))[0].effect.commit;
    @memset(&name, 'x');
    try t.expectEqualStrings("model", th.settings.model.id);
    try t.expectEqual(0, th.settings.config.revision);
    try t.expectEqual(0, first.history.len);
    try t.expect(std.mem.find(u8, first.state, "\"config\":{\"revision\":\"1\",\"model\":\"example/selected\"}") != null);
    try t.expect(std.mem.find(u8, first.state, "resolved") == null);
    disk.interrupt = .after_rename;
    try t.expectError(error.OutcomeUnknown, ack(&disk, &th, first));
    const out = try load(&disk, &th, try uncertain(&th, first));
    try t.expectEqual(1, out.len);
    try t.expectEqual(0, out[0].event.committed.entries.len);
    try t.expectEqual(1, th.settings.config.revision);
    try t.expectEqualStrings("selected", th.settings.model.id);
    var fresh = try init();
    defer fresh.deinit();
    try t.expectEqual(0, (try restore(&disk, &fresh)).len);
    try t.expectEqualStrings("selected", fresh.settings.config.model.?.id);
    try t.expectEqual(0, fresh.history().len);
    const next = (try fresh.step(.{ .configure = .{
        .timestamp = 45,
        .inherit = true,
        .binding = .{ .ref = fresh.settings.model },
    } }))[0].effect.commit;
    _ = try ack(&disk, &fresh, next);
    try t.expectEqual(2, fresh.settings.config.revision);
    try t.expectEqual(null, fresh.settings.config.model);
    try t.expectEqual(0, fresh.store.position.offset);
}

test "overflow recovery checks the frozen summary source and uses new preferences only after the last chunk" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const model = @import("../model.zig");
    const summary: model.Binding = .{
        .ref = try model.ModelRef.parse("notes/small"),
        .source = "original-notes",
        .context_window = 900,
        .images = .none,
        .options = .{ .max_output_tokens = 100 },
    };
    const opts = @import("../thread.zig").Options{
        .id = id,
        .model = try model.ModelRef.parse("chat/main"),
        .context_window = 32000,
        .source = "original-chat",
        .compaction_model = summary,
        .durable = true,
    };
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var interrupted: ids.Ticket = undefined;
    {
        var th = try Thread.init(t.allocator, opts);
        defer th.deinit();
        for (0..2) |_| {
            const req = (try ack(&disk, &th, (try prompt(&th, null, &@as([1100]u8, @splat('a'))))[0].effect.commit))[4].effect.model;
            _ = try ack(&disk, &th, try answer(&th, req.ticket, "answer"));
        }
        const current = (try ack(&disk, &th, (try prompt(&th, null, "pending"))[0].effect.commit))[4].effect.model;
        const outputs = try ack(&disk, &th, try overflowReply(&th, current.ticket));
        const job = outputs[outputs.len - 1].effect.model;
        try t.expectEqualStrings("small", job.model.id);
        try t.expectEqual(2, job.items.len);
        interrupted = job.ticket;
        _ = try ack(&disk, &th, (try prompt(&th, null, "steer"))[0].effect.commit);
    }
    for (0..3) |case| {
        var changed = opts;
        switch (case) {
            0 => changed.compaction_model.?.source = "other-endpoint",
            1 => changed.compaction_model.?.context_window = 1200,
            else => changed.compaction_model = null,
        }
        var bad = try Thread.init(t.allocator, changed);
        defer bad.deinit();
        try t.expectError(error.BindingMismatch, restore(&disk, &bad));
    }
    var restored = try Thread.init(t.allocator, opts);
    defer restored.deinit();
    const loader = (try restored.restoreWithModels(70, .{
        .ref = try model.ModelRef.parse("new/chat"),
        .source = "new-chat",
        .context_window = 64000,
    }, .{
        .ref = try model.ModelRef.parse("new/summary"),
        .source = "new-notes",
        .context_window = 64000,
    }))[0].effect.load;
    const replay = try ack(&disk, &restored, (try load(&disk, &restored, loader))[0].effect.commit);
    const usage = replay[0].event.committed.entries[0].data.usage;
    try t.expect(usage.summary and usage.status == .interrupted);
    try t.expectEqualStrings("notes", usage.model.provider);
    const retry = replay[1].effect.model;
    try t.expectEqual(try interrupted.retry(), retry.ticket);
    try t.expectEqualStrings("original-notes", retry.source.?);
    try t.expectEqual(100, retry.options.max_output_tokens.?);
    const resumed_chunk = try ack(&disk, &restored, try answer(&restored, retry.ticket, "partial"));
    try t.expectEqual(retry.ticket, resumed_chunk[1].event.retry_end);
    const second = resumed_chunk[2].effect.model;
    try t.expectEqualStrings("original-notes", second.source.?);
    try t.expectEqualStrings("small", second.model.id);
    try t.expectEqual(3, second.items.len);
    const published = try ack(&disk, &restored, try answer(&restored, second.ticket, "complete"));
    const resumed = published[published.len - 1].effect.model;
    try t.expectEqual(.conversation, resumed.purpose);
    try t.expectEqualStrings("new-chat", resumed.source.?);
    try t.expectEqualStrings("pending", resumed.items[1].user.content[0].text.text);
    try t.expectEqualStrings("steer", resumed.items[2].user.content[0].text.text);
    _ = try ack(&disk, &restored, try answer(&restored, resumed.ticket, "done"));
    const manual = try ack(&disk, &restored, (try restored.step(.{ .compact = .{ .timestamp = 90, .keep_recent_tokens = 0 } }))[0].effect.commit);
    try t.expectEqualStrings("new-notes", manual[2].effect.model.source.?);
}

test "automatic compaction restores the reduced first chunk under the summary budget" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var opts = @import("../thread.zig").Options{
        .id = id,
        .model = .{ .provider = "example", .id = "chat" },
        .durable = true,
        .keep_recent_tokens = 0,
        .compaction_model = .{
            .ref = .{ .provider = "other", .id = "summary" },
            .context_window = 8192,
            .source = "notes",
        },
    };
    {
        var th = try Thread.init(t.allocator, opts);
        defer th.deinit();
        for (0..2) |_| {
            const req = (try ack(&disk, &th, (try prompt(&th, null, &@as([1200]u8, @splat('a'))))[0].effect.commit))[4].effect.model;
            _ = try ack(&disk, &th, try answer(&th, req.ticket, "ok"));
        }
    }
    opts.context_window = 900;
    var first_id: ids.CallId = undefined;
    var reduced: ids.Ticket = undefined;
    {
        var th = try Thread.init(t.allocator, opts);
        defer th.deinit();
        _ = try restore(&disk, &th);
        const task = try ack(&disk, &th, (try prompt(&th, null, "current"))[0].effect.commit);
        const first = task[task.len - 1].effect.model;
        try t.expectEqualStrings("notes", first.source.?);
        try t.expectEqual(4, first.items.len);
        first_id = first.ticket.id;
        const smaller = try ack(&disk, &th, try overflowReply(&th, first.ticket));
        try t.expectEqual(2, smaller.len);
        reduced = smaller[1].effect.model.ticket;
        try t.expectEqual(2, smaller[1].effect.model.items.len);
    }
    var th = try Thread.init(t.allocator, opts);
    defer th.deinit();
    const retry = (try ack(&disk, &th, (try restore(&disk, &th))[0].effect.commit))[1].effect.model;
    try t.expectEqual(first_id, th.summaryJob().?.first_id.?);
    try t.expectEqual(try reduced.retry(), retry.ticket);
    try t.expectEqual(2, retry.items.len);
    const resumed_chunk = try ack(&disk, &th, try answer(&th, retry.ticket, "partial"));
    try t.expectEqual(retry.ticket, resumed_chunk[1].event.retry_end);
    const end = resumed_chunk[2].effect.model;
    try t.expectEqual(3, end.items.len);
    try t.expectEqualStrings("notes", end.source.?);
    const done = try ack(&disk, &th, try answer(&th, end.ticket, "full"));
    const conversation = done[done.len - 1].effect.model;
    try t.expectEqualStrings("chat", conversation.model.id);
    try t.expectEqualStrings("<summary>\nfull\n</summary>", conversation.items[0].user.content[0].text.text);
    try t.expectEqualStrings("current", conversation.items[1].user.content[0].text.text);
}

fn outputRow(a: std.mem.Allocator, file: s.Attachment, number: u64, days: ?u32) !s.Entry {
    const hex = std.fmt.bytesToHex(file.digest, .lower);
    const data = try std.json.Stringify.valueAlloc(a, .{ .blob = &hex, .size = file.bytes.len, .markerIndex = 0, .truncated = true }, .{});
    var r: @import("../message.zig").ToolResultMessage = .{
        .call_id = @fromBackingInt(number + 10),
        .name = "execute",
        .content = try a.dupe(@import("../message.zig").Content, &.{.{ .text = .{ .text = "\n[Output omitted. No file path available.]\n" } }}),
        .details = try std.json.parseFromSliceLeaky(std.json.Value, a, data, .{}),
        .status = .completed,
    };
    try s.outputs.stamp(a, &r, 42, days);
    return .{ .id = @fromBackingInt(number), .turn = @fromBackingInt(1), .timestamp = 42, .data = .{ .message = .{ .tool_result = r } } };
}

test "fork relocates only the managed marker and expiry drops the file dependency" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const file = s.Attachment.init(.output, "fixture");
    const row = try outputRow(a, file, 2, 1);
    var imports: s.outputs.Imports = .empty;
    var m = row.data.message;
    const deadline = 42 + std.time.ms_per_day;
    try s.outputs.inherit(a, &imports, &m, null, "/first", deadline - 1);
    try t.expectEqual(1, imports.count());
    const ref = (try s.outputs.managed(m.tool_result)).?;
    try t.expectEqual(deadline, ref.expires.?);
    try t.expect(std.mem.startsWith(u8, ref.path.?, "/first/"));
    try t.expectError(error.InvalidPath, s.outputs.inherit(a, &imports, &m, "/wrong", "/next", deadline - 1));
    imports.clearRetainingCapacity();
    try s.outputs.inherit(a, &imports, &m, "/first", "/next", deadline);
    try t.expectEqual(0, imports.count());
    try t.expectEqualStrings("\n[Output omitted. Output expired.]\n", m.tool_result.content[0].text.text);
    try t.expect(m.tool_result.details.?.object.get("expired").?.bool);
    try t.expect(!m.tool_result.details.?.object.contains("fullOutputPath"));
    try t.expect(!m.tool_result.details.?.object.contains("blob"));
}

test "idle output collection respects the committed cut, shared blobs, readers and retention" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const files = [_]s.Attachment{ s.Attachment.init(.output, "old"), s.Attachment.init(.output, "shared"), s.Attachment.init(.output, "permanent"), s.Attachment.init(.output, "unknown"), s.Attachment.init(.output, "in summary") };
    const first = try outputRow(a, files[0], 2, 1);
    const shared = try outputRow(a, files[1], 3, 1);
    const forever = try outputRow(a, files[2], 4, null);
    const last = try outputRow(a, files[1], 5, 1);
    const mentioned = try outputRow(a, files[4], 7, 1);
    const summary = try std.fmt.allocPrint(a, "Use outputs/{s}", .{&std.fmt.bytesToHex(files[4].digest, .lower)});
    const start = try (s.Position{}).advance(&.{ first, shared, forever, mentioned });
    const end = try start.advance(&.{last});
    const rows = [_]s.Entry{ first, shared, forever, mentioned, last, .{ .timestamp = 43, .id = @fromBackingInt(6), .turn = null, .data = .{ .compaction = .{ .summary = summary, .from = .{ .offset = start.offset } } } } };
    const pos = try (s.Position{}).advance(&rows);
    const state: s.State = .{ .id = id, .position = pos, .next_id = 20, .updated_at = 43, .usage = .{}, .execution = null, .compaction = .{ .offset = end.offset } };
    const c: s.Commit = .{ .id = id, .ticket = .{ .id = @fromBackingInt(19) }, .expected = null, .position = pos, .history = try s.codec.historyBytes(a, &rows), .state = try s.codec.stateBytes(a, state), .attachments = &files };
    disk.interrupt = .after_rename;
    try t.expectError(error.OutcomeUnknown, disk.commit(a, c));
    const deadline = 42 + std.time.ms_per_day;
    try t.expectError(error.Busy, disk.collectOutputs(t.allocator, pos, deadline));
    _ = try disk.load(a, .{ .ticket = c.ticket, .id = id, .verify = c });
    try t.expectError(error.Conflict, disk.collectOutputs(t.allocator, .{}, deadline));
    try t.expectEqual(0, try disk.collectOutputs(t.allocator, pos, deadline - 1));
    const key = std.fmt.bytesToHex(files[0].digest, .lower);
    {
        const reader = try disk.dir.openFile(io, "outputs/" ++ key, .{ .lock = .shared });
        defer reader.close(io);
        try t.expectEqual(0, try disk.collectOutputs(t.allocator, pos, deadline));
    }
    try t.expectEqual(1, try disk.collectOutputs(t.allocator, pos, deadline));
    try t.expectEqual(0, try disk.collectOutputs(t.allocator, pos, deadline));
    try t.expectError(error.FileNotFound, disk.readAttachment(a, .output, &key));
    for (files[1..]) |item| try t.expectEqualStrings(item.bytes, try disk.readAttachment(a, .output, &std.fmt.bytesToHex(item.digest, .lower)));

    const root = try disk.outputDirectory(a);
    var fs: @import("../native/fs.zig").NativeFS = .{};
    const missing = std.fmt.bytesToHex(files[3].digest, .lower);
    try disk.dir.deleteFile(io, "outputs/" ++ missing);
    for ([_][]const u8{ &key, &missing, "absent.txt" }, [_][]const u8{ "OutputExpired", "FileNotFound", "FileNotFound" }) |leaf, reason| {
        const args = try std.json.Stringify.valueAlloc(a, .{ .path = try std.fs.path.join(a, &.{ root, leaf }) }, .{});
        const result = try @import("../tools.zig").execute(.{ .fs = fs.interface("disk"), .cwd = root }, io, a, .{
            .name = "read",
            .ticket = c.ticket,
            .arguments = try std.json.parseFromSliceLeaky(std.json.Value, a, args, .{}),
        }, deadline);
        try t.expectEqual(.failed, result.status);
        try t.expectEqualStrings(reason, result.diagnostics[0].message);
        try t.expectEqualStrings(reason, result.output[0].text.text);
    }
}

test "missing or damaged imports block both fork publication and lost receipt recovery" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var parent = try Disk.open(io, tmp.dir, ids.ThreadId.init(12, 8));
    defer parent.deinit();
    var child = try Disk.open(io, tmp.dir, id);
    defer child.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var th = try init();
    defer th.deinit();
    var c = (try prompt(&th, "key", "text"))[0].effect.commit;
    const image = s.Attachment.init(.image, "image bytes");
    c.imports = &.{.{ .kind = .image, .digest = image.digest }};
    try t.expectError(error.FileNotFound, child.copyImports(&parent, c));
    try t.expectError(error.FileNotFound, child.commit(a, c));
    try parent.saveImage(a, image.bytes);
    try child.copyImports(&parent, c);
    try child.copyImports(&parent, c);
    child.interrupt = .after_rename;
    try t.expectError(error.OutcomeUnknown, child.commit(a, c));
    const path = "images/" ++ std.fmt.bytesToHex(image.digest, .lower);
    try child.dir.writeFile(io, .{ .sub_path = path, .data = "image wrong" });
    try t.expectError(error.Corrupt, child.load(a, .{ .ticket = c.ticket, .id = id, .verify = c }));
    try t.expectEqualStrings(image.bytes, try parent.readAttachment(a, .image, &std.fmt.bytesToHex(image.digest, .lower)));
}

test "large forks stage whole lines invisibly and verify the sealed prefix on publication" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var parent = try Thread.init(t.allocator, .{ .id = ids.ThreadId.init(80, 9), .model = .{ .provider = "example", .id = "model" } });
    defer parent.deinit();
    const text = try a.alloc(u8, 960 * 1024);
    @memset(text, 'a');
    const content = [_]@import("../message.zig").AssistantContent{.{ .text = .{ .text = text } }};
    for (0..10) |_| {
        const turn = try parent.store.sequence.take(ids.EntryId);
        try parent.store.entries.append(t.allocator, .{ .id = turn, .turn = turn, .timestamp = 90, .data = .{ .message = .{ .user = .{ .content = &.{.{ .text = .{ .text = "ask" } }} } } } });
        try parent.store.entries.append(t.allocator, .{ .id = try parent.store.sequence.take(ids.EntryId), .turn = turn, .timestamp = 91, .data = .{ .message = .{ .assistant = .{ .content = &content, .stop_reason = .stop, .model = parent.settings.model } } } });
    }
    try parent.store.entries.append(t.allocator, .{ .id = try parent.store.sequence.take(ids.EntryId), .turn = null, .timestamp = 92, .data = .{ .compaction = .{ .from = .{}, .summary = "prior" } } });
    var child = try init();
    defer child.deinit();
    const part = (try child.forkFrom(&parent, 100))[0].effect.commit;
    try t.expect(part.stage and part.state.len == 0 and part.position.segment == 1);
    disk.interrupt = .after_history;
    try t.expectError(error.OutcomeUnknown, disk.commit(a, part));
    try t.expectError(error.NotFound, disk.load(a, .{ .id = id, .ticket = part.ticket }));
    const final = (try load(&disk, &child, try uncertain(&child, part)))[0].effect.commit;
    try t.expect(!final.stage and final.position.segment == 2);
    try t.expectEqual(0, child.history().len);
    try t.expectEqual(0, (try child.step(.{ .committed = part.receipt() })).len);
    const file = try disk.history.openFile(io, "000001.jsonl", .{ .mode = .read_write });
    defer file.close(io);
    try file.writePositionalAll(io, "!", 0);
    try t.expectError(error.Conflict, disk.commit(a, final));
    try file.writePositionalAll(io, part.history[0..1], 0);
    disk.interrupt = .after_rename;
    try t.expectError(error.OutcomeUnknown, disk.commit(a, final));
    const check = try uncertain(&child, final);
    try file.writePositionalAll(io, "!", 0);
    try t.expectError(error.Conflict, disk.load(a, check));
    try file.writePositionalAll(io, part.history[0..1], 0);
    const events = try load(&disk, &child, check);
    try t.expectEqual(21, events[0].event.committed.entries.len);
    try t.expectEqual(2, child.store.compaction.?.segment);
    var fresh = try init();
    defer fresh.deinit();
    try t.expectEqual(0, (try restore(&disk, &fresh)).len);
    try t.expectEqual(child.store.history_bytes, fresh.store.history_bytes);
    try t.expectEqual(21, fresh.store.context.items.len);
    try t.expectEqualDeep(child.store.compaction, fresh.store.compaction);
}

test "restart completes confirmed Store retirement and leaves unknown or locked data intact" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const first = "{\"key\":1}";
    const next = "{\"key\":2}";
    const file = std.fmt.bytesToHex(s.Blob.of(first).?.digest, .lower);
    const other = std.fmt.bytesToHex(s.Blob.of("unrelated").?.digest, .lower);
    const ticket = ids.Ticket{ .id = @fromBackingInt(1) };
    {
        var disk = try Disk.open(io, tmp.dir, id);
        defer disk.deinit();
        try disk.dir.writeFile(io, .{ .sub_path = &other, .data = "unrelated" });
        var state = s.State{ .id = id, .position = .{ .revision = 1 }, .next_id = 3, .updated_at = 90, .config = .{ .revision = 1 }, .usage = .{}, .execution = null, .code_store = s.Blob.of(first) };
        const initial = s.Commit{ .id = id, .expected = null, .position = state.position, .state = try s.codec.stateBytes(a, state), .history = "", .code_store = first, .ticket = ticket };
        _ = try disk.commit(a, initial);
        state.position.revision += 1;
        state.code_store = s.Blob.of(next);
        const update = s.Commit{ .id = id, .expected = initial.position, .position = state.position, .state = try s.codec.stateBytes(a, state), .history = "", .code_store = next, .ticket = .{ .id = @fromBackingInt(2) } };
        disk.interrupt = .after_rename;
        try t.expectError(error.OutcomeUnknown, disk.commit(a, update));
        _ = try disk.dir.statFile(io, "retire.json", .{});
    }
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    const request = s.Load{ .id = id, .ticket = ticket };
    {
        const reader = try disk.dir.openFile(io, &file, .{ .lock = .shared });
        defer reader.close(io);
        try t.expectEqualStrings(next, (try disk.load(a, request)).result.snapshot.code_store.?);
        _ = try disk.dir.statFile(io, &file, .{});
    }
    try disk.dir.writeFile(io, .{ .sub_path = &file, .data = next });
    _ = try disk.load(a, request);
    _ = try disk.dir.statFile(io, &file, .{});
    try disk.dir.writeFile(io, .{ .sub_path = &file, .data = first });
    try t.expectEqualStrings(next, (try disk.load(a, request)).result.snapshot.code_store.?);
    try t.expectError(error.FileNotFound, disk.dir.statFile(io, &file, .{}));
    try t.expectError(error.FileNotFound, disk.dir.statFile(io, "retire.json", .{}));
    _ = try disk.dir.statFile(io, &other, .{});
}

test "fresh creation keeps the public name absent through staging and reconciles an uncertain rename" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.create(io, tmp.dir, id);
    defer disk.deinit();
    var th = try init();
    defer th.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const path = try disk.outputDirectory(a);
    try t.expect(std.mem.endsWith(u8, path, &id.hex() ++ "/outputs"));
    try t.expectError(error.FileNotFound, tmp.dir.statFile(io, &id.hex(), .{}));
    const c = (try prompt(&th, "first", "publish"))[0].effect.commit;
    disk.interrupt = .after_rename;
    try t.expectError(error.OutcomeUnknown, disk.commit(a, c));
    try t.expectError(error.FileNotFound, tmp.dir.statFile(io, &id.hex(), .{}));
    try t.expectError(error.NotFound, disk.load(a, .{ .ticket = c.ticket, .id = id }));
    try t.expectEqual(0, try Disk.collectAbandoned(io, tmp.dir, null));
    const actions = try load(&disk, &th, try uncertain(&th, c));
    try t.expect(actions[4].effect == .model);
    try t.expectEqualStrings(path, try disk.outputDirectory(a));
    try t.expectError(error.PathAlreadyExists, Disk.create(io, tmp.dir, id));
    try t.expectEqual(0, try Disk.collectAbandoned(io, tmp.dir, null));
    _ = try tmp.dir.statFile(io, &id.hex() ++ "/state.json", .{});
}

test "abandoned creation cleanup requires matching ownership, workspace and inactive files" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    const name = @import("../native/creation.zig").name(id);
    {
        var disk = try Disk.create(io, tmp.dir, id);
        defer disk.deinit();
        try disk.dir.writeFile(io, .{ .sub_path = "workspace", .data = "/here" });
        try disk.history.writeFile(io, .{ .sub_path = "000001.jsonl", .data = "partial" });
        try t.expectEqual(0, try Disk.collectAbandoned(io, tmp.dir, "/here"));
        try disk.dir.writeFile(io, .{ .sub_path = "unrelated", .data = "keep" });
    }
    const dir = try tmp.dir.openDir(io, &name, .{});
    defer dir.close(io);
    try t.expectEqual(0, try Disk.collectAbandoned(io, tmp.dir, "/here"));
    _ = try dir.statFile(io, "history/000001.jsonl", .{});
    try dir.deleteFile(io, "unrelated");
    try dir.symLink(io, "../outside", "state.tmp", .{});
    try t.expectEqual(0, try Disk.collectAbandoned(io, tmp.dir, "/here"));
    try dir.deleteFile(io, "state.tmp");
    try t.expectEqual(0, try Disk.collectAbandoned(io, tmp.dir, "/elsewhere"));
    {
        const reader = try dir.openFile(io, "history/000001.jsonl", .{ .lock = .shared });
        defer reader.close(io);
        try t.expectEqual(0, try Disk.collectAbandoned(io, tmp.dir, "/here"));
    }
    try t.expectEqual(1, try Disk.collectAbandoned(io, tmp.dir, "/here"));
    try t.expectError(error.FileNotFound, tmp.dir.statFile(io, &name, .{}));
    try t.expectEqual(0, try Disk.collectAbandoned(io, tmp.dir, null));
}

test "restart discards only newly staged Store data when the prior state still wins" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    for ([_]bool{ false, true }) |preexisting| {
        var tmp = t.tmpDir(.{});
        defer tmp.cleanup();
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        const prior = "{\"prior\":1}";
        const draft = "{\"draft\":2}";
        const key = std.fmt.bytesToHex(s.Blob.of(draft).?.digest, .lower);
        {
            var disk = try Disk.create(io, tmp.dir, id);
            defer disk.deinit();
            var state = s.State{ .id = id, .position = .{ .revision = 1 }, .next_id = 4, .updated_at = 90, .config = .{ .revision = 1 }, .usage = .{}, .execution = null, .code_store = s.Blob.of(prior) };
            const first = s.Commit{ .id = id, .expected = null, .position = state.position, .state = try s.codec.stateBytes(a, state), .history = "", .code_store = prior, .ticket = .{ .id = @fromBackingInt(1) } };
            _ = try disk.commit(a, first);
            if (preexisting) try disk.dir.writeFile(io, .{ .sub_path = &key, .data = draft });
            state.position.revision += 1;
            state.code_store = s.Blob.of(draft);
            disk.interrupt = .after_history;
            try t.expectError(error.OutcomeUnknown, disk.commit(a, .{ .id = id, .expected = first.position, .position = state.position, .state = try s.codec.stateBytes(a, state), .history = "", .code_store = draft, .ticket = .{ .id = @fromBackingInt(2) } }));
            _ = try disk.dir.statFile(io, &key, .{});
        }
        var restored = try Disk.open(io, tmp.dir, id);
        defer restored.deinit();
        const snapshot = try restored.load(a, .{ .id = id, .ticket = .{ .id = @fromBackingInt(3) } });
        try t.expectEqualStrings(prior, snapshot.result.snapshot.code_store.?);
        if (preexisting) {
            _ = try restored.dir.statFile(io, &key, .{});
        } else try t.expectError(error.FileNotFound, restored.dir.statFile(io, &key, .{}));
    }
}

test "configuration patches freeze the in-flight request and survive lost receipts and restart" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var owner = std.heap.ArenaAllocator.init(t.allocator);
    defer owner.deinit();
    const a = owner.allocator();
    const opts = @import("../thread.zig").Options{
        .id = id,
        .durable = true,
        .model = .{ .provider = "example", .id = "model" },
        .model_options = .{ .reasoning = .low, .max_output_tokens = 777 },
        .context_window = 32000,
        .reserve_tokens = 2000,
    };
    var th = try Thread.init(t.allocator, opts);
    defer th.deinit();
    const req = (try ack(&disk, &th, (try prompt(&th, null, "hello"))[0].effect.commit))[4].effect.model;
    const pos = th.store.position;
    try t.expectError(error.InvalidConfig, th.step(.{ .configure = .{ .timestamp = 45, .reasoning = .high, .reserve_tokens = 0 } }));
    try t.expectError(error.InvalidConfig, th.step(.{ .configure = .{ .timestamp = 45, .clear = &.{.reasoning}, .reasoning = .high } }));
    try t.expectError(error.InvalidLimits, th.step(.{ .configure = .{ .timestamp = 45, .binding = .{ .ref = th.settings.model, .context_window = 32000, .options = .{ .max_output_tokens = 32000 } } } }));
    try t.expectEqual(pos, th.store.position);
    const c = (try th.step(.{ .configure = .{ .timestamp = 46, .reasoning = .high, .reserve_tokens = 4000, .keep_recent_tokens = 0 } }))[0].effect.commit;
    try t.expectEqual(0, c.history.len);
    try t.expectEqual(.low, th.settings.model_options.reasoning.?);
    const proposed = try s.codec.decodeState(a, c.state);
    try t.expectEqual(1, proposed.config.revision);
    try t.expectEqual(0, proposed.execution.?.config_revision);
    try t.expectEqual(.low, proposed.execution.?.options.reasoning.?);
    try t.expectEqualStrings(c.state, try s.codec.stateBytes(a, proposed));
    disk.interrupt = .after_rename;
    try t.expectError(error.OutcomeUnknown, ack(&disk, &th, c));
    const applied = try load(&disk, &th, try uncertain(&th, c));
    try t.expectEqual(0, applied[0].event.committed.entries.len);
    try t.expectEqual(.high, th.settings.model_options.reasoning.?);
    try t.expectEqual(pos.offset, th.store.position.offset);
    try t.expectEqual(pos.revision + 1, th.store.position.revision);
    var fresh = try Thread.init(t.allocator, opts);
    defer fresh.deinit();
    const recovery = (try load(&disk, &fresh, (try fresh.restoreWithNext(58, .{
        .ref = opts.model,
        .context_window = 32000,
        .options = .{ .reasoning = .low, .max_output_tokens = 555 },
    }))[0].effect.load))[0].effect.commit;
    const retry = (try ack(&disk, &fresh, recovery))[2].effect.model;
    try t.expectEqual(try req.ticket.retry(), retry.ticket);
    try t.expectEqual(.low, retry.options.reasoning.?);
    try t.expectEqual(777, retry.options.max_output_tokens.?);
    try t.expectEqual(0, retry.config_revision);
    try t.expectEqual(4000, fresh.settings.limits.reserve_tokens);
    try t.expectEqual(0, fresh.settings.limits.keep_recent_tokens);
    _ = try ack(&disk, &fresh, try answer(&fresh, retry.ticket, "done"));
    const current = (try ack(&disk, &fresh, (try prompt(&fresh, null, "another"))[0].effect.commit))[4].effect.model;
    try t.expectEqual(.high, current.options.reasoning.?);
    try t.expectEqual(555, current.options.max_output_tokens.?);
    try t.expectEqual(1, current.config_revision);
    _ = try ack(&disk, &fresh, try answer(&fresh, current.ticket, "done"));
    const clear = (try fresh.step(.{ .configure = .{ .timestamp = 98, .clear = &.{ .reasoning, .reserveTokens, .keepRecentTokens } } }))[0].effect.commit;
    _ = try ack(&disk, &fresh, clear);
    try t.expectEqual(.low, fresh.settings.model_options.reasoning.?);
    try t.expectEqual(2000, fresh.settings.limits.reserve_tokens);
    try t.expect(fresh.settings.config.empty());
    try t.expectEqual(2, fresh.settings.config.revision);
}

test "unprocessed pages cross segments and compaction without reading unpublished bytes" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var owner = std.heap.ArenaAllocator.init(t.allocator);
    defer owner.deinit();
    const a = owner.allocator();
    const older =
        \\{"id":"1","timestamp":1,"type":"message","turn":"1","message":{"role":"user","content":[{"type":"text","text":"initial"}]}}
        \\{"id":"3","timestamp":2,"type":"message","turn":"1","message":{"role":"user","content":[{"type":"text","text":"old"}]}}
        \\{"id":"4","timestamp":3,"type":"turn_end","turn":"1","status":"failed","unprocessed":["3"]}
        \\
    ;
    const newer =
        \\{"id":"5","timestamp":4,"type":"message","turn":"5","message":{"role":"user","content":[{"type":"text","text":"task"}]}}
        \\{"id":"8","timestamp":5,"type":"message","turn":"5","message":{"role":"user","content":[{"type":"text","text":"first"}]}}
        \\{"id":"9","timestamp":6,"type":"message","turn":"5","message":{"role":"user","content":[{"type":"text","text":"second"}]}}
        \\{"id":"10","timestamp":7,"type":"turn_end","turn":"5","status":"cancelled","unprocessed":["8","9"]}
        \\
    ;
    const marker =
        \\{"id":"11","timestamp":8,"type":"compaction","summary":"recap","from":{"segment":3,"offset":"0"}}
        \\
    ;
    const unpublished =
        \\{"id":"12","timestamp":9,"type":"turn_end","turn":"5","status":"completed"}
        \\
    ;
    try disk.history.writeFile(io, .{ .sub_path = "000001.jsonl", .data = older });
    try disk.history.writeFile(io, .{ .sub_path = "000002.jsonl", .data = newer });
    try disk.history.writeFile(io, .{ .sub_path = "000003.jsonl", .data = marker ++ unpublished });
    const state: s.State = .{ .id = id, .position = .{ .segment = 3, .revision = 7, .offset = marker.len }, .next_id = 12, .updated_at = 8, .usage = .{}, .execution = null, .compaction = .{ .segment = 3, .offset = 0 } };
    try disk.dir.writeFile(io, .{ .sub_path = "state.json", .data = try s.codec.stateBytes(a, state) });
    try t.expectEqual(.cancelled, (try disk.latestTurn(t.allocator, a)).?.status);
    var cursor: ?Disk.GuidanceCursor = null;
    for ([_][]const u8{ "first", "second", "old" }) |expected| {
        const page = try disk.unprocessed(t.allocator, a, .{ .cursor = cursor, .limit = 1 });
        try t.expectEqual(1, page.entries.len);
        try t.expectEqualStrings(expected, page.entries[0].data.message.user.content[0].text.text);
        cursor = page.next;
    }
    try t.expectEqual(null, cursor);
    const found = try disk.unprocessed(t.allocator, a, .{ .id = @fromBackingInt(3) });
    try t.expectEqual(1, found.entries[0].location.segment);
    try t.expectEqual(0, (try disk.unprocessed(t.allocator, a, .{ .id = @fromBackingInt(1) })).entries.len);
    var stale = (try disk.unprocessed(t.allocator, a, .{ .limit = 2 })).next.?;
    stale.revision -= 1;
    try t.expectError(error.InvalidCursor, disk.unprocessed(t.allocator, a, .{ .cursor = stale }));
}

test "a full segment survives a config-only commit and rolls the next two lines together" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var th = try init();
    defer th.deinit();
    const bytes = try t.allocator.alloc(u8, 940 * 1024);
    defer t.allocator.free(bytes);
    @memset(bytes, 'a');
    for (0..8) |_| {
        const out = try ack(&disk, &th, (try prompt(&th, null, bytes))[0].effect.commit);
        _ = try ack(&disk, &th, try answer(&th, out[4].effect.model.ticket, "ok"));
    }

    // Fill with a real user message, including its ID, JSON envelope and LF.
    var seq = th.store.sequence;
    const turn = try seq.take(ids.EntryId);
    const row: s.Entry = .{ .id = turn, .turn = turn, .timestamp = 42, .data = .{ .message = .{ .user = .{ .content = &.{.{ .text = .{ .text = "" } }} } } } };
    const n = s.codec.max_segment - th.store.position.offset - try row.lineSize();
    const req = try ack(&disk, &th, (try prompt(&th, null, bytes[0..@intCast(n)]))[0].effect.commit);
    const ticket = req[4].effect.model.ticket;
    try t.expectEqual(s.codec.max_segment, th.store.position.offset);
    try t.expectEqual(1, th.store.position.segment);
    const change = (try th.step(.{ .configure = .{ .timestamp = 43, .keep_recent_tokens = 1234 } }))[0].effect.commit;
    try t.expectEqual(0, change.history.len);
    _ = try ack(&disk, &th, change);
    try t.expectEqual(1, th.store.position.segment);
    try t.expectEqual(s.codec.max_segment, th.store.position.offset);
    try t.expectError(error.FileNotFound, disk.history.access(io, "000002.jsonl", .{}));
    const reply = try answer(&th, ticket, "last");
    try t.expectEqual(2, std.mem.countScalar(u8, reply.history, '\n'));
    const size = reply.history.len;
    _ = try ack(&disk, &th, reply);
    try t.expectEqual(2, th.store.position.segment);
    try t.expectEqual(size, th.store.position.offset);
    try t.expectEqual(s.codec.max_segment, (try disk.history.statFile(io, "000001.jsonl", .{})).size);
    try t.expectEqual(size, (try disk.history.statFile(io, "000002.jsonl", .{})).size);

    var fresh = try init();
    defer fresh.deinit();
    try t.expectEqual(0, (try restore(&disk, &fresh)).len);
    try t.expectEqual(1234, fresh.settings.limits.keep_recent_tokens);
    try t.expectEqual(18, fresh.store.context.items.len);
    try t.expectEqualStrings("last", fresh.store.context.items[17].assistant.content[0].text.text);
    try t.expect(fresh.store.compaction == null);
    const next = (try prompt(&fresh, null, "continue"))[0].effect.commit;
    try t.expectEqual(1, std.mem.countScalar(u8, next.history, '\n'));
    try t.expect(std.mem.find(u8, next.history, "system") == null);
    const model = (try ack(&disk, &fresh, next))[4].effect.model;
    try t.expectEqual(19, model.items.len);
    try t.expectEqualStrings(bytes, model.items[0].user.content[0].text.text);
}

fn expectLastTen(th: *const Thread) !void {
    const items = th.store.context.items;
    try t.expectEqual(20, items.len);
    try t.expectEqualStrings("<summary>\nTask and guidance checkpoint\n</summary>", items[0].user.content[0].text.text);
    for (91..100) |step| {
        const index = 1 + 2 * (step - 91);
        const call = items[index].assistant.content[0].tool_call;
        const result = items[index + 1].tool_result;
        try t.expectEqual(call.id, result.call_id);
        try t.expectEqual(.completed, result.status);
        var buf: [16]u8 = undefined;
        try t.expectEqualStrings(try std.fmt.bufPrint(&buf, "{d}", .{step}), result.content[0].text.text);
    }
    try t.expectEqualStrings("step 100", items[19].assistant.content[0].text.text);
    for (th.history()) |entry| if (entry.data == .message) try t.expect(entry.data.message != .user);
}

test "one hundred steps keep only the last ten and a summary on restart and fork" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, id);
    defer disk.deinit();
    var opts: @import("../thread.zig").Options = .{ .id = id, .model = .{ .provider = "example", .id = "model" }, .durable = true, .code_mode = true };
    var th = try Thread.init(t.allocator, opts);
    defer th.deinit();
    var ticket = (try ack(&disk, &th, (try prompt(&th, null, "original task"))[0].effect.commit))[4].effect.model.ticket;
    const turn = th.currentTurn().?;
    for (1..100) |step| {
        if (step == 79) _ = try ack(&disk, &th, (try prompt(&th, null, "guide for step 80"))[0].effect.commit);
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        const code = try std.fmt.allocPrint(a, "{{\"code\":\"return {d}\"}}", .{step});
        const args = try std.json.parseFromSliceLeaky(std.json.Value, a, code, .{});
        var out = try th.step(.{ .model_event = .{ .timestamp = 42, .ticket = ticket, .data = .{ .finished = .{
            .content = &.{.{ .tool_call = .{ .name = "execute", .id = @fromBackingInt(step), .arguments = args } }},
        } } } });
        while (out.len != 0 and out[out.len - 1] == .effect and out[out.len - 1].effect == .commit)
            out = try ack(&disk, &th, out[out.len - 1].effect.commit);
        const next = out[out.len - 1].effect.model;
        ticket = next.ticket;
        try t.expectEqual(turn, th.currentTurn().?);
        if (step == 79) try t.expectEqualStrings("guide for step 80", next.items[next.items.len - 1].user.content[0].text.text);
    }
    _ = try ack(&disk, &th, try answer(&th, ticket, "step 100"));
    try t.expectEqual(201, th.store.context.items.len);
    var keep: u32 = 0;
    for (th.store.context.items[182..]) |item| keep += @intCast(try @import("../context.zig").tokens(item));
    const begin = (try th.step(.{ .compact = .{ .timestamp = 50, .keep_recent_tokens = keep } }))[0].effect.commit;
    const summary = (try ack(&disk, &th, begin))[2].effect.model;
    try t.expectEqual(182, summary.items.len);
    try t.expectEqualStrings("original task", summary.items[0].user.content[0].text.text);
    try t.expectEqualStrings("guide for step 80", summary.items[159].user.content[0].text.text);
    _ = try ack(&disk, &th, try answer(&th, summary.ticket, "Task and guidance checkpoint"));
    try expectLastTen(&th);
    var fresh = try Thread.init(t.allocator, opts);
    defer fresh.deinit();
    _ = try restore(&disk, &fresh);
    try expectLastTen(&fresh);
    opts.id = ids.ThreadId.init(123, 9);
    var child_disk = try Disk.open(io, tmp.dir, opts.id);
    defer child_disk.deinit();
    var child = try Thread.init(t.allocator, opts);
    defer child.deinit();
    _ = try ack(&child_disk, &child, (try child.forkFrom(&fresh, 80))[0].effect.commit);
    try expectLastTen(&child);
    var reopened = try Thread.init(t.allocator, opts);
    defer reopened.deinit();
    _ = try restore(&child_disk, &reopened);
    try expectLastTen(&reopened);
}

test "a delayed writer cannot publish under another owner's lock on the same inode" {
    if (@import("builtin").os.tag == .wasi or @import("builtin").os.tag == .windows) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var owner = std.heap.ArenaAllocator.init(t.allocator);
    defer owner.deinit();
    const a = owner.allocator();
    var old = try Disk.open(io, tmp.dir, id);
    defer old.deinit();
    var th = try init();
    defer th.deinit();
    const model = (try ack(&old, &th, (try prompt(&th, null, "task"))[0].effect.commit))[4].effect.model;
    const late = try answer(&th, model.ticket, "stale reply");
    old.lock.unlock(io);
    var current = try Disk.open(io, tmp.dir, id);
    defer current.deinit();
    const request: s.Load = .{ .id = id, .ticket = late.ticket };
    const before = (try current.load(a, request)).result.snapshot;
    try t.expectError(error.StaleWriter, old.commit(a, late));
    try t.expectError(error.StaleWriter, old.load(a, try uncertain(&th, late)));
    try t.expectEqual(0, (try th.step(.{ .committed = late.receipt() })).len);
    const after = (try current.load(a, request)).result.snapshot;
    try t.expectEqualStrings(before.state, after.state);
    try t.expectEqualStrings(before.segments[0], after.segments[0]);
    var fresh = try init();
    defer fresh.deinit();
    const resumed = try restore(&current, &fresh);
    const out = try ack(&current, &fresh, resumed[0].effect.commit);
    const next = out[out.len - 1].effect.model;
    const end = try ack(&current, &fresh, try answer(&fresh, next.ticket, "accepted reply"));
    try t.expectEqual(.completed, end[end.len - 1].event.turn_end.status);
    try t.expectError(error.StaleWriter, old.commit(a, late));
    const final = (try current.load(a, request)).result.snapshot;
    try t.expect(std.mem.find(u8, final.segments[0], "stale reply") == null);
    try t.expectEqual(1, std.mem.count(u8, final.segments[0], "accepted reply"));
}

test {
    _ = @import("faults.zig");
}
