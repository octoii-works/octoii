//! End-to-end recovery at publication, compaction and fork boundaries.
const std = @import("std");
const t = std.testing;
const io = t.io;
const f = @import("tests.zig");
const s = @import("../storage.zig");
const ids = @import("../ids.zig");
const msg = @import("../message.zig");
const kernel = @import("../thread.zig");
const Thread = kernel.Thread;
const Disk = @import("../native/store.zig").DiskStore;

fn countSystems(th: *const Thread) usize {
    var n: usize = 0;
    for (th.history()) |entry| {
        if (entry.data == .message and entry.data.message == .system) n += 1;
    }
    return n;
}

fn checkGuide(th: *const Thread, entry_id: ids.EntryId, blob: []const u8) !void {
    var n: usize = 0;
    for (th.history()) |entry| {
        if (entry.id != entry_id) continue;
        n += 1;
        try t.expectEqualStrings("guide", entry.request_id.?);
        try t.expectEqual(17, entry.timestamp);
        try t.expectEqualStrings(blob, entry.data.message.user.content[1].image.blob);
    }
    try t.expectEqual(1, n);
}

test "image steering survives both sides of publication and repeated recovery" {
    const png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    const decoder = std.base64.standard.Decoder;
    var bytes: [try decoder.calcSizeForSlice(png)]u8 = undefined;
    try decoder.decode(&bytes, png);
    const blob = std.fmt.bytesToHex(s.Attachment.init(.image, &bytes).digest, .lower);
    const guide: kernel.Input = .{ .prompt = .{ .timestamp = 17, .request_id = "guide", .content = &.{
        .{ .text = .{ .text = "inspect" } },
        .{ .image = .{ .blob = &blob, .mime_type = "image/png", .width = 1, .height = 1 } },
    } } };
    for ([_]bool{ false, true }) |published| {
        var tmp = t.tmpDir(.{});
        defer tmp.cleanup();
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        var entry_id: ids.EntryId = undefined;
        var turn: ids.EntryId = undefined;
        {
            var disk = try Disk.open(io, tmp.dir, f.id);
            defer disk.deinit();
            var th = try f.init();
            defer th.deinit();
            _ = try f.ack(&disk, &th, (try f.prompt(&th, "start", "task"))[0].effect.commit);
            turn = th.currentTurn().?;
            try disk.saveImage(a, &bytes);
            const before = th.store.position;
            const accepted = try f.ack(&disk, &th, (try th.step(guide))[0].effect.commit);
            try t.expectEqual(0, accepted[0].event.committed.entries.len);
            try t.expectEqual(before.offset, th.store.position.offset);
            try t.expectEqual(before.segment, th.store.position.segment);
            entry_id = accepted[1].event.input_accepted.entry;
        }
        {
            var disk = try Disk.open(io, tmp.dir, f.id);
            defer disk.deinit();
            var th = try f.init();
            defer th.deinit();
            const retry = try f.ack(&disk, &th, (try f.restore(&disk, &th))[0].effect.commit);
            const req = retry[retry.len - 1].effect.model;
            try t.expectEqual(1, req.items.len);
            try t.expectEqualSlices(u8, &bytes, try disk.readAttachment(a, .image, &blob));
            const pos = th.store.position;
            const duplicate = try th.step(guide);
            try t.expectEqual(1, duplicate.len);
            try t.expectEqual(entry_id, duplicate[0].event.input_accepted.entry);
            try t.expectEqual(turn, duplicate[0].event.input_accepted.turn);
            try t.expectEqual(pos, th.store.position);
            const commit = try f.answer(&th, req.ticket, "reply");
            try t.expectEqual(1, std.mem.count(u8, commit.history, &blob));
            disk.interrupt = if (published) .after_rename else .after_history;
            try t.expectError(error.OutcomeUnknown, disk.commit(a, commit));
        }
        {
            var disk = try Disk.open(io, tmp.dir, f.id);
            defer disk.deinit();
            var th = try f.init();
            defer th.deinit();
            var batch = try f.ack(&disk, &th, (try f.restore(&disk, &th))[0].effect.commit);
            try t.expectEqual(@as(usize, @intFromBool(!published)), th.store.steering.items.len);
            const req = batch[batch.len - 1].effect.model;
            try t.expectEqual(@as(usize, if (published) 3 else 1), req.items.len);
            if (!published) batch = try f.ack(&disk, &th, try f.answer(&th, req.ticket, "reply"));
            const next = batch[batch.len - 1].effect.model;
            try t.expectEqual(3, next.items.len);
            try t.expectEqualStrings(&blob, next.items[2].user.content[1].image.blob);
            try checkGuide(&th, entry_id, &blob);
            _ = try f.ack(&disk, &th, try f.answer(&th, next.ticket, "finished"));
        }
        var disk = try Disk.open(io, tmp.dir, f.id);
        defer disk.deinit();
        var th = try f.init();
        defer th.deinit();
        try t.expectEqual(0, (try f.restore(&disk, &th)).len);
        try checkGuide(&th, entry_id, &blob);
        try t.expectEqual(entry_id, (try th.step(guide))[0].event.input_accepted.entry);
        try t.expectEqual(4, th.store.usage.input.?);
    }
}

