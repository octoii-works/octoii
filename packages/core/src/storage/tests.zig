const std = @import("std");
const t = std.testing;
const Thread = @import("../thread.zig").Thread;
const Output = @import("../thread.zig").Output;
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

test "summary JSONL golden vector" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const line =
        \\{"id":"128","timestamp":42,"type":"compaction","summary":"## Goal\nTest","from":{"segment":2,"offset":"32768"}}
    ;
    const row = try s.codec.decodeLine(arena.allocator(), line);
    try t.expectEqualStrings(line ++ "\n", try s.codec.historyBytes(arena.allocator(), &.{row}));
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
