//! Fail one allocation at a time in a complete exchange and compare every
//! publicly delivered batch, including the exact commit bytes, with a clean run.
const std = @import("std");
const t = std.testing;
const kernel = @import("../thread.zig");
const ids = @import("../ids.zig");
const msg = @import("../message.zig");
const encode = @import("../embedding/output.zig");
const A = std.mem.Allocator;
const Text = []const u8;

const Run = struct {
    th: *kernel.Thread,
    allocator: *t.FailingAllocator,
    scratch: A,
    trace: std.ArrayList(Text) = .empty,

    fn step(self: *Run, input: kernel.Input) ![]const kernel.Output {
        const th = self.th;
        const position = th.store.position;
        const sequence = th.store.sequence.next;
        const len = th.history().len;
        const status = th.status();
        const batch = th.step(input) catch |err| blk: {
            if (err != error.OutOfMemory or !self.allocator.has_induced_failure) return err;
            self.allocator.fail_index = std.math.maxInt(usize);
            if (th.runtime.pump == null) {
                try t.expectEqual(position, th.store.position);
                try t.expectEqual(sequence, th.store.sequence.next);
                try t.expectEqual(len, th.history().len);
                try t.expectEqual(status, th.status());
            } else {
                // An acknowledged prefix cannot be undone. Its outputs must
                // stay private until the continuation succeeds on retry.
                var confirmed = position;
                for (th.runtime.batch.items) |row| if (row == .event and row.event == .committed) {
                    confirmed = row.event.committed.position;
                };
                try t.expectEqual(confirmed, th.store.position);
                try t.expect(th.runtime.batch.items.len != 0);
            }
            break :blk try th.step(input);
        };
        const frame = try encode.frame(self.scratch, batch);
        try self.trace.append(self.scratch, frame.data);
        for (frame.files) |file| try self.trace.append(self.scratch, try self.scratch.dupe(u8, file.bytes));
        return batch;
    }

    fn drive(self: *Run, input: kernel.Input) ![]const kernel.Output {
        var out = try self.step(input);
        for (0..24) |_| {
            if (out.len == 0 or out[out.len - 1] != .effect) return out;
            out = switch (out[out.len - 1].effect) {
                .hook => |h| try self.step(.{ .transformed = .{
                    .ticket = h.call.ticket,
                    .timestamp = 5,
                    .patch = .{ .output = &.{.{ .text = .{ .text = "transformed" } }} },
                } }),
                .commit => |c| try self.step(.{ .committed = c.receipt() }),
                .discover => |d| try self.step(.{ .discovered = .{
                    .timestamp = 2,
                    .ticket = d.ticket,
                    .binding = d.binding,
                    .result = .{ .found = .{} },
                } }),
                else => return out,
            };
        }
        return error.UnexpectedLoop;
    }

    fn complete(self: *Run, ticket: ids.Ticket, value: i64) ![]const kernel.Output {
        return self.drive(.{ .tool_result = .{
            .ticket = ticket,
            .timestamp = 5,
            .status = .completed,
            .output = &.{.{ .text = .{ .text = if (value == 1) "first" else "second" } }},
            .structured_output = .{ .integer = value },
        } });
    }
};

const Scenario = enum { reads, script, memory_script };

fn call(a: A, n: u64, name: Text, args: anytype) !msg.AssistantContent {
    const bytes = try std.json.Stringify.valueAlloc(a, args, .{});
    return .{ .tool_call = .{ .id = @fromBackingInt(n), .name = name, .arguments = try std.json.parseFromSliceLeaky(std.json.Value, a, bytes, .{}) } };
}