test "completed turn remains latest after compacting unapplied guidance" {
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, f.id);
    defer disk.deinit();
    var th = try f.init();
    defer th.deinit();
    _ = try f.ack(&disk, &th, (try f.prompt(&th, null, "first"))[0].effect.commit);
    const turn = th.currentTurn().?;
    const guide = (try f.ack(&disk, &th, (try f.prompt(&th, "unused", "unused guidance"))[0].effect.commit))[1].event.input_accepted.entry;
    const cancel = (try th.step(.{ .cancel = .{ .timestamp = 43, .turn = turn } }))[0].effect.commit;
    const cancelled = try f.ack(&disk, &th, (try f.ack(&disk, &th, cancel))[2].effect.commit);
    try t.expectEqual(guide, cancelled[cancelled.len - 1].event.turn_end.unprocessed[0]);
    const req = (try f.ack(&disk, &th, (try f.prompt(&th, null, "next"))[0].effect.commit))[4].effect.model;
    const latest = th.currentTurn().?;
    try t.expectEqual(2, req.items.len);
    _ = try f.ack(&disk, &th, try f.answer(&th, req.ticket, "ok"));
    const begin = (try th.step(.{ .compact = .{ .timestamp = 50, .keep_recent_tokens = 0 } }))[0].effect.commit;
    const summary = (try f.ack(&disk, &th, begin))[2].effect.model;
    try t.expectEqual(3, summary.items.len);
    _ = try f.ack(&disk, &th, try f.answer(&th, summary.ticket, "recap"));
    var fresh = try f.init();
    defer fresh.deinit();
    _ = try f.restore(&disk, &fresh);
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const end = (try disk.latestTurn(t.allocator, arena.allocator())).?;
    try t.expectEqual(latest, end.turn);
    try t.expectEqual(.completed, end.status);
    const page = try disk.unprocessed(t.allocator, arena.allocator(), .{ .id = guide });
    try t.expectEqual(1, page.entries.len);
    try t.expectEqual(turn, page.entries[0].turn.?);
    try t.expectEqualStrings("unused guidance", page.entries[0].data.message.user.content[0].text.text);
    const after = (try f.ack(&disk, &fresh, (try f.prompt(&fresh, null, "continue"))[0].effect.commit))[4].effect.model;
    try t.expectEqual(2, after.items.len);
    try t.expectEqualStrings("continue", after.items[1].user.content[0].text.text);
}

fn declare(th: *Thread, name: []const u8) !void {
    try th.replaceExternalTools(&.{.{ .name = name, .description = "Example", .input_schema = .{ .object = .empty } }});
}

fn complete(disk: *Disk, th: *Thread, body: []const u8) !void {
    const req = (try f.ack(disk, th, (try f.prompt(th, null, body))[0].effect.commit))[4].effect.model;
    _ = try f.ack(disk, th, try f.answer(th, req.ticket, "ok"));
}

fn compact(disk: *Disk, th: *Thread, keep: u32, body: []const u8) !void {
    const begin = (try th.step(.{ .compact = .{ .timestamp = 50, .keep_recent_tokens = keep } }))[0].effect.commit;
    const summary = (try f.ack(disk, th, begin))[2].effect.model;
    const result = try f.ack(disk, th, try f.answer(th, summary.ticket, body));
    const rows = result[0].event.committed.entries;
    try t.expectEqual(2, rows.len);
    try t.expect(rows[0].data == .usage and rows[1].data == .compaction);
    try t.expectEqual(.completed, result[1].event.compaction_end);
}

test "one baseline follows compaction across config changes, lost dispatch and fork" {
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, f.id);
    defer disk.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const opts: kernel.Options = .{ .id = f.id, .model = .{ .provider = "example", .id = "model" }, .code_mode = true, .durable = true };
    var cutoff: ids.EntryId = undefined;
    var ticket: ids.Ticket = undefined;
    const body = "Use \"quoted\" text.\n\n```zig\nconst x = \"hello\";\n```";
    const wrapped = "<summary>\n" ++ body ++ "\n</summary>";
    {
        var th = try Thread.init(t.allocator, opts);
        defer th.deinit();
        for ([_][]const u8{ "oldest.run", "older.run", "old.run" }) |name| {
            try declare(&th, name);
            try complete(&disk, &th, "task");
        }
        try t.expectEqual(3, countSystems(&th));
        // Keep the third turn, with a system delta between its messages.
        try compact(&disk, &th, 1, body);
        try t.expectEqual(1, countSystems(&th));
        try t.expect(!th.caps.baseline);
        const patch = (try th.step(.{ .configure = .{ .timestamp = 52, .reasoning = .high } }))[0].effect.commit;
        const config = try f.ack(&disk, &th, patch);
        try t.expectEqual(0, config[0].event.committed.entries.len);
        try t.expect(!th.caps.baseline);
    }
    {
        var th = try Thread.init(t.allocator, opts);
        defer th.deinit();
        try declare(&th, "current.run");
        try t.expectEqual(0, (try f.restore(&disk, &th)).len);
        try t.expectEqual(.high, th.settings.model_options.reasoning.?);
        try t.expectEqualStrings(wrapped, th.store.context.items[0].user.content[0].text.text);
        const first = (try f.prompt(&th, null, "continue"))[0].effect.commit;
        try t.expectEqual(2, std.mem.countScalar(u8, first.history, '\n'));
        try t.expectEqual(1, std.mem.count(u8, first.history, "\"role\":\"system\""));
        try t.expect(std.mem.find(u8, first.history, "current") != null);
        try t.expect(std.mem.find(u8, first.history, "- old") == null);
        const state = try s.codec.decodeState(a, first.state);
        cutoff = state.execution.?.cutoff;
        ticket = state.execution.?.ticket;
        try t.expectEqual(.high, state.execution.?.options.reasoning.?);
        // Lose the process between publication and releasing the model effect.
        _ = try disk.commit(a, first);
    }
    var fresh = try Thread.init(t.allocator, opts);
    defer fresh.deinit();
    try declare(&fresh, "current.run");
    const retry = (try f.restore(&disk, &fresh))[0].effect.commit;
    try t.expect(std.mem.find(u8, retry.history, "\"role\":\"system\"") == null);
    const out = try f.ack(&disk, &fresh, retry);
    const request = out[out.len - 1].effect.model;
    try t.expectEqual(try ticket.retry(), request.ticket);
    try t.expectEqual(cutoff, request.cutoff);
    try t.expectEqual(.high, request.options.reasoning.?);
    try t.expectEqualStrings(wrapped, request.items[0].user.content[0].text.text);
    try t.expectEqual(1, std.mem.count(u8, request.instructions, "- current"));
    try t.expect(std.mem.find(u8, request.instructions, "- old") == null);
    try t.expectEqual(2, countSystems(&fresh));
    const baseline = fresh.history()[fresh.history().len - 2];
    try t.expectEqual(cutoff, baseline.id);
    try t.expect(baseline.data.message.system.content != null);
    _ = try f.ack(&disk, &fresh, try f.answer(&fresh, request.ticket, "done"));
    try complete(&disk, &fresh, "unchanged");
    try t.expectEqual(2, countSystems(&fresh));

    var child_opts = opts;
    child_opts.id = .init(10, 7);
    var child = try Thread.init(t.allocator, child_opts);
    defer child.deinit();
    var dest = try Disk.open(io, tmp.dir, child_opts.id);
    defer dest.deinit();
    try declare(&child, "child.run");
    _ = try f.ack(&dest, &child, (try child.forkFrom(&fresh, 70))[0].effect.commit);
    try t.expectEqual(0, countSystems(&child));
    const next = (try f.prompt(&child, null, "child task"))[0].effect.commit;
    try t.expectEqual(1, std.mem.count(u8, next.history, "\"role\":\"system\""));
    const child_req = (try f.ack(&dest, &child, next))[4].effect.model;
    try t.expectEqual(1, std.mem.count(u8, child_req.instructions, "- child"));
    try t.expect(std.mem.find(u8, child_req.instructions, "- current") == null);
    try t.expectEqual(1, countSystems(&child));
    try t.expectEqualStrings(wrapped, child_req.items[0].user.content[0].text.text);
}

fn drive(disk: *Disk, th: *Thread, initial: []const kernel.Output) ![]const kernel.Output {
    var out = initial;
    while (out.len != 0) {
        const last = out[out.len - 1];
        if (last != .effect) break;
        switch (last.effect) {
            .commit => |c| out = try f.ack(disk, th, c),
            .discover => |request| {
                var scratch = std.heap.ArenaAllocator.init(t.allocator);
                defer scratch.deinit();
                const result = try @import("../env/discovery.zig").discover(th.caps.env.?, io, scratch.allocator(), request, 42);
                out = try th.step(.{ .discovered = result });
            },
            else => break,
        }
    }
    return out;
}

fn startRead(disk: *Disk, th: *Thread, ticket: ids.Ticket) !ids.Ticket {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const args = try std.json.parseFromSliceLeaky(std.json.Value, arena.allocator(),
        \\{"path":"fixture"}
    , .{});
    const out = try drive(disk, th, try th.step(.{ .model_event = .{ .ticket = ticket, .timestamp = 42, .data = .{ .finished = .{
        .content = &.{.{ .tool_call = .{ .id = @fromBackingInt(1), .name = "read", .arguments = args } }},
        .usage = .{ .input = 5, .output = 4 },
    } } } }));
    return out[out.len - 1].effect.tool.ticket;
}

fn deliverText(th: *Thread, ticket: ids.Ticket, body: []const u8) ![]const kernel.Output {
    return th.step(.{ .tool_result = .{ .ticket = ticket, .timestamp = 31, .status = .completed, .output = &.{.{ .text = .{ .text = body } }} } });
}

fn checkOrder(items: []const msg.Message) !void {
    try t.expectEqualStrings("task", items[0].user.content[0].text.text);
    try t.expectEqual(items[1].assistant.content[0].tool_call.id, items[2].tool_result.call_id);
    try t.expectEqualStrings("read result", items[2].tool_result.content[0].text.text);
    try t.expectEqualStrings("guide", items[3].user.content[0].text.text);
}

// Compare complete rows including timestamps and IDs, ignoring only the
// physical locations and the parent-only idempotency keys.
fn turnBytes(a: std.mem.Allocator, th: *const Thread, turn: ids.EntryId, inherited: bool) ![]const u8 {
    var rows: [5]s.Entry = undefined;
    var n: usize = 0;
    for (th.history()) |entry| {
        if (entry.turn != turn or entry.data != .message or entry.data.message == .system) continue;
        try t.expect(n < rows.len);
        if (entry.data.message == .user and !inherited) {
            try t.expectEqualStrings(if (n == 0) "root" else "steer", entry.request_id.?);
        } else try t.expectEqual(null, entry.request_id);
        rows[n] = entry;
        rows[n].request_id = null;
        n += 1;
    }
    try t.expectEqual(rows.len, n);
    try t.expectEqual(rows[0].timestamp, rows[1].timestamp);
    try t.expectEqual(17, rows[3].timestamp);
    try t.expect(rows[3].timestamp < rows[2].timestamp);
    try t.expect(@backingInt(rows[3].id) < @backingInt(rows[2].id));
    return s.codec.historyBytes(a, &rows);
}