fn exercise(a: A, scenario: Scenario, failure: ?usize, expected: []const Text) !struct { trace: []const Text, count: usize } {
    var fs = @import("../env/memory.zig").MemoryFS{ .gpa = t.allocator };
    defer fs.deinit();
    var failing = t.FailingAllocator.init(t.allocator, .{ .resize_fail_index = 0 });
    var th = try kernel.Thread.init(failing.allocator(), .{
        .id = .init(81, 99),
        .model = .{ .provider = "test", .id = "one" },
        .durable = scenario != .memory_script,
        .env = .{ .fs = fs.interface("files"), .cwd = "/work" },
        .code_mode = scenario != .reads,
        .hooks = .{ .after_tool_call = scenario == .reads },
    });
    defer th.deinit();
    var host = Run{ .th = &th, .allocator = &failing, .scratch = a };
    const start = failing.alloc_index;
    if (failure) |offset| failing.fail_index = start + offset;
    const initial = try host.drive(.{ .prompt = .{ .timestamp = 1, .content = &.{.{ .text = .{ .text = "inspect" } }} } });
    const model = initial[initial.len - 1].effect.model;
    const reads = [_]msg.AssistantContent{
        try call(a, 101, "glob", .{ .pattern = "*.zig" }),
        try call(a, 102, "grep", .{ .pattern = "hello" }),
    };
    const script = try call(a, 103, "execute", .{ .code =
        \\const pair=await Promise.all([tools.glob({pattern:"*.zig"}),tools.grep({pattern:"hello"})]);
        \\store("pair",pair); text("line\n".repeat(2001)); return pair;
    });
    const dispatch = try host.drive(.{ .model_event = .{
        .ticket = model.ticket,
        .timestamp = 3,
        .data = .{ .finished = .{ .content = if (scenario == .reads) &reads else &.{script} } },
    } });
    var calls: [2]ids.Ticket = undefined;
    var n: usize = 0;
    for (dispatch) |row| if (row == .effect and row.effect == .tool) {
        try t.expect(n < calls.len);
        calls[n] = row.effect.tool.ticket;
        n += 1;
    };
    try t.expectEqual(2, n);
    _ = try host.complete(calls[1], 2);
    _ = try host.drive(.{ .prompt = .{ .timestamp = 6, .content = &.{.{ .text = .{ .text = "guide" } }} } });
    const next = try host.complete(calls[0], 1);
    const final = next[next.len - 1].effect.model;
    if (scenario == .reads) {
        for (final.items[2..4]) |item| try t.expectEqualStrings("transformed", item.tool_result.content[0].text.text);
    } else {
        try t.expectEqualStrings("{\"pair\":[1,2]}", th.store.code_store);
        try t.expect(final.items[2].tool_result.details.?.object.contains("blob"));
    }
    const done = try host.drive(.{ .model_event = .{
        .ticket = final.ticket,
        .timestamp = 7,
        .data = .{ .finished = .{ .content = &.{.{ .text = .{ .text = "done" } }} } },
    } });
    try t.expectEqual(.completed, done[done.len - 1].event.turn_end.status);
    if (failure != null) {
        try t.expect(failing.has_induced_failure);
        try t.expectEqual(std.math.maxInt(usize), failing.fail_index);
        try t.expectEqual(expected.len, host.trace.items.len);
        for (expected, host.trace.items) |want, got| try t.expectEqualStrings(want, got);
    }
    return .{ .trace = host.trace.items, .count = failing.alloc_index - start };
}

fn sweep(scenario: Scenario) !void {
    var baseline = std.heap.ArenaAllocator.init(t.allocator);
    defer baseline.deinit();
    const clean = try exercise(baseline.allocator(), scenario, null, &.{});
    for (0..clean.count) |index| {
        errdefer std.debug.print("failed {s} allocation {d} of {d}\n", .{ @tagName(scenario), index, clean.count });
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        _ = try exercise(arena.allocator(), scenario, index, clean.trace);
    }
}

test "every parallel read allocation is retryable with identical outputs" {
    try sweep(.reads);
}

test "every durable script allocation is retryable with identical outputs" {
    try sweep(.script);
}

test "every memory script allocation is retryable with identical outputs" {
    try sweep(.memory_script);
}