test "steering retains physical order and message identity across compaction, recovery and fork" {
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, f.id);
    defer disk.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var mem = @import("../env/memory.zig").MemoryFS{ .gpa = t.allocator };
    defer mem.deinit();
    var opts: kernel.Options = .{ .id = f.id, .model = .{ .provider = "example", .id = "model" }, .durable = true, .env = .{ .fs = mem.interface("shared"), .cwd = "/app" } };
    var parent = try Thread.init(t.allocator, opts);
    defer parent.deinit();
    const earlier = try drive(&disk, &parent, try f.prompt(&parent, null, "earlier"));
    _ = try f.ack(&disk, &parent, try f.answer(&parent, earlier[earlier.len - 1].effect.model.ticket, "done"));
    const start = try drive(&disk, &parent, try f.prompt(&parent, "root", "task"));
    const ticket = start[start.len - 1].effect.model.ticket;
    const turn = parent.currentTurn().?;
    _ = try drive(&disk, &parent, try parent.step(.{ .prompt = .{ .timestamp = 17, .request_id = "steer", .content = &.{.{ .text = .{ .text = "guide" } }} } }));
    const call = try startRead(&disk, &parent, ticket);
    const result = try drive(&disk, &parent, try deliverText(&parent, call, "read result"));
    const next = result[result.len - 1].effect.model;
    try checkOrder(next.items[2..]);
    _ = try f.ack(&disk, &parent, try f.answer(&parent, next.ticket, "final"));
    const original = try turnBytes(a, &parent, turn, false);
    try compact(&disk, &parent, 20000, "earlier only");
    try t.expectEqualStrings(original, try turnBytes(a, &parent, turn, false));
    var fresh = try Thread.init(t.allocator, opts);
    defer fresh.deinit();
    try t.expectEqual(0, (try f.restore(&disk, &fresh)).len);
    try t.expectEqualStrings(original, try turnBytes(a, &fresh, turn, false));
    try checkOrder(fresh.store.context.items[1..]);
    opts.id = .init(101, 2);
    var dest = try Disk.open(io, tmp.dir, opts.id);
    defer dest.deinit();
    var child = try Thread.init(t.allocator, opts);
    defer child.deinit();
    _ = try drive(&dest, &child, try child.forkFrom(&fresh, 60));
    try t.expectEqualStrings(original, try turnBytes(a, &child, turn, true));
    var reopened = try Thread.init(t.allocator, opts);
    defer reopened.deinit();
    try t.expectEqual(0, (try f.restore(&dest, &reopened)).len);
    try t.expectEqualStrings(original, try turnBytes(a, &reopened, turn, true));
    const continued = try drive(&dest, &reopened, try f.prompt(&reopened, "root", "another"));
    const items = continued[continued.len - 1].effect.model.items;
    try t.expectEqual(7, items.len);
    try checkOrder(items[1..]);
    try t.expectEqualStrings("final", items[5].assistant.content[0].text.text);
    try t.expectEqualStrings("another", items[6].user.content[0].text.text);
}

test "lost publication of the final summary chunk charges each attempt once" {
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, f.id);
    defer disk.deinit();
    var opts: kernel.Options = .{
        .id = f.id,
        .model = .{ .provider = "example", .id = "model" },
        .compaction_model = .{ .ref = .{ .provider = "example", .id = "small" }, .context_window = 900 },
        .durable = true,
    };
    var th = try Thread.init(t.allocator, opts);
    defer th.deinit();
    const body: [1100]u8 = @splat('x');
    for (0..3) |_| try complete(&disk, &th, &body);
    const begin = (try th.step(.{ .compact = .{ .timestamp = 51, .keep_recent_tokens = 0 } }))[0].effect.commit;
    var out = try f.ack(&disk, &th, begin);
    var tickets: [3]ids.Ticket = undefined;
    for (&tickets, 0..) |*ticket, i| {
        const request = out[out.len - 1].effect.model;
        try t.expectEqual(.summary, request.purpose);
        try t.expectEqualStrings("small", request.model.id);
        ticket.* = request.ticket;
        const c = try f.answer(&th, ticket.*, if (i == 2) "final" else "candidate");
        if (i < 2) {
            out = try f.ack(&disk, &th, c);
            try t.expectEqual(null, th.store.compaction);
        } else {
            const receipt = c.receipt();
            disk.interrupt = .after_rename;
            try t.expectError(error.OutcomeUnknown, f.ack(&disk, &th, c));
            try t.expectEqual(10, th.store.usage.input.?);
            const confirmed = try f.load(&disk, &th, try f.uncertain(&th, c));
            try t.expectEqual(.completed, confirmed[1].event.compaction_end);
            try t.expectEqual(0, (try th.step(.{ .committed = receipt })).len);
        }
        try t.expectEqual(2 * (4 + i), th.store.usage.input.?);
        try t.expectEqual(4 + i, th.store.usage.output.?);
    }
    var fresh = try Thread.init(t.allocator, opts);
    defer fresh.deinit();
    try t.expectEqual(0, (try f.restore(&disk, &fresh)).len);
    try t.expectEqualDeep(th.store.usage, fresh.store.usage);
    try t.expectEqual(4, fresh.history().len);
    for (fresh.history()[0..3], tickets) |entry, ticket| {
        try t.expect(entry.data.usage.summary);
        try t.expectEqual(ticket, entry.data.usage.ticket);
        try t.expectEqual(.completed, entry.data.usage.status);
    }
    try t.expectEqualStrings("final", fresh.history()[3].data.compaction.summary);
    opts.id = .init(80, 12);
    var child = try Thread.init(t.allocator, opts);
    defer child.deinit();
    var dest = try Disk.open(io, tmp.dir, opts.id);
    defer dest.deinit();
    _ = try f.ack(&dest, &child, (try child.forkFrom(&fresh, 70))[0].effect.commit);
    try t.expectEqualDeep(@import("../model.zig").UsageTotals{}, child.store.usage);
    try t.expectEqual(1, child.history().len);
    try t.expectEqualStrings("final", child.history()[0].data.compaction.summary);
}

test "manual compaction waits for the active read and resumes the same turn after restart" {
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, f.id);
    defer disk.deinit();
    var mem = @import("../env/memory.zig").MemoryFS{ .gpa = t.allocator };
    defer mem.deinit();
    const opts: kernel.Options = .{ .id = f.id, .model = .{ .provider = "example", .id = "model" }, .durable = true, .env = .{ .fs = mem.interface("shared"), .cwd = "/app" } };
    var th = try Thread.init(t.allocator, opts);
    defer th.deinit();
    const first = try drive(&disk, &th, try f.prompt(&th, "original", "original task"));
    const turn = th.currentTurn().?;
    var model_ticket = first[first.len - 1].effect.model.ticket;
    for (0..9) |_| {
        const read = try startRead(&disk, &th, model_ticket);
        const completed = try drive(&disk, &th, try deliverText(&th, read, "previous"));
        model_ticket = completed[completed.len - 1].effect.model.ticket;
    }
    const ticket = try startRead(&disk, &th, model_ticket);
    const one = try drive(&disk, &th, try f.prompt(&th, null, "one"));
    try t.expectEqual(turn, one[1].event.input_accepted.turn);
    const manual: kernel.Input = .{ .compact = .{ .timestamp = 42, .keep_recent_tokens = 0 } };
    const queued = try drive(&disk, &th, try th.step(manual));
    for (queued) |o| try t.expect(o == .event);
    try t.expectEqual(0, (try th.step(manual)).len);
    _ = try drive(&disk, &th, try f.prompt(&th, null, "two"));
    try t.expectEqual(null, th.summaryJob());
    const launch = try drive(&disk, &th, try deliverText(&th, ticket, "ok"));
    const summary = launch[launch.len - 1].effect.model;
    try t.expectEqual(.summary, summary.purpose);
    try t.expectEqual(21, summary.items.len);
    try t.expectEqualStrings("original task", summary.items[0].user.content[0].text.text);
    for (0..10) |i| try t.expectEqual(summary.items[1 + 2 * i].assistant.content[0].tool_call.id, summary.items[2 + 2 * i].tool_result.call_id);
    const continued = try drive(&disk, &th, try f.ack(&disk, &th, try f.answer(&th, summary.ticket, "checkpoint")));
    const request = continued[continued.len - 1].effect.model;
    try t.expectEqual(.conversation, request.purpose);
    try t.expectEqual(3, request.items.len);
    try t.expectEqualStrings("one", request.items[1].user.content[0].text.text);
    try t.expectEqualStrings("two", request.items[2].user.content[0].text.text);
    const retry = try request.ticket.retry();

    var fresh = try Thread.init(t.allocator, opts);
    defer fresh.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const snapshot = try disk.load(arena.allocator(), (try fresh.restore(60))[0].effect.load);
    try t.expect(snapshot.result.snapshot.start.offset > 0);
    for (snapshot.result.snapshot.segments) |segment| try t.expect(std.mem.find(u8, segment, "original task") == null);
    const restored = try drive(&disk, &fresh, try fresh.step(.{ .loaded = snapshot }));
    try t.expectEqual(retry, restored[restored.len - 1].effect.model.ticket);
    try t.expectEqual(turn, fresh.currentTurn().?);
    const lookup = (try f.prompt(&fresh, "original", "original task"))[0].effect.load;
    const old = try f.load(&disk, &fresh, lookup);
    try t.expectEqual(turn, old[0].event.input_accepted.entry);
    const third = try drive(&disk, &fresh, try f.prompt(&fresh, null, "three"));
    try t.expectEqual(turn, third[1].event.input_accepted.turn);
    const more = try f.ack(&disk, &fresh, try f.answer(&fresh, retry, "progress"));
    const next = more[more.len - 1].effect.model;
    try t.expectEqual(.conversation, next.purpose);
    try t.expectEqual(5, next.items.len);
    try t.expectEqualStrings("three", next.items[4].user.content[0].text.text);
    const end = try f.ack(&disk, &fresh, try f.answer(&fresh, next.ticket, "done"));
    try t.expectEqual(turn, end[end.len - 1].event.turn_end.turn);
    var summaries: usize = 0;
    for (fresh.history()) |row| {
        if (row.data == .compaction) summaries += 1;
    }
    try t.expectEqual(1, summaries);
}

// Leave enough room for small control records but not a 32 KiB user entry.
fn almostFull(disk: *Disk, th: *Thread) !void {
    const buf = try t.allocator.alloc(u8, 940 * 1024);
    defer t.allocator.free(buf);
    @memset(buf, 'x');
    for (0..9) |i| {
        const n: usize = if (i < 8) buf.len else @intCast(s.codec.max_segment - th.store.position.offset - 16 * 1024);
        const out = try drive(disk, th, try f.prompt(th, null, buf[0..n]));
        const ticket = out[out.len - 1].effect.model.ticket;
        _ = try f.ack(disk, th, try f.answer(th, ticket, "ok"));
    }
    try t.expectEqual(1, th.store.position.segment);
    try t.expectEqual(1, countSystems(th));
    try t.expectEqual(null, th.store.compaction);
    try t.expectEqual(18, th.store.usage.input.?);
}

fn sealedDigest(disk: *Disk) ![32]u8 {
    const data = try disk.history.readFileAlloc(io, "000001.jsonl", t.allocator, .limited(s.codec.max_segment));
    defer t.allocator.free(data);
    var hash: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(data, &hash, .{});
    return hash;
}

fn committedEntries(batch: []const kernel.Output) ![]const s.Entry {
    var entries: ?[]const s.Entry = null;
    for (batch) |item| {
        if (item != .event or item.event != .committed) continue;
        try t.expect(entries == null);
        entries = item.event.committed.entries;
    }
    return entries orelse error.MissingCommitEvent;
}

test "cross-segment tool pair and steering survive lost confirmation without rebilling" {
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, f.id);
    defer disk.deinit();
    var mem = @import("../env/memory.zig").MemoryFS{ .gpa = t.allocator };
    defer mem.deinit();
    const opts: kernel.Options = .{ .id = f.id, .model = .{ .provider = "example", .id = "model" }, .durable = true, .env = .{ .fs = mem.interface("shared"), .cwd = "/app" } };
    var th = try Thread.init(t.allocator, opts);
    defer th.deinit();
    try almostFull(&disk, &th);
    try compact(&disk, &th, 1, "first summary");
    try t.expectEqual(0, countSystems(&th));
    try compact(&disk, &th, 0, "latest summary");
    try t.expectEqual(0, countSystems(&th));
    try t.expectEqual(1, th.store.compaction.?.segment);
    try t.expectEqual(22, th.store.usage.input.?);
    const start = try drive(&disk, &th, try f.prompt(&th, null, "read"));
    const call = try startRead(&disk, &th, start[start.len - 1].effect.model.ticket);
    const guide: [32 * 1024]u8 = @splat('g');
    const accepted = try drive(&disk, &th, try f.prompt(&th, null, &guide));
    const entry_id = accepted[1].event.input_accepted.entry;
    try t.expectEqual(1, th.store.position.segment);
    try t.expectEqual(1, countSystems(&th));
    try t.expectEqual(27, th.store.usage.input.?);
    const prior = try sealedDigest(&disk);
    const config = try drive(&disk, &th, try th.step(.{ .configure = .{ .timestamp = 47, .keep_recent_tokens = 99 } }));
    try t.expectEqual(0, config[0].event.committed.entries.len);
    const pending = try deliverText(&th, call, "found");
    const recorded = try f.ack(&disk, &th, pending[pending.len - 1].effect.commit);
    try t.expectEqual(0, (try committedEntries(recorded)).len);
    const query = recorded[recorded.len - 1].effect.discover;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const found = try @import("../env/discovery.zig").discover(th.caps.env.?, io, arena.allocator(), query, 48);
    const result = try th.step(.{ .discovered = found });
    const c = result[result.len - 1].effect.commit;
    try t.expectEqual(2, c.position.segment);
    try t.expectEqual(2, std.mem.countScalar(u8, c.history, '\n'));
    const receipt = c.receipt();
    disk.interrupt = .after_rename;
    try t.expectError(error.OutcomeUnknown, f.ack(&disk, &th, c));
    const out = try f.load(&disk, &th, try f.uncertain(&th, c));
    const rows = try committedEntries(out);
    try t.expectEqual(2, rows.len);
    try t.expectEqual(call.id, rows[0].data.message.tool_result.call_id);
    try t.expectEqual(entry_id, rows[1].id);
    const next = out[out.len - 1].effect.model;
    try t.expectEqual(5, next.items.len);
    try t.expectEqualStrings(&guide, next.items[4].user.content[0].text.text);
    const ticket = next.ticket;
    try t.expectEqual(0, (try th.step(.{ .committed = receipt })).len);
    _ = try f.ack(&disk, &th, try f.answer(&th, ticket, "done"));

    var fresh = try Thread.init(t.allocator, opts);
    defer fresh.deinit();
    try t.expectEqual(0, (try f.restore(&disk, &fresh)).len);
    try t.expectEqual(29, fresh.store.usage.input.?);
    try t.expectEqual(16, fresh.store.usage.output.?);
    try t.expectEqualDeep(th.store.usage, fresh.store.usage);
    try t.expectEqual(1, countSystems(&fresh));
    try t.expectEqual(1, fresh.store.compaction.?.segment);
    try t.expectEqual(2, fresh.store.position.segment);
    const items = fresh.store.context.items;
    try t.expectEqual(6, items.len);
    try t.expectEqualStrings("<summary>\nlatest summary\n</summary>", items[0].user.content[0].text.text);
    try t.expectEqual(call.id, items[2].assistant.content[0].tool_call.id);
    try t.expectEqual(call.id, items[3].tool_result.call_id);
    try t.expectEqualStrings(&guide, items[4].user.content[0].text.text);
    try t.expectEqual(prior, try sealedDigest(&disk));
}

test "a frozen cut at the old end includes a task accepted in the next segment" {
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, f.id);
    defer disk.deinit();
    var th = try f.init();
    defer th.deinit();
    try almostFull(&disk, &th);
    const old_end = th.store.position.offset;
    const begin = (try th.step(.{ .compact = .{ .timestamp = 50, .keep_recent_tokens = 0 } }))[0].effect.commit;
    const summary = (try f.ack(&disk, &th, begin))[2].effect.model.ticket;
    const task: [32 * 1024]u8 = @splat('n');
    const turn = (try f.ack(&disk, &th, (try f.prompt(&th, "new", &task))[0].effect.commit))[2].event.turn_start;
    try t.expectEqual(2, th.store.position.segment);
    const issued = try f.ack(&disk, &th, try f.answer(&th, summary, "summary"));
    const req = issued[issued.len - 1].effect.model;
    try t.expectEqual(2, req.items.len);
    try t.expectEqualStrings(&task, req.items[1].user.content[0].text.text);
    try t.expectEqual(2, th.store.compaction.?.segment);
    var fresh = try f.init();
    defer fresh.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const loaded = try disk.load(arena.allocator(), (try fresh.restore(80))[0].effect.load);
    const window = loaded.result.snapshot;
    try t.expectEqual(1, window.start.segment);
    try t.expectEqual(old_end, window.start.offset);
    try t.expectEqual(2, window.segments.len);
    try t.expectEqual(0, window.segments[0].len);
    try t.expectEqual(1, std.mem.count(u8, window.segments[1], &task));
    const replay = try drive(&disk, &fresh, try fresh.step(.{ .loaded = loaded }));
    const request = replay[replay.len - 1].effect.model;
    try t.expectEqual(turn, fresh.currentTurn().?);
    try t.expectEqual(2, request.items.len);
    try t.expectEqualStrings("<summary>\nsummary\n</summary>", request.items[0].user.content[0].text.text);
    try t.expectEqualStrings(&task, request.items[1].user.content[0].text.text);
    _ = try f.ack(&disk, &fresh, try f.answer(&fresh, request.ticket, "done"));
}

fn execute(th: *Thread, ticket: ids.Ticket, code: []const u8) ![]const kernel.Output {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    var args = std.json.Value{ .object = .empty };
    try args.object.put(arena.allocator(), "code", .{ .string = code });
    return th.step(.{ .model_event = .{ .ticket = ticket, .timestamp = 43, .data = .{ .finished = .{
        .content = &.{.{ .tool_call = .{ .id = @fromBackingInt(1), .name = "execute", .arguments = args } }},
    } } } });
}

test "unpublished complete history and execution log lines never replay" {
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    const opts: kernel.Options = .{ .id = f.id, .model = .{ .provider = "example", .id = "model" }, .code_mode = true, .durable = true };
    var ticket: ids.Ticket = undefined;
    {
        var disk = try Disk.open(io, tmp.dir, f.id);
        defer disk.deinit();
        var th = try Thread.init(t.allocator, opts);
        defer th.deinit();
        ticket = (try f.ack(&disk, &th, (try f.prompt(&th, null, "run"))[0].effect.commit))[4].effect.model.ticket;
        const c = (try execute(&th, ticket, "store('discarded',1); return 'discarded'"))[0].effect.commit;
        const log = c.execution_log.?;
        try t.expect(c.history.len != 0 and log.bytes.len != 0);
        disk.interrupt = .after_history;
        try t.expectError(error.OutcomeUnknown, f.ack(&disk, &th, c));
        var buf: [64]u8 = undefined;
        const path = try std.fmt.bufPrint(&buf, "executions/{d}.jsonl", .{@backingInt(log.parent)});
        try t.expectEqual(log.bytes.len, (try disk.dir.statFile(io, path, .{})).size);
        try t.expectEqual(c.position.offset, (try disk.history.statFile(io, "000001.jsonl", .{})).size);
    }
    var disk = try Disk.open(io, tmp.dir, f.id);
    defer disk.deinit();
    var th = try Thread.init(t.allocator, opts);
    defer th.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const loaded = try disk.load(arena.allocator(), (try th.restore(70))[0].effect.load);
    try t.expectEqual(null, loaded.result.snapshot.execution_log);
    try t.expect(std.mem.find(u8, loaded.result.snapshot.segments[0], "discarded") == null);
    const resumed = try drive(&disk, &th, try th.step(.{ .loaded = loaded }));
    const retry = resumed[resumed.len - 1].effect.model;
    try t.expectEqual(try ticket.retry(), retry.ticket);
    try t.expectEqual(1, retry.items.len);
    const done = try drive(&disk, &th, try execute(&th, retry.ticket, "return keys().length"));
    const req = done[done.len - 1].effect.model;
    try t.expectEqualStrings("0", req.items[2].tool_result.content[0].text.text);
    _ = try f.ack(&disk, &th, try f.answer(&th, req.ticket, "done"));
    var fresh = try Thread.init(t.allocator, opts);
    defer fresh.deinit();
    _ = try f.restore(&disk, &fresh);
    try t.expectEqualStrings("{}", fresh.store.code_store);
    try t.expect(std.mem.find(u8, try s.codec.historyBytes(arena.allocator(), fresh.history()), "discarded") == null);
}

test "lost script receipt, one hundred deliveries, compaction and fork isolate Store data" {
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(io, tmp.dir, f.id);
    defer disk.deinit();
    var opts: kernel.Options = .{
        .id = f.id,
        .model = .{ .provider = "example", .id = "model" },
        .external_tools = &.{.{ .name = "demo.lookup", .description = "Lookup", .input_schema = .{ .object = .empty }, .replay = .safe }},
        .durable = true,
    };
    var th = try Thread.init(t.allocator, opts);
    defer th.deinit();
    const start = (try f.ack(&disk, &th, (try f.prompt(&th, null, "save"))[0].effect.commit))[4].effect.model.ticket;
    const saved = "{\"count\":1}";
    var out = try execute(&th, start, "store('count',(load('count')||0)+1); return load('count')");
    while (out[out.len - 1].effect == .commit) {
        const c = out[out.len - 1].effect.commit;
        if (c.code_store == null) {
            out = try f.ack(&disk, &th, c);
            continue;
        }
        try t.expectEqualStrings(saved, c.code_store.?);
        const receipt = c.receipt();
        disk.interrupt = .after_rename;
        try t.expectError(error.OutcomeUnknown, f.ack(&disk, &th, c));
        try t.expectEqualStrings("{}", th.store.code_store);
        out = try f.load(&disk, &th, try f.uncertain(&th, c));
        const req = out[out.len - 1].effect.model;
        try t.expectEqualStrings("1", req.items[2].tool_result.content[0].text.text);
        const ticket = req.ticket;
        try t.expectEqual(0, (try th.step(.{ .committed = receipt })).len);
        _ = try f.ack(&disk, &th, try f.answer(&th, ticket, "saved"));
        break;
    }
    try t.expectEqualStrings(saved, th.store.code_store);
    var fresh = try Thread.init(t.allocator, opts);
    defer fresh.deinit();
    try t.expectEqual(0, (try f.restore(&disk, &fresh)).len);
    try t.expectEqualStrings(saved, fresh.store.code_store);

    const req = (try f.ack(&disk, &fresh, (try f.prompt(&fresh, null, "lookup"))[0].effect.commit))[4].effect.model.ticket;
    out = try execute(&fresh, req, "for(let i=0;i<100;i++) await tools.demo.lookup({i}); return load('count')");
    const payload: [256]u8 = @splat('z');
    var offset: usize = 0;
    var starts: usize = 0;
    var declarations: usize = 0;
    var deliveries: usize = 0;
    var dispatched: usize = 0;
    var scratch = std.heap.ArenaAllocator.init(t.allocator);
    defer scratch.deinit();
    while (true) {
        const effect = out[out.len - 1].effect;
        switch (effect) {
            .commit => |c| {
                defer _ = scratch.reset(.free_all);
                try t.expectEqual(null, c.code_store);
                const state = try s.codec.decodeState(scratch.allocator(), c.state);
                try t.expectEqualDeep(s.Blob.of(saved), state.code_store);
                try t.expect(std.mem.find(u8, c.state, &payload) == null);
                if (c.execution_log) |append| {
                    try t.expectEqual(offset, append.offset);
                    offset += append.bytes.len;
                    starts += std.mem.count(u8, append.bytes, "\"type\":\"start\"");
                    declarations += std.mem.count(u8, append.bytes, "\"type\":\"declare\"");
                    deliveries += std.mem.count(u8, append.bytes, "\"type\":\"delivery\"");
                    try t.expectEqual(offset, state.execution.?.tool.?.script.?.offset);
                    try t.expectEqual(dispatched, deliveries);
                }
                out = try f.ack(&disk, &fresh, c);
            },
            .tool => |call| {
                try t.expectEqualStrings("demo.lookup", call.name);
                try t.expect(dispatched < 100);
                try t.expectEqual(dispatched, deliveries);
                dispatched += 1;
                out = try deliverText(&fresh, call.ticket, &payload);
            },
            .model => |next| {
                try t.expectEqualStrings("1", next.items[next.items.len - 1].tool_result.content[0].text.text);
                _ = try f.ack(&disk, &fresh, try f.answer(&fresh, next.ticket, "done"));
                break;
            },
            else => return error.UnexpectedEffect,
        }
    }
    try t.expectEqual(1, starts);
    try t.expectEqual(100, declarations);
    try t.expectEqual(100, deliveries);
    try t.expectEqual(100, dispatched);
    try t.expect(offset > 100 * payload.len);
    try compact(&disk, &fresh, 0, "lookups complete");
    try t.expectEqual(1, fresh.store.context.items.len);
    opts.id = .init(101, 8);
    var dest = try Disk.open(io, tmp.dir, opts.id);
    defer dest.deinit();
    var child = try Thread.init(t.allocator, opts);
    defer child.deinit();
    _ = try drive(&dest, &child, try child.forkFrom(&fresh, 70));
    try t.expectEqualStrings(saved, child.store.code_store);
    const first = (try f.ack(&dest, &child, (try f.prompt(&child, null, "remove"))[0].effect.commit))[4].effect.model.ticket;
    const removed = try drive(&dest, &child, try execute(&child, first, "const n=load('count'); store('count',undefined); return n"));
    const next = removed[removed.len - 1].effect.model;
    try t.expectEqualStrings("1", next.items[next.items.len - 1].tool_result.content[0].text.text);
    _ = try f.ack(&dest, &child, try f.answer(&child, next.ticket, "done"));
    var reopened = try Thread.init(t.allocator, opts);
    defer reopened.deinit();
    _ = try f.restore(&dest, &reopened);
    try t.expectEqualStrings("{}", reopened.store.code_store);
    opts.id = f.id;
    var original = try Thread.init(t.allocator, opts);
    defer original.deinit();
    _ = try f.restore(&disk, &original);
    try t.expectEqualStrings(saved, original.store.code_store);
}
