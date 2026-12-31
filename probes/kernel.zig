//! Exercise only the API exposed to a downstream Zig package.
const std = @import("std");
const octoii = @import("octoii");

test {
    _ = @import("readers.zig");
}

test "a host can pair a tool result with an assistant call after restoring nextId" {
    const gpa = std.testing.allocator;
    var ids: octoii.IdSequence = .{};
    _ = try ids.take(octoii.EntryId);
    const call = try ids.take(octoii.CallId);
    const assistant: octoii.Message = .{ .assistant = .{
        .model = try octoii.ModelRef.parse("router/vendor/model"),
        .content = &.{.{ .tool_call = .{
            .id = call,
            .name = "read",
            .arguments = .{ .object = .empty },
        } }},
        .stop_reason = .tool_calls,
    } };
    const bytes = try assistant.encode(gpa);
    defer gpa.free(bytes);
    const restored = try octoii.Message.decode(gpa, bytes);
    defer restored.deinit();

    var resumed: octoii.IdSequence = .{ .next = ids.next };
    const result: octoii.Message = .{ .tool_result = .{
        .call_id = restored.value.assistant.content[0].tool_call.id,
        .name = "read",
        .status = .completed,
        .content = &.{.{ .text = .{ .text = "Hello" } }},
    } };
    try std.testing.expectEqual(call, result.tool_result.call_id);
    try std.testing.expectEqual(3, @backingInt(try resumed.take(octoii.EntryId)));
    const response = try result.encode(gpa);
    defer gpa.free(response);
    try std.testing.expectEqualStrings(
        \\{"role":"tool_result","callId":"2","name":"read","status":"completed","content":[{"type":"text","text":"Hello"}]}
    , response);
}

test "a host drives two turns with no filesystem or store" {
    var thread = try octoii.Thread.init(std.testing.allocator, .{
        .id = octoii.ThreadId.init(123, 7),
        .model = try octoii.ModelRef.parse("example/model"),
        .instructions = "You are Octoii.",
    });
    defer thread.deinit();

    for ([_][]const u8{ "Hello", "Continue" }, [_][]const u8{ "Hi", "OK" }, 0..) |question, answer, i| {
        const result = try thread.step(.{ .prompt = .{
            .timestamp = 1798421292987 + @as(u64, i) * 100,
            .request_id = if (i == 0) "client-7" else null,
            .content = &.{.{ .text = .{ .text = question } }},
        } });
        try std.testing.expectEqual(5, result.len);
        try std.testing.expectEqual(if (i == 0) @as(usize, 2) else 1, result[0].event.committed.entries.len);
        const receipt = result[1].event.input_accepted;
        try std.testing.expectEqual(receipt.entry, receipt.turn);
        try std.testing.expectEqual(receipt.turn, result[2].event.turn_start);
        const ticket = result[3].event.step_start;
        const request = result[4].effect.model;
        try std.testing.expectEqual(ticket, request.ticket);
        try std.testing.expectEqualStrings("You are Octoii.", request.instructions);
        try std.testing.expectEqual(1 + 2 * i, request.items.len);
        try std.testing.expectEqualStrings(question, request.items[2 * i].user.content[0].text.text);
        if (i == 1) try std.testing.expectEqualStrings("Hi", request.items[1].assistant.content[0].text.text);

        const done = try thread.step(.{ .model_event = .{
            .ticket = ticket,
            .timestamp = 1798421293017 + @as(u64, i) * 100,
            .data = .{ .finished = .{ .content = &.{.{ .text = .{ .text = answer } }} } },
        } });
        try std.testing.expectEqual(5, done.len);
        try std.testing.expectEqual(done[0].event.message_start.id, done[1].event.message_end.id);
        try std.testing.expectEqual(ticket, done[2].event.step_end.ticket);
        try std.testing.expectEqual(2, done[3].event.committed.entries.len);
        if (i == 0) try std.testing.expectEqual(534, done[3].event.committed.position.offset);
        try std.testing.expectEqual(receipt.turn, done[4].event.turn_end.turn);
        try std.testing.expectEqual(.completed, done[4].event.turn_end.status);
        try std.testing.expectEqual(.idle, thread.status());
    }
    try std.testing.expectEqual(7, thread.history().len);
}

// A single-threaded host for the public storage protocol, including WASI.
const FixtureStore = struct {
    state: []const u8 = "",
    log: ?[]const u8 = null,
    blob: ?[]const u8 = null,
    segment: []const u8 = "",
    position: ?octoii.Position = null,
    owner: std.mem.Allocator,

    pub fn commit(self: *@This(), _: std.mem.Allocator, candidate: octoii.Commit) !octoii.CommitReceipt {
        if (!std.meta.eql(candidate.expected, self.position) or candidate.position.segment != 1) return error.Conflict;
        const next = try self.owner.dupe(u8, candidate.state);
        self.segment = try std.mem.concat(self.owner, u8, &.{ self.segment, candidate.history });
        if (candidate.execution_log) |log| {
            self.log = try std.mem.concat(self.owner, u8, &.{ (self.log orelse @as([]const u8, ""))[0..log.offset], log.bytes });
        } else if (std.mem.find(u8, next, "\"script\":") == null) self.log = null;
        if (candidate.code_store) |data| self.blob = try self.owner.dupe(u8, data);
        if (std.mem.find(u8, next, "\"codeStore\":null") != null) self.blob = null;
        self.state = next;
        self.position = candidate.position;
        return candidate.receipt();
    }

    pub fn load(self: *@This(), arena: std.mem.Allocator, request: octoii.Load) !octoii.Loaded {
        if (request.verify) |c| {
            if (!std.mem.eql(u8, self.state, c.state) or !std.mem.eql(u8, self.segment[@intCast(c.start())..], c.history)) return error.Conflict;
            return .{ .ticket = request.ticket, .result = .{ .verified = c.receipt() } };
        }
        return .{ .ticket = request.ticket, .result = .{ .snapshot = .{
            .state = self.state,
            .execution_log = self.log,
            .code_store = self.blob,
            .segments = try arena.dupe([]const u8, &.{self.segment}),
        } } };
    }
};

test "embedded Store verifies a lost terminal receipt and restores without replaying events" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fixture: FixtureStore = .{ .owner = a };
    const store = octoii.Store.init(&fixture);
    const options: octoii.ThreadOptions = .{
        .id = octoii.ThreadId.init(55, 12),
        .model = try octoii.ModelRef.parse("example/model"),
        .durable = true,
    };
    const input: octoii.Input = .{ .prompt = .{
        .timestamp = 10,
        .request_id = "persistent-id",
        .content = &.{.{ .text = .{ .text = "hello" } }},
    } };
    var receipt: octoii.Receipt = undefined;
    {
        var th = try octoii.Thread.init(t.allocator, options);
        defer th.deinit();
        const start = (try th.step(input))[0].effect.commit;
        const result = try th.step(.{ .committed = try store.commit(a, start) });
        receipt = result[1].event.input_accepted;
        const last = (try th.step(.{ .model_event = .{
            .ticket = result[4].effect.model.ticket,
            .timestamp = 11,
            .data = .{ .finished = .{ .content = &.{.{ .text = .{ .text = "ok" } }} } },
        } }))[0].effect.commit;
        _ = try store.commit(a, last);
        const verify = (try th.step(.{ .commit_failed = .{ .ticket = last.ticket, .kind = .unknown } }))[0].effect.load;
        const confirmed = try th.step(.{ .loaded = try store.load(a, verify) });
        try t.expectEqual(.completed, confirmed[4].event.turn_end.status);
    }
    var th = try octoii.Thread.init(t.allocator, options);
    defer th.deinit();
    const request = (try th.restore(30))[0].effect.load;
    try t.expectEqual(0, (try th.step(.{ .loaded = try store.load(a, request) })).len);
    _ = arena.reset(.free_all);
    const duplicate = try th.step(input);
    try t.expectEqual(1, duplicate.len);
    try t.expectEqual(receipt, duplicate[0].event.input_accepted);
    try t.expectEqualStrings("ok", th.history()[2].data.message.assistant.content[0].text.text);
}

fn tool(a: std.mem.Allocator, e: octoii.ExecutionEnv, name: []const u8, args: []const u8) !octoii.ToolResult {
    return octoii.executeTool(e, std.testing.io, a, .{ .ticket = .{ .id = try octoii.CallId.parse("10") }, .name = name, .arguments = try std.json.parseFromSliceLeaky(std.json.Value, a, args, .{}) }, 1);
}

fn files(e: octoii.ExecutionEnv) !void {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    try t.expectEqual(.completed, (try tool(a, e, "write",
        \\{"path":"src/a.txt","content":"\ufeffone\r\ntwo\nthree"}
    )).status);
    try t.expectEqual(.completed, (try tool(a, e, "edit",
        \\{"path":"src/a.txt","edits":[{"old":"three","new":"III"},{"old":"one\ntwo","new":"A\nB"}]}
    )).status);
    try t.expectEqual(.failed, (try tool(a, e, "edit",
        \\{"path":"src/a.txt","edits":[{"old":"A","new":"bad"},{"old":"A\nB","new":"bad"}]}
    )).status);
    const result = try tool(a, e, "read",
        \\{"path":"src/a.txt"}
    );
    try t.expectEqualStrings("\xef\xbb\xbfA\r\nB\nIII", result.output[0].text.text);
    const grep = try tool(a, e, "grep",
        \\{"pattern":"^III$"}
    );
    try t.expect(std.mem.find(u8, grep.output[0].text.text, "\"line\":3") != null);
    const glob = try tool(a, e, "glob",
        \\{"pattern":"**/*.txt"}
    );
    try t.expect(std.mem.find(u8, glob.output[0].text.text, "src/a.txt") != null);
}
test "memory and native environments share file semantics" {
    var fs: octoii.MemoryFS = .{ .gpa = std.testing.allocator };
    defer fs.deinit();
    try files(.{ .fs = fs.interface("mem"), .cwd = "/project" });
}
test "native files exercise the shared implementation" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = std.testing.tmpDir(.{});
    defer tmp.cleanup();
    const dir = try tmp.dir.realPathFileAlloc(std.testing.io, ".", std.testing.allocator);
    defer std.testing.allocator.free(dir);
    var fs: octoii.NativeFS = .{};
    try files(.{ .fs = fs.interface("local"), .cwd = dir });
}

fn sendCalls(th: *octoii.Thread, ticket: octoii.Ticket, parts: []const octoii.AssistantContent) ![]const octoii.Output {
    return th.step(.{ .model_event = .{ .ticket = ticket, .timestamp = 2, .data = .{ .finished = .{ .content = parts } } } });
}
fn callBlock(a: std.mem.Allocator, name: []const u8, json: []const u8) !octoii.AssistantContent {
    return .{ .tool_call = .{ .id = try octoii.CallId.parse("1000"), .name = name, .arguments = try std.json.parseFromSliceLeaky(std.json.Value, a, json, .{}) } };
}
const start_input: octoii.Input = .{ .prompt = .{ .timestamp = 1, .content = &.{.{ .text = .{ .text = "Fix the typo" } }} } };

test "a completed snapshot drives native read edit and verification through one Thread" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.NativeFS = .{};
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("native"), .cwd = try tmp.dir.realPathFileAlloc(t.io, ".", a) };
    try tmp.dir.writeFile(t.io, .{ .sub_path = "file", .data = "teh" });
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(1, 1), .model = try octoii.ModelRef.parse("demo/one"), .env = env });
    defer th.deinit();
    const request = (try driveDiscovery(&th, try th.step(start_input)))[4].effect.model;
    try t.expectEqual(5, request.tools.len);
    const read = try callBlock(a, "read",
        \\{"path":"file"}
    );
    const edit = try callBlock(a, "edit",
        \\{"path":"file","edits":[{"old":"teh","new":"the"}]}
    );
    var outputs = try sendCalls(&th, request.ticket, &.{ read, edit, read });
    for (0..3) |i| {
        const invoke = outputs[outputs.len - 1].effect.tool;
        try t.expect(@backingInt(invoke.ticket.id) != 1000);
        const result = try octoii.executeTool(env, t.io, a, invoke, 10 + i);
        try t.expectEqual(.completed, result.status);
        outputs = try driveDiscovery(&th, try th.step(.{ .tool_result = result }));
    }
    const next = outputs[outputs.len - 1].effect.model;
    try t.expectEqual(5, next.items.len);
    try t.expectEqualStrings("teh", next.items[2].tool_result.content[0].text.text);
    try t.expectEqualStrings("the", next.items[4].tool_result.content[0].text.text);
    const end = try sendCalls(&th, next.ticket, &.{.{ .text = .{ .text = "Verified" } }});
    try t.expectEqual(.completed, end[end.len - 1].event.turn_end.status);
}

test "hooks replace invalid arguments once and transform only the final projection" {
    const t = std.testing;
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("memory"), .cwd = "/project" };
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(2, 2), .model = try octoii.ModelRef.parse("demo/one"), .env = env, .hooks = .{ .before_tool_call = true, .after_tool_call = true } });
    defer th.deinit();
    const request = (try driveDiscovery(&th, try th.step(start_input)))[4].effect.model;
    const outputs = try sendCalls(&th, request.ticket, &.{try callBlock(a, "write", "{}")});
    const hook = outputs[outputs.len - 1].effect.hook;
    const replacement = try callBlock(a, "write",
        \\{"path":"file","content":"hi"}
    );
    const before: octoii.Input = .{ .hook_resolved = .{ .ticket = hook.call.ticket, .timestamp = 3, .action = .{ .proceed = replacement.tool_call.arguments } } };
    const invoke = (try driveDiscovery(&th, try th.step(before)))[2].effect.tool;
    try t.expectEqual(hook.call.ticket, invoke.ticket);
    try t.expectEqual(0, (try th.step(before)).len);
    const result = try octoii.executeTool(env, t.io, a, invoke, 4);
    const post = (try th.step(.{ .tool_result = result }))[2].effect.hook;
    try t.expectEqual(.completed, post.result.?.status);
    const out = try th.step(.{ .transformed = .{ .ticket = invoke.ticket, .timestamp = 5, .patch = .{ .output = &.{.{ .text = .{ .text = "changed" } }} } } });
    const next = out[out.len - 1].effect.model;
    try t.expectEqualStrings("changed", next.items[2].tool_result.content[0].text.text);
    try t.expectEqual(0, next.items[1].assistant.content[0].tool_call.arguments.object.count());
}

fn driveDiscovery(th: *octoii.Thread, batch: []const octoii.Output) ![]const octoii.Output {
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    var out = batch;
    while (out.len != 0) {
        const last = out[out.len - 1];
        if (last != .effect or last.effect != .discover) break;
        out = try th.step(.{ .discovered = try octoii.discover(th.env.?, std.testing.io, arena.allocator(), last.effect.discover, 3) });
    }
    return out;
}

fn publish(th: *octoii.Thread, store: octoii.Store, a: std.mem.Allocator, batch: []const octoii.Output) ![]const octoii.Output {
    var out = batch;
    while (out.len == 1 and out[0] == .effect and out[0].effect == .commit) {
        out = try driveDiscovery(th, try th.step(.{ .committed = try store.commit(a, out[0].effect.commit) }));
    }
    return out;
}

fn recover(th: *octoii.Thread, store: octoii.Store, a: std.mem.Allocator) ![]const octoii.Output {
    const request = (try th.restore(9))[0].effect.load;
    return th.step(.{ .loaded = try store.load(a, request) });
}

test "an interrupted write is never dispatched twice and a read retries with the same call ID" {
    const t = std.testing;
    for ([_]bool{ false, true }) |safe| {
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        var fixture: FixtureStore = .{ .owner = a };
        const store = octoii.Store.init(&fixture);
        var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
        defer fs.deinit();
        const env: octoii.ExecutionEnv = .{ .fs = fs.interface("mem"), .cwd = "/project" };
        const options: octoii.ThreadOptions = .{ .id = octoii.ThreadId.init(10, 5), .model = try octoii.ModelRef.parse("test/model"), .env = env, .durable = true };
        var original: octoii.Ticket = undefined;
        {
            var th = try octoii.Thread.init(t.allocator, options);
            defer th.deinit();
            const request = (try publish(&th, store, a, try driveDiscovery(&th, try th.step(start_input))))[4].effect.model;
            const block = if (safe) try callBlock(a, "read",
                \\{"path":"file"}
            ) else try callBlock(a, "write",
                \\{"path":"file","content":"first"}
            );
            const launch = try publish(&th, store, a, try sendCalls(&th, request.ticket, &.{block}));
            const invoke = launch[launch.len - 1].effect.tool;
            original = invoke.ticket;
            _ = try octoii.executeTool(env, t.io, a, invoke, 3);
            _ = try tool(a, env, "write",
                \\{"path":"file","content":"later"}
            );
        }
        var restored = try octoii.Thread.init(t.allocator, options);
        defer restored.deinit();
        const actions = try publish(&restored, store, a, try recover(&restored, store, a));
        if (safe) {
            const retry = actions[actions.len - 1].effect.tool;
            try t.expectEqual(try original.retry(), retry.ticket);
            const result = try octoii.executeTool(env, t.io, a, retry, 10);
            try t.expectEqualStrings("later", result.output[0].text.text);
        } else {
            for (actions) |o| if (o == .effect) try t.expect(o.effect != .tool);
            const request = actions[actions.len - 1].effect.model;
            try t.expectEqual(.interrupted, request.items[2].tool_result.status);
            try t.expectEqual(original.id, request.items[2].tool_result.call_id);
            const file = try tool(a, env, "read",
                \\{"path":"file"}
            );
            try t.expectEqualStrings("later", file.output[0].text.text);
            _ = try publish(&restored, store, a, try sendCalls(&restored, request.ticket, &.{.{ .text = .{ .text = "checked" } }}));
            var again = try octoii.Thread.init(t.allocator, options);
            defer again.deinit();
            try t.expectEqual(0, (try recover(&again, store, a)).len);
        }
    }
}

test "restart before and after a tool preserves hooks and never reissues a completed write" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fixture: FixtureStore = .{ .owner = a };
    const store = octoii.Store.init(&fixture);
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("mem"), .cwd = "/project" };
    const opts: octoii.ThreadOptions = .{ .id = octoii.ThreadId.init(10, 7), .model = try octoii.ModelRef.parse("test/model"), .env = env, .durable = true, .hooks = .{ .before_tool_call = true, .after_tool_call = true } };
    var ticket: octoii.Ticket = undefined;
    {
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const request = (try publish(&th, store, a, try driveDiscovery(&th, try th.step(start_input))))[4].effect.model;
        const block = try callBlock(a, "write",
            \\{"path":"file","content":"data"}
        );
        const outputs = try publish(&th, store, a, try sendCalls(&th, request.ticket, &.{block}));
        ticket = outputs[outputs.len - 1].effect.hook.call.ticket;
    }
    {
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const pending = try publish(&th, store, a, try recover(&th, store, a));
        try t.expectEqual(ticket, pending[pending.len - 1].effect.hook.call.ticket);
        const invoke = (try publish(&th, store, a, try th.step(.{ .hook_resolved = .{ .ticket = ticket, .timestamp = 10, .action = .{ .proceed = null } } })))[2].effect.tool;
        const result = try octoii.executeTool(env, t.io, a, invoke, 11);
        const outputs = try publish(&th, store, a, try th.step(.{ .tool_result = result }));
        try t.expectEqual(.completed, outputs[outputs.len - 1].effect.hook.result.?.status);
    }
    var th = try octoii.Thread.init(t.allocator, opts);
    defer th.deinit();
    const outputs = try publish(&th, store, a, try recover(&th, store, a));
    const post = outputs[outputs.len - 1].effect.hook;
    try t.expectEqual(ticket, post.call.ticket);
    try t.expectEqualStrings("Wrote 4 bytes.", post.result.?.content[0].text.text);
    const next = try publish(&th, store, a, try th.step(.{ .transformed = .{ .ticket = ticket, .timestamp = 20, .patch = .{} } }));
    try t.expectEqual(3, next[next.len - 1].effect.model.items.len);
}

test "native shell preserves argument boundaries, output and partial timeout results" {
    const t = std.testing;
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const dir = try tmp.dir.realPathFileAlloc(t.io, ".", a);
    var base = std.process.Environ.Map.init(a);
    try base.put("EXAMPLE", "host");
    var host = try octoii.NativeShell.init(t.io, &base, tmp.dir, "local", "/bin/sh");
    const shell = host.interface();
    const argv = try shell.exec(t.io, a, .{ .argv = &.{ "/bin/echo", "a * b" } }, .{ .cwd = dir }, null);
    try t.expectEqualStrings("a * b\n", argv.output);
    const result = try shell.exec(t.io, a, .{ .shell = "printf 'one\\ntwo\\nthree\\n'; exit 7" }, .{ .cwd = dir, .max_output_lines = 1 }, null);
    try t.expectEqual(7, result.exit_code.?);
    try t.expectEqualStrings("three\n", result.output);
    try t.expectEqualStrings("one\ntwo\nthree\n", try std.Io.Dir.cwd().readFileAlloc(t.io, result.full_output_path.?, a, .limited(256)));
    const timeout = try shell.exec(t.io, a, .{ .shell = "printf partial; exec /bin/sleep 5" }, .{ .cwd = dir, .timeout_ms = 150 }, null);
    try t.expectEqual(.timed_out, timeout.termination);
    try t.expectEqualStrings("partial", timeout.output);
    const isolated = try shell.exec(t.io, a, .{ .shell = "printf '%s' \"$EXAMPLE:$TEST\"" }, .{ .cwd = dir, .inherit_env = false, .env = &.{.{ .name = "TEST", .value = "ok" }} }, null);
    try t.expectEqualStrings(":ok", isolated.output);
}

test "progress is provisional and cancellation pairs remaining calls without dispatch" {
    const t = std.testing;
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("memory"), .cwd = "/project" };
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(2, 3), .model = try octoii.ModelRef.parse("demo/one"), .env = env });
    defer th.deinit();
    const start = try driveDiscovery(&th, try th.step(start_input));
    const turn = start[2].event.turn_start;
    const write = try callBlock(a, "write",
        \\{"path":"test","content":"only once"}
    );
    const out = try driveDiscovery(&th, try sendCalls(&th, start[4].effect.model.ticket, &.{ write, write }));
    const first = out[out.len - 1].effect.tool;
    const pos = th.position;
    const progress: octoii.Input = .{ .tool_progress = .{ .ticket = first.ticket, .output = "working" } };
    try t.expectEqualStrings("working", (try th.step(progress))[0].event.tool_update.output);
    try t.expectEqual(pos, th.position);
    const result = try octoii.executeTool(env, t.io, a, first, 6);
    const stop = try th.step(.{ .cancel = .{ .turn = turn, .timestamp = 7 } });
    try t.expectEqual(first.ticket, stop[1].effect.cancel);
    try t.expectEqual(0, (try th.step(progress)).len);
    const done = try th.step(.{ .tool_result = result });
    for (done) |o| try t.expect(o == .event);
    try t.expectEqual(.cancelled, done[done.len - 1].event.turn_end.status);
    const entries = th.history();
    try t.expectEqual(.completed, entries[3].data.message.tool_result.status);
    try t.expectEqual(.cancelled, entries[4].data.message.tool_result.status);
}

test "reader skips an oversized first line and paginates across a UTF-8 split" {
    const t = std.testing;
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("memory"), .cwd = "/project", .home = "/home" };
    const data = try a.alloc(u8, 65535);
    @memset(data, 'a');
    data[53247] = '\n';
    const bytes = try std.mem.concat(a, u8, &.{ data, "字\nlast" });
    try env.fs.write.?(env.fs.context, t.io, "/home/page", bytes);
    const first = try tool(a, env, "read",
        \\{"path":"~/page"}
    );
    try t.expectEqual(1, first.diagnostics.len);
    try t.expectEqual(2, first.structured_output.?.object.get("nextOffset").?.integer);
    const second = try tool(a, env, "read",
        \\{"path":"~/page","offset":2,"limit":1}
    );
    const json = second.structured_output.?.object;
    try t.expect(std.mem.endsWith(u8, json.get("text").?.string, "字\n"));
    try t.expectEqual(3, json.get("nextOffset").?.integer);
    const third = try tool(a, env, "read",
        \\{"path":"~/page","offset":3}
    );
    try t.expectEqualStrings("last", third.output[0].text.text);
    try t.expect(!third.structured_output.?.object.contains("nextOffset"));
}

test "a read-only execution environment advertises only safe tools" {
    var fs: octoii.MemoryFS = .{ .gpa = std.testing.allocator };
    defer fs.deinit();
    var view = fs.interface("memory");
    view.write = null;
    var th = try octoii.Thread.init(std.testing.allocator, .{ .id = octoii.ThreadId.init(2, 4), .model = try octoii.ModelRef.parse("demo/one"), .env = .{ .fs = view, .cwd = "/" } });
    defer th.deinit();
    const request = (try driveDiscovery(&th, try th.step(start_input)))[4].effect.model;
    try std.testing.expectEqual(3, request.tools.len);
    for (request.tools) |def| try std.testing.expectEqual(.safe, def.replay);
}

test "disk-backed Shell is dispatched only after durable intent and is not reissued" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const dir = try tmp.dir.realPathFileAlloc(t.io, ".", a);
    var base = std.process.Environ.Map.init(a);
    var host = try octoii.NativeShell.init(t.io, &base, tmp.dir, "local", "/bin/sh");
    var fs: octoii.NativeFS = .{};
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("local"), .cwd = dir, .shell = host.interface() };
    const opts: octoii.ThreadOptions = .{ .id = octoii.ThreadId.init(70, 5), .model = try octoii.ModelRef.parse("test/model"), .env = env, .durable = true };
    {
        var disk = try octoii.DiskStore.open(t.io, tmp.dir, opts.id);
        defer disk.deinit();
        const store = octoii.Store.init(&disk);
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const req = (try publish(&th, store, a, try driveDiscovery(&th, try th.step(start_input))))[4].effect.model;
        try t.expectEqual(6, req.tools.len);
        const command = try callBlock(a, "shell",
            \\{"command":"printf x >> marker; printf ok"}
        );
        const batch = try publish(&th, store, a, try sendCalls(&th, req.ticket, &.{command}));
        const result = try octoii.executeTool(env, t.io, a, batch[batch.len - 1].effect.tool, 4);
        try t.expectEqual(.completed, result.status);
        try t.expectEqualStrings("ok", result.structured_output.?.object.get("output").?.string);
        // Crash before submitting tool_result.
    }
    var disk = try octoii.DiskStore.open(t.io, tmp.dir, opts.id);
    defer disk.deinit();
    const store = octoii.Store.init(&disk);
    var th = try octoii.Thread.init(t.allocator, opts);
    defer th.deinit();
    const actions = try publish(&th, store, a, try recover(&th, store, a));
    for (actions) |out| if (out == .effect) try t.expect(out.effect == .model);
    try t.expectEqual(.interrupted, actions[actions.len - 1].effect.model.items[2].tool_result.status);
    try t.expectEqualStrings("x", try tmp.dir.readFileAlloc(t.io, "marker", a, .limited(32)));
}

test "pre-call rejection blocks mutation, bypasses the after hook and consumes steering once" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("test"), .cwd = "/" };
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(1, 77), .model = try octoii.ModelRef.parse("test/model"), .env = env, .hooks = .{ .before_tool_call = true, .after_tool_call = true } });
    defer th.deinit();
    const model = (try driveDiscovery(&th, try th.step(start_input)))[4].effect.model;
    const one = try callBlock(arena.allocator(), "write",
        \\{"path":"test","content":"blocked"}
    );
    const actions = try sendCalls(&th, model.ticket, &.{one});
    const hook = actions[actions.len - 1].effect.hook;
    try t.expectEqual(.waiting, th.status());
    _ = try th.step(.{ .prompt = .{ .timestamp = 3, .content = &.{.{ .text = .{ .text = "Do something else" } }} } });
    const outputs = try th.step(.{ .hook_resolved = .{ .ticket = hook.call.ticket, .timestamp = 4, .action = .{ .skip = "Skipped by host" } } });
    for (outputs) |item| if (item == .effect) try t.expect(item.effect == .model);
    const request = outputs[outputs.len - 1].effect.model;
    try t.expectEqual(.failed, request.items[2].tool_result.status);
    try t.expectEqualStrings("Do something else", request.items[3].user.content[0].text.text);
    try t.expectEqual(0, fs.files.count());
}

test "discovery scopes writes to the final hook path and publishes only changed sections" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const e: octoii.ExecutionEnv = .{ .fs = fs.interface("test"), .cwd = "/app/src", .root = "/app", .home = "/home/dev" };
    const put = e.fs.write.?;
    try put(e.fs.context, t.io, "/home/dev/.octoii/AGENTS.md", "Global style");
    try put(e.fs.context, t.io, "/app/AGENTS.md", "Root rules");
    try put(e.fs.context, t.io, "/app/src/AGENTS.md", "Local rules");
    try put(e.fs.context, t.io, "/app/src/lib/AGENTS.md", "Rule A");
    try put(e.fs.context, t.io, "/app/.octoii/skills/build/SKILL.md", "---\nname: build\ndescription: Project build\n---\nUse make.");
    try put(e.fs.context, t.io, "/home/dev/.agents/skills/build/SKILL.md", "---\nname: build\ndescription: Global build\n---\nUse npm.");
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(99, 1), .model = try octoii.ModelRef.parse("demo/one"), .env = e, .hooks = .{ .before_tool_call = true } });
    defer th.deinit();
    const initial = (try th.step(start_input))[0].effect.discover;
    const default_reply = try octoii.discover(e, t.io, a, initial, 2);
    try t.expectEqual(0, default_reply.result.found.skills.len);
    try t.expectEqual(0, default_reply.result.found.diagnostics.len);
    const reply = try octoii.extensions.skills.discover(e, t.io, a, initial, 2);
    try t.expectEqual(1, reply.result.found.diagnostics.len);
    const first = (try th.step(.{ .discovered = reply }))[4].effect.model;
    const at = std.mem.find(u8, first.instructions, "Root rules").?;
    try t.expect(std.mem.find(u8, first.instructions, "Global style").? < at and at < std.mem.find(u8, first.instructions, "Local rules").?);
    try t.expect(std.mem.find(u8, first.instructions, "Project build") != null);
    for ([_][]const u8{ "Use make.", "Global build", "Rule A" }) |text| try t.expect(std.mem.find(u8, first.instructions, text) == null);
    const write = try callBlock(a, "write",
        \\{"path":"normal","content":"x"}
    );
    const replacement = try callBlock(a, "write",
        \\{"path":"lib/file","content":"x"}
    );
    var model = first;
    for ([_][]const u8{ "Rule A", "Rule B" }) |rule| {
        try put(e.fs.context, t.io, "/app/src/lib/AGENTS.md", rule);
        const hooks = try sendCalls(&th, model.ticket, &.{write});
        const hook = hooks[hooks.len - 1].effect.hook;
        const check = try th.step(.{ .hook_resolved = .{ .ticket = hook.call.ticket, .timestamp = 4, .action = .{ .proceed = replacement.tool_call.arguments } } });
        const query = check[check.len - 1].effect.discover;
        try t.expectEqualStrings("lib/file", query.query.paths[0]);
        const found = try octoii.discover(e, t.io, a, query, 5);
        const out = try th.step(.{ .discovered = found });
        model = out[out.len - 1].effect.model;
        try t.expectEqualStrings("instructions_changed", model.items[model.items.len - 1].tool_result.diagnostics[0].code.?);
        try t.expect(std.mem.find(u8, model.instructions, rule) != null);
        try t.expectEqual(1, th.history()[th.history().len - 1].data.message.system.sections.len);
        try t.expectEqual(0, (try th.step(.{ .discovered = found })).len);
    }
    try t.expect(!fs.files.contains("/app/src/lib/file"));
    const skill = try tool(a, e, "read",
        \\{"path":"/app/.octoii/skills/build/SKILL.md"}
    );
    try t.expect(std.mem.find(u8, skill.output[0].text.text, "Use make.") != null);
}

test "successful reads defer newly found rules until the next request, including within a batch" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const e: octoii.ExecutionEnv = .{ .fs = fs.interface("mem"), .cwd = "/src" };
    try e.fs.write.?(e.fs.context, t.io, "/src/dir/AGENTS.md", "Check formatting.");
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(99, 2), .model = try octoii.ModelRef.parse("demo/one"), .env = e });
    defer th.deinit();
    const req = (try driveDiscovery(&th, try th.step(start_input)))[4].effect.model;
    const read = try callBlock(a, "read",
        \\{"path":"dir/AGENTS.md"}
    );
    const write = try callBlock(a, "write",
        \\{"path":"dir/a","content":"test"}
    );
    const batch = try sendCalls(&th, req.ticket, &.{ read, write });
    const result = try octoii.executeTool(e, t.io, a, batch[batch.len - 1].effect.tool, 3);
    const out = try driveDiscovery(&th, try th.step(.{ .tool_result = result }));
    const next = out[out.len - 1].effect.model;
    try t.expectEqual(.completed, next.items[2].tool_result.status);
    try t.expectEqual(.failed, next.items[3].tool_result.status);
    try t.expect(std.mem.find(u8, next.instructions, "Check formatting.") != null);
    const retry = try driveDiscovery(&th, try sendCalls(&th, next.ticket, &.{write}));
    try t.expectEqualStrings("write", retry[retry.len - 1].effect.tool.name);
}

test "unreadable instructions reject before acceptance and a stale query cannot release a write" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const e: octoii.ExecutionEnv = .{ .fs = fs.interface("mem"), .cwd = "/src" };
    try e.fs.write.?(e.fs.context, t.io, "/src/AGENTS.md", "\xff");
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(99, 3), .model = try octoii.ModelRef.parse("demo/one"), .env = e });
    defer th.deinit();
    try t.expectEqual(.discovery, (try driveDiscovery(&th, try th.step(start_input)))[0].event.input_rejected.kind);
    try t.expectEqual(0, th.history().len);
    try e.fs.write.?(e.fs.context, t.io, "/src/AGENTS.md", "Valid");
    const req = (try driveDiscovery(&th, try th.step(start_input)))[4].effect.model;
    const write = try callBlock(a, "write",
        \\{"path":"a","content":"x"}
    );
    const out = try sendCalls(&th, req.ticket, &.{write});
    var stale = try octoii.discover(e, t.io, a, out[out.len - 1].effect.discover, 4);
    stale.binding = "other";
    try t.expectEqual(0, (try th.step(.{ .discovered = stale })).len);
    stale.binding = th.catalog.binding.?;
    _ = try th.step(.{ .cancel = .{ .turn = th.currentTurn().?, .timestamp = 4 } });
    try t.expectEqual(0, (try th.step(.{ .discovered = stale })).len);
    try t.expectEqual(.idle, th.status());
}

test "tools are paired before compaction, then discovery and steering precede the next model" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const env = octoii.ExecutionEnv{ .cwd = "/project", .fs = fs.interface("memory") };
    try env.fs.write.?(env.fs.context, t.io, "/project/file", "content");
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(4, 8), .model = try octoii.ModelRef.parse("example/test"), .env = env });
    defer th.deinit();
    const first = (try driveDiscovery(&th, try th.step(start_input)))[4].effect.model;
    const read = try callBlock(a, "read",
        \\{"path":"file"}
    );
    var out = try sendCalls(&th, first.ticket, &.{ read, read });
    const one = out[out.len - 3].effect.tool;
    const two = out[out.len - 1].effect.tool;
    const manual = octoii.Input{ .compact = .{ .timestamp = 11, .keep_recent_tokens = 0 } };
    _ = try th.step(manual);
    try t.expectEqual(0, (try th.step(manual)).len);
    _ = try th.step(.{ .prompt = .{ .timestamp = 12, .content = &.{.{ .text = .{ .text = "first guidance" } }} } });
    out = try driveDiscovery(&th, try th.step(.{ .tool_result = try octoii.executeTool(env, t.io, a, two, 13) }));
    for (out) |item| try t.expect(item == .event);
    out = try driveDiscovery(&th, try th.step(.{ .tool_result = try octoii.executeTool(env, t.io, a, one, 14) }));
    const summary = out[out.len - 1].effect.model;
    try t.expectEqual(.summary, summary.purpose);
    try t.expectEqual(4, summary.items.len);
    try t.expectEqual(one.ticket.id, summary.items[2].tool_result.call_id);
    try t.expectEqual(two.ticket.id, summary.items[3].tool_result.call_id);
    try env.fs.write.?(env.fs.context, t.io, "/project/AGENTS.md", "Check changed instructions");
    out = try sendCalls(&th, summary.ticket, &.{.{ .text = .{ .text = "paired" } }});
    const query = out[out.len - 1].effect.discover;
    _ = try th.step(.{ .prompt = .{ .timestamp = 16, .content = &.{.{ .text = .{ .text = "second guidance" } }} } });
    const next = try th.step(.{ .discovered = try octoii.discover(env, t.io, a, query, 17) });
    const req = next[next.len - 1].effect.model;
    try t.expectEqual(.conversation, req.purpose);
    try t.expect(std.mem.find(u8, req.instructions, "Check changed instructions") != null);
    try t.expectEqual(3, req.items.len);
    try t.expectEqualStrings("first guidance", req.items[1].user.content[0].text.text);
    try t.expectEqualStrings("second guidance", req.items[2].user.content[0].text.text);
}

test "rebuilding a compacted baseline refreshes only retained file scopes on the bound filesystem" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const env: octoii.ExecutionEnv = .{ .cwd = "/project", .fs = fs.interface("bound") };
    try env.fs.write.?(env.fs.context, t.io, "/project/sub/AGENTS.md", "Old scope");
    try env.fs.write.?(env.fs.context, t.io, "/project/sub/file", "retained");
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(4, 10), .model = try octoii.ModelRef.parse("example/test"), .env = env });
    defer th.deinit();
    const first = (try driveDiscovery(&th, try th.step(start_input)))[4].effect.model;
    _ = try sendCalls(&th, first.ticket, &.{.{ .text = .{ .text = "first" } }});
    const second = (try th.step(start_input))[4].effect.model;
    const read = try callBlock(a, "read",
        \\{"path":"sub/file"}
    );
    var out = try sendCalls(&th, second.ticket, &.{read});
    const result = try octoii.executeTool(env, t.io, a, out[out.len - 1].effect.tool, 3);
    out = try driveDiscovery(&th, try th.step(.{ .tool_result = result }));
    _ = try sendCalls(&th, out[out.len - 1].effect.model.ticket, &.{.{ .text = .{ .text = "second" } }});
    const summary = (try th.step(.{ .compact = .{ .timestamp = 44 } }))[2].effect.model;
    _ = try sendCalls(&th, summary.ticket, &.{.{ .text = .{ .text = "first done" } }});
    try env.fs.write.?(env.fs.context, t.io, "/project/sub/AGENTS.md", "New scope");
    const query = (try th.step(start_input))[0].effect.discover;
    try t.expectEqualStrings("/project/sub/file", query.retained_paths[0]);
    const req = (try th.step(.{ .discovered = try octoii.discover(env, t.io, a, query, 50) }))[4].effect.model;
    try t.expect(std.mem.find(u8, req.instructions, "New scope") != null);
    try t.expect(std.mem.find(u8, req.instructions, "Old scope") == null);
}

fn scriptBlock(a: std.mem.Allocator, code: []const u8) !octoii.AssistantContent {
    return callBlock(a, "execute", try std.json.Stringify.valueAlloc(a, .{ .code = code }, .{}));
}

const api = octoii.ToolDefinition{ .name = "my-api.issue.get", .description = "Find an issue", .input_schema = .{ .object = .empty }, .output_schema = .{ .object = .empty }, .execution_mode = .parallel, .replay = .safe };
fn childReply(ticket: octoii.Ticket, n: i64) octoii.Input {
    return .{ .tool_result = .{ .ticket = ticket, .timestamp = 10, .status = .completed, .output = &.{}, .structured_output = .{ .integer = n } } };
}
const parallel_script =
    \\const meta=search("issue find").matches[0];
    \\text(meta.path);
    \\const get=tools["my-api"]["issue.get"];
    \\const a=get({n:1}), b=get({n:2});
    \\const first=await Promise.race([a,b]);
    \\const both=await Promise.all([a,b]);
    \\store("both",both);
    \\console.log("winner",first);
    \\return both;
;
test "execute hides external tools, dispatches concurrently and exposes only explicit output" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(42, 1), .model = try octoii.ModelRef.parse("demo/one"), .external_tools = &.{api} });
    defer th.deinit();
    const req = (try th.step(start_input))[4].effect.model;
    try t.expectEqual(1, req.tools.len);
    try t.expectEqualStrings("execute", req.tools[0].name);
    try t.expect(std.mem.find(u8, req.instructions, "my-api") != null);
    try t.expect(std.mem.find(u8, req.instructions, api.name) == null);
    const outputs = try sendCalls(&th, req.ticket, &.{try scriptBlock(a, parallel_script)});
    var tickets: [2]octoii.Ticket = undefined;
    var n: usize = 0;
    for (outputs) |o| if (o == .effect and o.effect == .tool) {
        try t.expectEqualStrings(api.name, o.effect.tool.name);
        tickets[n] = o.effect.tool.ticket;
        n += 1;
    };
    try t.expectEqual(2, n);
    const partial = try th.step(childReply(tickets[1], 2));
    for (partial) |o| try t.expect(o != .effect);
    try t.expectEqual(0, (try th.step(childReply(tickets[1], 22))).len);
    const done = try th.step(childReply(tickets[0], 1));
    const next = done[done.len - 1].effect.model;
    try t.expectEqual(3, next.items.len);
    const r = next.items[2].tool_result;
    try t.expectEqual(.completed, r.status);
    try t.expectEqualStrings("tools[\"my-api\"][\"issue.get\"]", r.content[0].text.text);
    try t.expectEqualStrings("[1,2]", r.content[1].text.text);
    try t.expectEqualStrings("<console_output>\nwinner 2\n</console_output>", r.content[2].text.text);
    try t.expectEqualStrings("{\"both\":[1,2]}", th.code_store);
    const direct = try sendCalls(&th, next.ticket, &.{try callBlock(a, api.name, "{}")});
    const again = direct[direct.len - 1].effect.model;
    try t.expectEqual(.failed, again.items[4].tool_result.status);
    const error_case = try sendCalls(&th, again.ticket, &.{try scriptBlock(a, "store('both',0); text('preview'); throw Error('stop')")});
    const failed = error_case[error_case.len - 1].effect.model.items[6].tool_result;
    try t.expectEqual(.failed, failed.status);
    try t.expectEqualStrings("preview", failed.content[0].text.text);
    try t.expectEqualStrings("{\"both\":[1,2]}", th.code_store);
}

fn flushScript(th: *octoii.Thread, store: octoii.Store, a: std.mem.Allocator, initial: []const octoii.Output) ![]const octoii.Output {
    var out = initial;
    for (0..16) |_| {
        if (out.len == 0) return out;
        const last = out[out.len - 1];
        if (last != .effect or last.effect != .commit) return out;
        out = try th.step(.{ .committed = try store.commit(a, last.effect.commit) });
    }
    return error.TooManyCommits;
}

test "disk restart after B replays B, retries A and verifies a lost atomic Store publication" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const opts: octoii.ThreadOptions = .{ .id = octoii.ThreadId.init(56, 101), .model = try octoii.ModelRef.parse("demo/one"), .external_tools = &.{api}, .durable = true };
    var first: octoii.Ticket = undefined;
    {
        var disk = try octoii.DiskStore.open(t.io, tmp.dir, opts.id);
        defer disk.deinit();
        const store = octoii.Store.init(&disk);
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const req = (try flushScript(&th, store, a, try th.step(start_input)))[4].effect.model;
        const initial = try sendCalls(&th, req.ticket, &.{try scriptBlock(a, parallel_script)});
        try t.expectEqual(1, initial.len);
        const begin = try th.step(.{ .committed = try store.commit(a, initial[0].effect.commit) });
        try t.expect(begin[begin.len - 1].effect == .commit);
        const out = try flushScript(&th, store, a, begin);
        first = out[2].effect.tool.ticket;
        const second = out[4].effect.tool.ticket;
        const delivery = (try th.step(childReply(second, 2)))[0].effect.commit;
        _ = try store.commit(a, delivery);
    }
    {
        var disk = try octoii.DiskStore.open(t.io, tmp.dir, opts.id);
        defer disk.deinit();
        const store = octoii.Store.init(&disk);
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const actions = try recover(&th, store, a);
        const relaunch = try th.step(.{ .committed = try store.commit(a, actions[0].effect.commit) });
        var dispatched: usize = 0;
        for (relaunch) |o| if (o == .effect and o.effect == .tool) {
            try t.expectEqual(try first.retry(), o.effect.tool.ticket);
            dispatched += 1;
        };
        try t.expectEqual(1, dispatched);
        _ = try flushScript(&th, store, a, relaunch);
        const result = (try th.step(childReply(try first.retry(), 1)))[0].effect.commit;
        const candidate = try th.step(.{ .committed = try store.commit(a, result) });
        const c = candidate[candidate.len - 1].effect.commit;
        try t.expectEqualStrings("{}", th.code_store);
        try t.expectEqualStrings("{\"both\":[1,2]}", c.code_store.?);
        try t.expect(std.mem.find(u8, c.history, "winner 2") != null);
        disk.interrupt = .after_rename;
        try t.expectError(error.OutcomeUnknown, store.commit(a, c));
        const check = (try th.step(.{ .commit_failed = .{ .ticket = c.ticket, .kind = .unknown } }))[0].effect.load;
        const done = try th.step(.{ .loaded = try store.load(a, check) });
        try t.expectEqualStrings("{\"both\":[1,2]}", th.code_store);
        const req = done[done.len - 1].effect.model;
        _ = try flushScript(&th, store, a, try sendCalls(&th, req.ticket, &.{.{ .text = .{ .text = "ok" } }}));
    }
    var disk = try octoii.DiskStore.open(t.io, tmp.dir, opts.id);
    defer disk.deinit();
    var th = try octoii.Thread.init(t.allocator, opts);
    defer th.deinit();
    const store = octoii.Store.init(&disk);
    try t.expectEqual(0, (try recover(&th, store, a)).len);
    try t.expectEqualStrings("{\"both\":[1,2]}", th.code_store);
    var child = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(56, 102), .model = opts.model, .code_mode = true });
    defer child.deinit();
    _ = try child.forkFrom(&th, 19);
    const req = (try child.step(start_input))[4].effect.model;
    const out = try sendCalls(&child, req.ticket, &.{try scriptBlock(a, "const v=load('both'); store('both',undefined); return v")});
    const items = out[out.len - 1].effect.model.items;
    try t.expectEqualStrings("[1,2]", items[items.len - 1].tool_result.content[0].text.text);
    try t.expectEqualStrings("{}", child.code_store);
    try t.expectEqualStrings("{\"both\":[1,2]}", th.code_store);
}

test "an uncertain unsafe child becomes a catchable interruption and is never run twice" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fixture: FixtureStore = .{ .owner = a };
    const store = octoii.Store.init(&fixture);
    var unsafe = api;
    unsafe.replay = .unsafe;
    const opts: octoii.ThreadOptions = .{ .id = octoii.ThreadId.init(88, 100), .model = try octoii.ModelRef.parse("demo/one"), .external_tools = &.{unsafe}, .durable = true };
    {
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const req = (try flushScript(&th, store, a, try th.step(start_input)))[4].effect.model;
        const out = try flushScript(&th, store, a, try sendCalls(&th, req.ticket, &.{try scriptBlock(a,
            \\try { await tools["my-api"]["issue.get"]({}) } catch(e) { return e.code }
        )}));
        try t.expectEqualStrings(api.name, out[out.len - 1].effect.tool.name);
    }
    var th = try octoii.Thread.init(t.allocator, opts);
    defer th.deinit();
    const out = try flushScript(&th, store, a, try recover(&th, store, a));
    const req = out[out.len - 1].effect.model;
    try t.expectEqualStrings("interrupted", req.items[2].tool_result.content[0].text.text);
}

test "script hooks check the rewritten write path before dispatch" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("fixture"), .cwd = "/project" };
    try env.fs.write.?(env.fs.context, t.io, "/project/sub/AGENTS.md", "Check formatting");
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(17, 5), .model = try octoii.ModelRef.parse("demo/one"), .env = env, .code_mode = true, .hooks = .{ .before_tool_call = true, .after_tool_call = true } });
    defer th.deinit();
    const req = (try driveDiscovery(&th, try th.step(start_input)))[4].effect.model;
    var out = try sendCalls(&th, req.ticket, &.{try scriptBlock(a,
        \\try { await tools.write({path:"a",content:"ok"}); } catch(e) { return e.code; }
    )});
    const parent = out[out.len - 1].effect.hook.call;
    try t.expectEqualStrings("execute", parent.name);
    out = try th.step(.{ .hook_resolved = .{ .ticket = parent.ticket, .timestamp = 4, .action = .{ .proceed = null } } });
    const child = out[out.len - 1].effect.hook.call;
    try t.expectEqualStrings("write", child.name);
    const args = try callBlock(a, "write",
        \\{"path":"sub/b","content":"check"}
    );
    out = try th.step(.{ .hook_resolved = .{ .ticket = child.ticket, .timestamp = 5, .action = .{ .proceed = args.tool_call.arguments } } });
    try t.expectEqualStrings("sub/b", out[out.len - 1].effect.discover.query.paths[0]);
    out = try driveDiscovery(&th, out);
    const post = out[out.len - 1].effect.hook;
    try t.expectEqual(parent.ticket, post.call.ticket);
    try t.expectEqualStrings("instructions_changed", post.result.?.content[0].text.text);
    out = try th.step(.{ .transformed = .{ .ticket = parent.ticket, .timestamp = 7, .patch = .{} } });
    try t.expect(std.mem.find(u8, out[out.len - 1].effect.model.instructions, "Check formatting") != null);
    try t.expect(!fs.files.contains("/project/sub/b"));
}

test "a sequential child is a barrier and a detached call is cancelled before the parent settles" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var serial = api;
    serial.name = "my-api.update";
    serial.execution_mode = .sequential;
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(23, 1), .model = try octoii.ModelRef.parse("demo/one"), .external_tools = &.{ api, serial } });
    defer th.deinit();
    const req = (try th.step(start_input))[4].effect.model;
    var out = try sendCalls(&th, req.ticket, &.{try scriptBlock(a,
        \\const api=tools["my-api"], get=api["issue.get"];
        \\return await Promise.all([get(),api.update(),get()]);
    )});
    for ([_][]const u8{ api.name, serial.name, api.name }) |name| {
        var count: usize = 0;
        for (out) |o| if (o == .effect) {
            count += 1;
        };
        try t.expectEqual(1, count);
        const call = out[out.len - 1].effect.tool;
        try t.expectEqualStrings(name, call.name);
        out = try th.step(childReply(call.ticket, 5));
    }
    const next = out[out.len - 1].effect.model;
    try t.expectEqualStrings("[5,5,5]", next.items[2].tool_result.content[0].text.text);
    out = try sendCalls(&th, next.ticket, &.{try scriptBlock(a,
        \\const get=tools["my-api"]["issue.get"];
        \\store("bad",true);
        \\return await Promise.race([get(),get()]);
    )});
    const first = out[out.len - 3].effect.tool.ticket;
    const second = out[out.len - 1].effect.tool.ticket;
    out = try th.step(childReply(first, 7));
    try t.expectEqual(second, out[out.len - 1].effect.cancel);
    out = try th.step(childReply(second, 8));
    try t.expectEqual(.failed, out[out.len - 1].effect.model.items[4].tool_result.status);
    try t.expectEqualStrings("{}", th.code_store);
}

test "registration rejects collisions and reserved namespaces" {
    const t = std.testing;
    var invalid = api;
    const model = try octoii.ModelRef.parse("demo/one");
    const id = octoii.ThreadId.init(19, 5);
    for ([_][]const u8{ "read.file", "execute.nested", "invalid", "a.", ".no" }) |name| {
        invalid.name = name;
        try t.expectError(error.InvalidToolName, octoii.Thread.init(t.allocator, .{ .id = id, .model = model, .external_tools = &.{invalid} }));
    }
    try t.expectError(error.DuplicateTool, octoii.Thread.init(t.allocator, .{ .id = id, .model = model, .external_tools = &.{ api, api } }));
}

test "recovery compares a pending call against actual JS declarations before reissuing it" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fixture: FixtureStore = .{ .owner = a };
    const store = octoii.Store.init(&fixture);
    const opts: octoii.ThreadOptions = .{ .id = octoii.ThreadId.init(5, 23), .model = try octoii.ModelRef.parse("demo/one"), .external_tools = &.{api}, .durable = true };
    {
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const req = (try flushScript(&th, store, a, try th.step(start_input)))[4].effect.model;
        _ = try flushScript(&th, store, a, try sendCalls(&th, req.ticket, &.{try scriptBlock(a,
            \\return await tools["my-api"]["issue.get"]({value:42})
        )}));
    }
    const original = fixture.log.?;
    fixture.log = original[0 .. original.len - 1];
    {
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        try t.expectError(error.Corrupt, recover(&th, store, a));
    }
    const needle =
        \\"args":"{\"value\":42}"
    ;
    const replacement =
        \\"args":"{\"value\":43}"
    ;
    fixture.log = try std.mem.replaceOwned(u8, a, original, needle, replacement);
    fixture.state = try std.mem.replaceOwned(u8, a, fixture.state, needle, replacement);
    try t.expect(!std.mem.eql(u8, fixture.log.?, original));
    var th = try octoii.Thread.init(t.allocator, opts);
    defer th.deinit();
    const out = try flushScript(&th, store, a, try recover(&th, store, a));
    for (out) |o| if (o == .effect) try t.expect(o.effect != .tool);
    const result = out[out.len - 1].effect.model.items[2].tool_result;
    try t.expectEqualStrings("replay_conflict", result.diagnostics[0].code.?);
}

test "script concurrency is capped at eight, preserves original slots and cancels the whole turn" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(5, 71), .model = try octoii.ModelRef.parse("demo/one"), .external_tools = &.{api} });
    defer th.deinit();
    const req = (try th.step(start_input))[4].effect.model;
    var out = try sendCalls(&th, req.ticket, &.{try scriptBlock(arena.allocator(),
        \\store("tentative",42);
        \\const get=tools["my-api"]["issue.get"];
        \\return Promise.all(Array.from({length:10},(_,n)=>get({n})));
    )});
    var tickets: [8]octoii.Ticket = undefined;
    var n: usize = 0;
    for (out) |o| if (o == .effect and o.effect == .tool) {
        try t.expect(n < 8);
        tickets[n] = o.effect.tool.ticket;
        n += 1;
    };
    try t.expectEqual(8, n);
    out = try th.step(childReply(tickets[2], 2));
    const ninth = out[out.len - 1].effect.tool;
    try t.expectEqualStrings("8", ninth.arguments.object.get("n").?.number_string);
    tickets[2] = ninth.ticket;
    out = try th.step(.{ .cancel = .{ .timestamp = 42, .turn = th.currentTurn().? } });
    n = 0;
    for (out) |o| if (o == .effect and o.effect == .cancel) {
        n += 1;
    };
    try t.expectEqual(8, n);
    for (tickets) |ticket| out = try th.step(childReply(ticket, 1));
    try t.expectEqual(.cancelled, out[out.len - 1].event.turn_end.status);
    try t.expectEqualStrings("{}", th.code_store);
}

test "live VM consumes each delivery once and directory updates only affect the next script" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(91, 7), .model = try octoii.ModelRef.parse("demo/one"), .code_mode = true });
    defer th.deinit();
    try th.replaceExternalTools(&.{api});
    const req = (try th.step(start_input))[4].effect.model;
    try t.expect(std.mem.find(u8, req.instructions, "my-api") != null);
    const src =
        \\const get=tools["my-api"]["issue.get"];
        \\const first=await get({n:1});
        \\const second=await get({n:2});
        \\return [first,second,search().matches.length]
    ;
    var out = try sendCalls(&th, req.ticket, &.{try scriptBlock(a, src)});
    const first = out[out.len - 1].effect.tool;
    const vm = th.vm.machine.?;
    try t.expectEqual(0, vm.consumed);
    var extra = api;
    extra.name = "my-api.another";
    try t.expectError(error.DuplicateTool, th.replaceExternalTools(&.{ extra, extra }));
    try th.replaceExternalTools(&.{ extra, api });
    const n = th.history().len;
    out = try th.step(childReply(first.ticket, 4));
    const second = out[out.len - 1].effect.tool;
    try t.expect(th.vm.machine.? == vm);
    try t.expectEqual(1, vm.consumed);
    out = try th.step(childReply(second.ticket, 5));
    try t.expect(th.vm.machine == null);
    const next = out[out.len - 1].effect.model;
    try t.expectEqualStrings("[4,5,1]", next.items[2].tool_result.content[0].text.text);
    try t.expectEqual(n + 1, th.history().len);
    out = try sendCalls(&th, next.ticket, &.{try scriptBlock(a, "return search().matches.length")});
    const again = out[out.len - 1].effect.model;
    try t.expectEqualStrings("2", again.items[4].tool_result.content[0].text.text);
    extra.name = "other.lookup";
    try th.replaceExternalTools(&.{extra});
    out = try sendCalls(&th, again.ticket, &.{try scriptBlock(a, "return search().matches[0].name")});
    const final = out[out.len - 1].effect.model;
    try t.expect(std.mem.find(u8, final.instructions, "other") != null);
    try t.expect(std.mem.find(u8, final.instructions, "my-api") == null);
    try t.expectEqualStrings("other.lookup", final.items[6].tool_result.content[0].text.text);
    const delta = th.history()[th.history().len - 1].data.message.system;
    try t.expectEqual(1, delta.sections.len);
    try t.expectEqualStrings("codemode", delta.sections[0].name);
}

test "withdrawal during a child hook rejects the promise without dispatch" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(91, 8), .model = try octoii.ModelRef.parse("demo/one"), .external_tools = &.{api}, .hooks = .{ .before_tool_call = true } });
    defer th.deinit();
    const req = (try th.step(start_input))[4].effect.model;
    var out = try sendCalls(&th, req.ticket, &.{try scriptBlock(arena.allocator(),
        \\try { await tools["my-api"]["issue.get"]({}) } catch(e) { return e.code }
    )});
    const parent = out[out.len - 1].effect.hook.call.ticket;
    out = try th.step(.{ .hook_resolved = .{ .ticket = parent, .timestamp = 4, .action = .{ .proceed = null } } });
    const child = out[out.len - 1].effect.hook.call.ticket;
    try th.replaceExternalTools(&.{});
    out = try th.step(.{ .hook_resolved = .{ .ticket = child, .timestamp = 5, .action = .{ .proceed = null } } });
    for (out) |o| if (o == .effect) try t.expect(o.effect == .model);
    try t.expectEqualStrings("unavailable", out[out.len - 1].effect.model.items[2].tool_result.content[0].text.text);
}

test "restart uses frozen search results and refuses a changed pending contract or source" {
    const t = std.testing;
    const Change = enum { none, policy, source };
    for (std.meta.tags(Change)) |change| {
        const changed = change != .none;
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        var fixture: FixtureStore = .{ .owner = a };
        const store = octoii.Store.init(&fixture);
        var opts: octoii.ThreadOptions = .{ .id = octoii.ThreadId.init(92, 1), .model = try octoii.ModelRef.parse("demo/one"), .external_tools = &.{api}, .durable = true };
        {
            var th = try octoii.Thread.init(t.allocator, opts);
            defer th.deinit();
            const req = (try flushScript(&th, store, a, try th.step(start_input)))[4].effect.model;
            const out = try flushScript(&th, store, a, try sendCalls(&th, req.ticket, &.{try scriptBlock(a,
                \\try {
                \\  const n=await tools["my-api"]["issue.get"]({});
                \\  return [n,search().matches.length];
                \\} catch(e) {return e.code}
            )}));
            try t.expect(out[out.len - 1].effect == .tool);
        }
        var extra = api;
        extra.name = "extra.lookup";
        var current = api;
        switch (change) {
            .none => {},
            .policy => current.replay = .unsafe,
            .source => current.source = "different-host",
        }
        opts.external_tools = &.{ current, extra };
        var restored = try octoii.Thread.init(t.allocator, opts);
        defer restored.deinit();
        var out = try flushScript(&restored, store, a, try recover(&restored, store, a));
        if (!changed) {
            const retry = out[out.len - 1].effect.tool.ticket;
            try t.expectEqual(2, retry.attempt);
            out = try flushScript(&restored, store, a, try restored.step(childReply(retry, 9)));
        }
        const next = out[out.len - 1].effect.model;
        try t.expectEqualStrings(if (changed) "interrupted" else "[9,1]", next.items[2].tool_result.content[0].text.text);
        try t.expect(std.mem.find(u8, next.instructions, "extra") != null);
    }
}

const tiny_png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

test "inline image blocks and data URLs share a content reference and preserve order" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(92, 2), .model = try octoii.ModelRef.parse("demo/one"), .code_mode = true });
    defer th.deinit();
    const req = (try th.step(start_input))[4].effect.model;
    var out = try sendCalls(&th, req.ticket, &.{try scriptBlock(arena.allocator(), "const png='" ++ tiny_png ++ "'; text('first');image('data:image/png;base64,'+png);text('second');image({type:'image',mimeType:'image/png',data:png});console.log('end')")});
    const next = out[out.len - 1].effect.model;
    const result = next.items[2].tool_result;
    try t.expectEqual(.completed, result.status);
    try t.expectEqual(5, result.content.len);
    try t.expectEqualStrings("first", result.content[0].text.text);
    try t.expectEqual(1, result.content[1].image.width);
    try t.expectEqualStrings("second", result.content[2].text.text);
    try t.expectEqualStrings(result.content[1].image.blob, result.content[3].image.blob);
    try t.expectEqualStrings("<console_output>\nend\n</console_output>", result.content[4].text.text);
    var total: usize = 0;
    for (out) |o| if (o == .event and o.event == .committed) {
        for (o.event.committed.attachments) |file| {
            try t.expectEqual(.image, file.kind);
            try t.expectEqual(68, file.bytes.len);
            try t.expectEqualStrings(result.content[1].image.blob, &std.fmt.bytesToHex(file.digest, .lower));
            total += 1;
        }
    };
    try t.expectEqual(1, total);
    out = try sendCalls(&th, next.ticket, &.{try scriptBlock(arena.allocator(), "store('bad',1); text('before');image('data:image/jpeg;base64," ++ tiny_png ++ "')")});
    const bad = out[out.len - 1].effect.model.items[4].tool_result;
    try t.expectEqual(.failed, bad.status);
    try t.expectEqualStrings("before", bad.content[0].text.text);
    try t.expectEqualStrings("{}", th.code_store);
}

test "disk publishes full text and images before state and retires the superseded store after verification" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const id = octoii.ThreadId.init(93, 1);
    var disk = try octoii.DiskStore.open(t.io, tmp.dir, id);
    defer disk.deinit();
    const store = octoii.Store.init(&disk);
    const opts: octoii.ThreadOptions = .{ .id = id, .model = try octoii.ModelRef.parse("demo/one"), .durable = true, .code_mode = true, .output_directory = try disk.outputDirectory(a) };
    var th = try octoii.Thread.init(t.allocator, opts);
    defer th.deinit();
    const req = (try flushScript(&th, store, a, try th.step(start_input)))[4].effect.model;
    const before = try flushScript(&th, store, a, try sendCalls(&th, req.ticket, &.{try scriptBlock(a, "store('a',1);return 1")}));
    const next = before[before.len - 1].effect.model;
    var hash: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(th.code_store, &hash, .{});
    const filename = std.fmt.bytesToHex(hash, .lower);
    const begin = try sendCalls(&th, next.ticket, &.{try scriptBlock(a, "store('a',2); image('data:image/png;base64," ++ tiny_png ++ "'); text('head'+'x'.repeat(80000)+'tail')")});
    const parent = try th.step(.{ .committed = try store.commit(a, begin[0].effect.commit) });
    const c = parent[parent.len - 1].effect.commit;
    try t.expectEqual(2, c.attachments.len);
    disk.interrupt = .after_rename;
    try t.expectError(error.OutcomeUnknown, store.commit(a, c));
    try t.expectEqualStrings("{\"a\":1}", th.code_store);
    _ = try disk.dir.statFile(t.io, &filename, .{});
    const query = (try th.step(.{ .commit_failed = .{ .ticket = c.ticket, .kind = .unknown } }))[0].effect.load;
    const done = try th.step(.{ .loaded = try store.load(a, query) });
    try t.expectEqualStrings("{\"a\":2}", th.code_store);
    try t.expectError(error.FileNotFound, disk.dir.statFile(t.io, &filename, .{}));
    const result = done[done.len - 1].effect.model.items[4].tool_result;
    const path = result.details.?.object.get("fullOutputPath").?.string;
    const bytes = try std.Io.Dir.cwd().readFileAlloc(t.io, path, a, .limited(100000));
    try t.expectEqual(80008, bytes.len);
    try t.expectEqualStrings("head", bytes[0..4]);
    try t.expectEqualStrings("tail", bytes[bytes.len - 4 ..]);
    try t.expectEqual(68, (try disk.readAttachment(a, .image, result.content[0].image.blob)).len);
    try t.expect(std.mem.startsWith(u8, result.content[1].text.text, "head"));
    try t.expect(std.mem.find(u8, result.content[2].text.text, path) != null);
    try t.expect(std.mem.endsWith(u8, result.content[3].text.text, "tail"));
    try t.expect(std.mem.find(u8, c.history, bytes) == null);
}

test "long multiline script output keeps the last line and the host receives the complete bytes" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(97, 1), .model = try octoii.ModelRef.parse("demo/one"), .code_mode = true });
    defer th.deinit();
    const req = (try th.step(start_input))[4].effect.model;
    const out = try sendCalls(&th, req.ticket, &.{try scriptBlock(arena.allocator(),
        \\text("start"); text("中\n".repeat(3000)); console.log("end");
    )});
    const result = out[out.len - 1].effect.model.items[2].tool_result;
    try t.expectEqual(.completed, result.status);
    var lines: usize = 0;
    for (result.content) |part| {
        try t.expect(std.unicode.utf8ValidateSlice(part.text.text));
        lines += std.mem.countScalar(u8, part.text.text, '\n');
    }
    try t.expect(lines < 2000);
    try t.expectEqualStrings("start", result.content[0].text.text);
    try t.expectEqualStrings("<console_output>\nend\n</console_output>", result.content[result.content.len - 1].text.text);
    var found = false;
    for (out) |o| if (o == .event and o.event == .committed) {
        for (o.event.committed.attachments) |file| {
            try t.expectEqual(3000, std.mem.count(u8, file.bytes, "中"));
            try t.expect(file.path == null);
            found = true;
        }
    };
    try t.expect(found);
}

test "parallel reads checkpoint completed siblings with steering and retry only unfinished work" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fixture: FixtureStore = .{ .owner = a };
    const store = octoii.Store.init(&fixture);
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("mem"), .cwd = "/project" };
    try env.fs.write.?(env.fs.context, t.io, "/project/file", "hello");
    const opts: octoii.ThreadOptions = .{ .id = octoii.ThreadId.init(100, 1), .model = try octoii.ModelRef.parse("demo/one"), .env = env, .durable = true };
    var first: octoii.Ticket = undefined;
    var second: octoii.Ticket = undefined;
    {
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const req = (try publish(&th, store, a, try driveDiscovery(&th, try th.step(start_input))))[4].effect.model;
        const out = try sendCalls(&th, req.ticket, &.{
            try callBlock(a, "read",
                \\{"path":"file"}
            ),
            try callBlock(a, "glob",
                \\{"pattern":"*"}
            ),
        });
        first = out[out.len - 3].effect.tool.ticket;
        const b = out[out.len - 1].effect.tool;
        second = b.ticket;
        const reply = octoii.Input{ .tool_result = try octoii.executeTool(env, t.io, a, b, 4) };
        try t.expectEqual(second, (try th.step(reply))[0].event.tool_end.ticket);
        try t.expectEqual(0, (try th.step(reply)).len);
        try t.expectEqual(1, fixture.position.?.revision);
        const checkpoint = (try th.step(.{ .prompt = .{ .timestamp = 5, .content = &.{.{ .text = .{ .text = "next" } }} } }))[0].effect.commit;
        _ = try store.commit(a, checkpoint);
        const state = try octoii.decodeState(a, checkpoint.state);
        const slots = state.execution.?.reads.?.slots;
        try t.expectEqual(first, slots[0].open.ticket);
        try t.expectEqual(second.id, slots[1].done.call_id);
        // Simulate a lost confirmation and process death.
    }
    var restored = try octoii.Thread.init(t.allocator, opts);
    defer restored.deinit();
    const replay = try publish(&restored, store, a, try recover(&restored, store, a));
    var count: usize = 0;
    for (replay) |item| if (item == .effect) {
        count += 1;
        try t.expectEqual(try first.retry(), item.effect.tool.ticket);
    };
    try t.expectEqual(1, count);
    const call = replay[replay.len - 1].effect.tool;
    try t.expectEqual(0, (try restored.step(childReply(first, 1))).len);
    const read = try octoii.executeTool(env, t.io, a, call, 10);
    const next = try publish(&restored, store, a, try driveDiscovery(&restored, try restored.step(.{ .tool_result = read })));
    const items = next[next.len - 1].effect.model.items;
    try t.expectEqual(5, items.len);
    try t.expectEqual(first.id, items[2].tool_result.call_id);
    try t.expectEqual(second.id, items[3].tool_result.call_id);
    try t.expectEqualStrings("next", items[4].user.content[0].text.text);
}

test "top-level parallel window refills, rejects late work and publishes in declaration order" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("mem"), .cwd = "/project" };
    var fixture: FixtureStore = .{ .owner = a };
    const store = octoii.Store.init(&fixture);
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(100, 2), .model = try octoii.ModelRef.parse("demo/one"), .env = env, .durable = true });
    defer th.deinit();
    const req = (try publish(&th, store, a, try driveDiscovery(&th, try th.step(start_input))))[4].effect.model;
    const block = try callBlock(a, "grep",
        \\{"pattern":"example"}
    );
    const calls: [32]octoii.AssistantContent = @splat(block);
    var out = try sendCalls(&th, req.ticket, &calls);
    var tickets: [32]octoii.Ticket = undefined;
    var issued: usize = 0;
    for (0..32) |n| {
        for (out) |item| if (item == .effect) {
            tickets[issued] = item.effect.tool.ticket;
            issued += 1;
        };
        try t.expectEqual(@min(8 + n, 32), issued);
        const ticket = tickets[if (n < 25) 7 + n else 31 - n];
        try t.expectEqual(1, (try th.step(.{ .tool_progress = .{ .ticket = ticket, .output = "working" } })).len);
        out = try th.step(childReply(ticket, 5));
    }
    const next = try publish(&th, store, a, out);
    const model = next[next.len - 1].effect.model;
    for (model.items[2..], tickets) |item, ticket| try t.expectEqual(ticket.id, item.tool_result.call_id);
    try t.expectEqual(0, (try th.step(childReply(tickets[0], 3))).len);
    _ = try publish(&th, store, a, try sendCalls(&th, model.ticket, &.{.{ .text = .{ .text = "done" } }}));
    try t.expectEqual(3, fixture.position.?.revision);
}

test "native reads overlap, deliver a later completion first and join on cancellation" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const Io = std.Io;
    const Host = struct {
        fs: octoii.MemoryFS = .{ .gpa = t.allocator },
        started: Io.Event = .unset,
        both: Io.Event = .unset,
        release: Io.Event = .unset,
        cancel: bool,
        second: octoii.CallId = undefined,
        ends: usize = 0,

        fn open(ctx: *anyopaque, io: Io, a: std.mem.Allocator, path: []const u8) !octoii.FileReader {
            const fs: *octoii.MemoryFS = @ptrCast(@alignCast(ctx));
            const self: *@This() = @fieldParentPtr("fs", fs);
            const timeout: Io.Timeout = .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(5) } };
            if (std.mem.eql(u8, path, "/project/a")) {
                self.started.set(io);
                try self.release.waitTimeout(io, timeout);
            } else if (std.mem.eql(u8, path, "/project/b")) {
                try self.started.waitTimeout(io, timeout);
                self.both.set(io);
                if (self.cancel) try self.release.waitTimeout(io, timeout);
            }
            return fs.interface("mem").openFile(io, a, path);
        }

        fn observe(ctx: *anyopaque, ev: octoii.Event) !void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            if (ev != .tool_end) return;
            if (self.cancel) {
                try t.expectEqual(.cancelled, ev.tool_end.status);
            } else if (self.ends == 0) {
                try t.expectEqual(self.second, ev.tool_end.ticket.id);
                self.release.set(t.io);
            }
            self.ends += 1;
        }

        fn answer(_: *anyopaque, _: std.mem.Allocator, req: octoii.ModelRequest, _: ?octoii.TextObserver) !octoii.ModelResponse {
            try t.expectEqualStrings("A", req.items[2].tool_result.content[0].text.text);
            try t.expectEqualStrings("B", req.items[3].tool_result.content[0].text.text);
            return .{ .content = &.{.{ .text = .{ .text = "done" } }} };
        }

        fn wait(ctx: *anyopaque, _: *const Io.Event) !?octoii.native_driver.Control {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            try self.both.waitTimeout(t.io, .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(4) } });
            return .cancel;
        }
        fn notice(_: *anyopaque, _: []const u8) !void {}
    };
    for ([_]bool{ false, true }) |cancel| {
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        var host: Host = .{ .cancel = cancel };
        defer host.fs.deinit();
        var fs = host.fs.interface("mem");
        fs.open_file = Host.open;
        try fs.write.?(fs.context, t.io, "/project/a", "A");
        try fs.write.?(fs.context, t.io, "/project/b", "B");
        var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(100, 3), .model = try octoii.ModelRef.parse("demo/one"), .env = .{ .fs = fs, .cwd = "/project" }, .durable = true });
        defer th.deinit();
        var fixture: FixtureStore = .{ .owner = a };
        const store = octoii.Store.init(&fixture);
        const req = (try publish(&th, store, a, try driveDiscovery(&th, try th.step(start_input))))[4].effect.model;
        const out = try sendCalls(&th, req.ticket, &.{
            try callBlock(a, "read",
                \\{"path":"a"}
            ),
            try callBlock(a, "read",
                \\{"path":"b"}
            ),
        });
        host.second = out[out.len - 1].effect.tool.ticket.id;
        var driver: octoii.NativeDriver = .{
            .gpa = t.allocator,
            .io = t.io,
            .store = store,
            .observer = .{ .context = &host, .event = Host.observe },
            .model = .{ .id = "demo", .context = &host, .generate_fn = Host.answer },
            .controls = if (cancel) .{ .context = &host, .wait = Host.wait, .notice = Host.notice } else null,
        };
        if (cancel) {
            try t.expectError(error.TurnCancelled, driver.drive(&th, out, null));
        } else {
            try driver.drive(&th, out, null);
            try t.expectEqual(3, fixture.position.?.revision);
        }
        try t.expect(host.both.isSet());
        try t.expectEqual(2, host.ends);
        try t.expectEqual(.idle, th.status());
    }
}

test "parallel hooks restore both phases and cancellation revokes unstarted calls" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("mem"), .cwd = "/project" };
    var fixture: FixtureStore = .{ .owner = a };
    const store = octoii.Store.init(&fixture);
    const opts: octoii.ThreadOptions = .{ .id = octoii.ThreadId.init(100, 4), .env = env, .model = try octoii.ModelRef.parse("demo/one"), .durable = true, .hooks = .{ .before_tool_call = true, .after_tool_call = true } };
    var first: octoii.Ticket = undefined;
    var second: octoii.Ticket = undefined;
    {
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const req = (try publish(&th, store, a, try driveDiscovery(&th, try th.step(start_input))))[4].effect.model;
        const glob = try callBlock(a, "glob",
            \\{"pattern":"*"}
        );
        const start = try sendCalls(&th, req.ticket, &.{ glob, glob });
        try t.expect(start.len == 1 and start[0].effect == .commit);
        const hooks = try publish(&th, store, a, start);
        first = hooks[hooks.len - 2].effect.hook.call.ticket;
        second = hooks[hooks.len - 1].effect.hook.call.ticket;
        const out = try publish(&th, store, a, try th.step(.{ .hook_resolved = .{ .ticket = second, .timestamp = 3, .action = .{ .proceed = null } } }));
        try t.expectEqual(second, out[out.len - 1].effect.tool.ticket);
        const post = try publish(&th, store, a, try th.step(childReply(second, 123)));
        try t.expectEqualStrings("123", try std.json.Stringify.valueAlloc(a, post[post.len - 1].effect.hook.structured_output.?, .{}));
    }
    var th = try octoii.Thread.init(t.allocator, opts);
    defer th.deinit();
    const pending = try publish(&th, store, a, try recover(&th, store, a));
    try t.expectEqual(first, pending[pending.len - 2].effect.hook.call.ticket);
    try t.expectEqual(second, pending[pending.len - 1].effect.hook.call.ticket);
    try t.expectEqualStrings("123", try std.json.Stringify.valueAlloc(a, pending[pending.len - 1].effect.hook.structured_output.?, .{}));
    try t.expectEqual(0, (try th.step(childReply(second, 987))).len);
    const patch: octoii.Input = .{ .transformed = .{ .ticket = second, .timestamp = 12, .patch = .{ .output = &.{.{ .text = .{ .text = "patched" } }} } } };
    const updated = try publish(&th, store, a, try th.step(patch));
    for (updated) |item| try t.expect(item == .event);
    try t.expectEqual(.waiting, th.status());
    const cancelled = try publish(&th, store, a, try th.step(.{ .cancel = .{ .turn = th.currentTurn().?, .timestamp = 13 } }));
    var revoked: usize = 0;
    for (cancelled) |item| if (item == .effect) {
        try t.expectEqual(first, item.effect.cancel);
        revoked += 1;
    };
    try t.expectEqual(1, revoked);
    try t.expectEqual(.cancelled, th.context.items[2].tool_result.status);
    try t.expectEqualStrings("patched", th.context.items[3].tool_result.content[0].text.text);
    try t.expectEqual(0, (try th.step(patch)).len);
}

test "restart after cancellation closes active and queued safe reads without redispatch" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    var fixture: FixtureStore = .{ .owner = a };
    const store = octoii.Store.init(&fixture);
    const opts: octoii.ThreadOptions = .{ .id = octoii.ThreadId.init(100, 5), .env = .{ .fs = fs.interface("mem"), .cwd = "/project" }, .model = try octoii.ModelRef.parse("demo/one"), .durable = true };
    {
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const req = (try publish(&th, store, a, try driveDiscovery(&th, try th.step(start_input))))[4].effect.model;
        const calls: [12]octoii.AssistantContent = @splat(try callBlock(a, "read",
            \\{"path":"file"}
        ));
        const out = try sendCalls(&th, req.ticket, &calls);
        const stale = out[out.len - 1].effect.tool.ticket;
        const cancel: octoii.Input = .{ .cancel = .{ .turn = th.currentTurn().?, .timestamp = 3 } };
        const intent = try th.step(cancel);
        try t.expect(intent.len == 1 and intent[0].effect == .commit);
        const stops = try publish(&th, store, a, intent);
        try t.expectEqual(9, stops.len);
        for (stops[1..]) |item| try t.expect(item.effect == .cancel);
        try t.expectEqual(0, (try th.step(cancel)).len);
        try t.expectEqual(0, (try th.step(.{ .tool_progress = .{ .ticket = stale, .output = "late" } })).len);
    }
    var th = try octoii.Thread.init(t.allocator, opts);
    defer th.deinit();
    const final = try publish(&th, store, a, try recover(&th, store, a));
    for (final) |item| try t.expect(item == .event);
    try t.expectEqual(.cancelled, final[final.len - 1].event.turn_end.status);
    try t.expectEqual(14, th.context.items.len);
    for (th.context.items[2..]) |item| try t.expectEqual(.cancelled, item.tool_result.status);
}

const ChunkSource = struct {
    bytes: []const u8,
    reads: usize = 0,

    pub fn streamAttachment(self: *ChunkSource, _: octoii.AttachmentImport, stream: *octoii.AttachmentStream) !void {
        self.reads += 1;
        var rest = self.bytes;
        while (rest.len > 0) {
            const n = @min(7, rest.len);
            try stream.writeAll(rest[0..n]);
            rest = rest[n..];
        }
    }
};

test "portable attachment import checks size, digest and destination errors" {
    const t = std.testing;
    const data = "portable attachment across host boundaries";
    var source = ChunkSource{ .bytes = data };
    var item = octoii.AttachmentImport{ .kind = .output, .size = data.len, .digest = octoii.Attachment.init(.output, data).digest };
    var buf: [128]u8 = undefined;
    var out = std.Io.Writer.fixed(&buf);
    try item.copyTo(&source, &out);
    try t.expectEqualStrings(data, out.buffered());
    out = .fixed(buf[0..3]);
    try t.expectError(error.WriteFailed, item.copyTo(&source, &out));
    out = .fixed(&buf);
    item.size = data.len - 1;
    try t.expectError(error.AttachmentTooLarge, item.copyTo(&source, &out));
    item.size = data.len + 1;
    try t.expectError(error.Corrupt, item.copyTo(&source, &out));
    item.size = null;
    item.digest[0] ^= 1;
    try t.expectError(error.Corrupt, item.copyTo(&source, &out));
    item.size = 16 * 1024 * 1024 + 1;
    try t.expectError(error.AttachmentTooLarge, item.copyTo(&source, &out));
    try t.expectEqual(5, source.reads);
}

test "a foreign host imports a shell log into native storage and streams it back" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    const id = octoii.ThreadId.init(200, 1);
    var disk = try octoii.DiskStore.create(t.io, tmp.dir, id);
    defer disk.deinit();
    const bytes = try t.allocator.alloc(u8, 99_999);
    defer t.allocator.free(bytes);
    @memset(bytes, 's');
    var source = ChunkSource{ .bytes = bytes };
    const item = octoii.AttachmentImport{ .kind = .shell, .shell_id = @splat(11), .digest = octoii.Attachment.init(.output, bytes).digest, .size = bytes.len };
    const c = octoii.Commit{ .imports = &.{item}, .id = id, .ticket = .{ .id = @fromBackingInt(1) }, .expected = null, .position = .{ .revision = 1 }, .history = "", .state = "" };
    bytes[42] = '!';
    try t.expectError(error.Corrupt, disk.copyImports(&source, c));
    var copy = std.Io.Writer.Allocating.init(t.allocator);
    defer copy.deinit();
    try t.expectError(error.FileNotFound, item.copyTo(&disk, &copy.writer));
    bytes[42] = 's';
    try disk.copyImports(&source, c);
    try disk.copyImports(&source, c);
    try t.expectEqual(2, source.reads);
    try item.copyTo(&disk, &copy.writer);
    try t.expectEqualSlices(u8, bytes, copy.written());
}

test "restart retires a new execution log when the script was never published" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const opts = octoii.ThreadOptions{ .id = octoii.ThreadId.init(203, 1), .model = try octoii.ModelRef.parse("demo/one"), .durable = true, .code_mode = true };
    var filename: []const u8 = undefined;
    {
        var disk = try octoii.DiskStore.create(t.io, tmp.dir, opts.id);
        defer disk.deinit();
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const req = (try flushScript(&th, octoii.Store.init(&disk), a, try th.step(start_input)))[4].effect.model;
        const start = try sendCalls(&th, req.ticket, &.{try scriptBlock(a, "store('draft', 1)")});
        const c = start[0].effect.commit;
        const log = c.execution_log orelse return error.MissingLog;
        filename = try std.fmt.allocPrint(a, "executions/{d}.jsonl", .{@backingInt(log.parent)});
        try disk.dir.createDir(t.io, "executions", .fromMode(0o700));
        const unrelated = try a.dupe(u8, log.bytes);
        unrelated[0] = '!';
        try disk.dir.writeFile(t.io, .{ .sub_path = filename, .data = unrelated });
        try t.expectError(error.Conflict, disk.commit(a, c));
        try t.expectEqualStrings(unrelated, try disk.dir.readFileAlloc(t.io, filename, a, .limited(unrelated.len + 1)));
        try disk.dir.deleteFile(t.io, filename);
        disk.interrupt = .after_history;
        try t.expectError(error.OutcomeUnknown, disk.commit(a, c));
        _ = try disk.dir.statFile(t.io, filename, .{});
    }
    var disk = try octoii.DiskStore.open(t.io, tmp.dir, opts.id);
    defer disk.deinit();
    var th = try octoii.Thread.init(t.allocator, opts);
    defer th.deinit();
    const retry = try recover(&th, octoii.Store.init(&disk), a);
    try t.expect(retry[0].effect == .commit);
    try t.expectError(error.FileNotFound, disk.dir.statFile(t.io, filename, .{}));
    try t.expectEqualStrings("{}", th.code_store);
}

test "native hooks repair arguments and transform or withhold a recovered read" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const Host = struct {
        fail: bool,
        nested: bool,
        parent: ?octoii.CallId = null,
        child: ?octoii.Ticket = null,
        before_count: usize = 0,
        after_count: usize = 0,
        fn before(ctx: *anyopaque, _: std.Io, a: std.mem.Allocator, h: octoii.Hook) !octoii.HookAction {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            if (h.phase != .before or h.result != null) return error.WrongHook;
            if (std.mem.eql(u8, h.call.name, "execute")) {
                if (!self.nested or h.parent != null or self.parent != null) return error.WrongParent;
                self.parent = h.call.ticket.id;
                return .{ .proceed = null };
            }
            if (h.parent != self.parent or self.nested != (h.parent != null)) return error.WrongParent;
            self.child = h.call.ticket;
            self.before_count += 1;
            return .{ .proceed = try std.json.parseFromSliceLeaky(std.json.Value, a,
                \\{"path":"actual"}
            , .{}) };
        }
        fn after(ctx: *anyopaque, _: std.Io, a: std.mem.Allocator, h: octoii.Hook) !octoii.ToolResultPatch {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            if (h.phase != .after or h.result == null) return error.WrongHook;
            if (std.mem.eql(u8, h.call.name, "execute")) {
                if (self.parent != h.call.ticket.id or h.parent != null) return error.WrongParent;
                return .{};
            }
            if (h.parent != self.parent or h.structured_output == null or !std.meta.eql(self.child.?, h.call.ticket)) return error.WrongHook;
            if (!std.mem.eql(u8, h.call.arguments.object.get("path").?.string, "actual")) return error.WrongArguments;
            self.after_count += 1;
            if (!std.mem.eql(u8, h.result.?.content[0].text.text, "original")) return error.WrongContent;
            if (self.fail) return error.TransformFailed;
            return .{
                .output = &.{.{ .text = .{ .text = "model-view" } }},
                .structured_output = try std.json.parseFromSliceLeaky(std.json.Value, a,
                    \\{"text":"script-view"}
                , .{}),
            };
        }
        fn answer(ctx: *anyopaque, _: std.mem.Allocator, req: octoii.ModelRequest, _: ?octoii.TextObserver) !octoii.ModelResponse {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            const result = req.items[2].tool_result;
            try t.expectEqual(.completed, result.status);
            if (self.nested) {
                try t.expectEqualStrings(if (self.fail) "hook_failed" else "script-view", result.content[0].text.text);
            } else if (self.fail) {
                try t.expectEqual(0, result.content.len);
                try t.expectEqualStrings("hook_failed", result.diagnostics[0].code.?);
            } else try t.expectEqualStrings("model-view", result.content[0].text.text);
            return .{ .content = &.{.{ .text = .{ .text = "done" } }} };
        }
    };
    for ([_]bool{ false, true }) |nested| for ([_]bool{ false, true }) |fail| {
        var owner = std.heap.ArenaAllocator.init(t.allocator);
        defer owner.deinit();
        const a = owner.allocator();
        var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
        defer fs.deinit();
        const env = octoii.ExecutionEnv{ .fs = fs.interface("test"), .cwd = "/" };
        try env.fs.write.?(env.fs.context, t.io, "/actual", "original");
        var fixture: FixtureStore = .{ .owner = a };
        var host: Host = .{ .fail = fail, .nested = nested };
        var driver: octoii.NativeDriver = .{ .io = t.io, .gpa = t.allocator, .store = octoii.Store.init(&fixture), .model = .{ .id = "demo", .context = &host, .generate_fn = Host.answer } };
        const options = octoii.ThreadOptions{ .id = octoii.ThreadId.init(1, 41), .model = try octoii.ModelRef.parse("demo/test"), .code_mode = nested, .env = env, .durable = true, .hooks = .{ .before_tool_call = true, .after_tool_call = true } };
        {
            var th = try octoii.Thread.init(t.allocator, options);
            defer th.deinit();
            const req = (try publish(&th, driver.store, a, try driveDiscovery(&th, try th.step(start_input))))[4].effect.model;
            const call = if (nested) try scriptBlock(a,
                \\try {return (await tools.read({})).text} catch(e) {return e.code}
            ) else try callBlock(a, "read", "{}");
            const out = try sendCalls(&th, req.ticket, &.{call});
            try t.expectError(error.MissingHookHandler, driver.drive(&th, out, null));
            try t.expectEqual(.waiting, th.status());
        }
        var fresh = try octoii.Thread.init(t.allocator, options);
        defer fresh.deinit();
        driver.hooks = .{ .context = &host, .before = Host.before, .after = Host.after };
        try driver.drive(&fresh, try fresh.restore(3), null);
        try t.expectEqual(.idle, fresh.status());
        try t.expectEqual(1, host.before_count);
        try t.expectEqual(1, host.after_count);
    };
}

test "environment replacement validates before swapping and publishes only the next declaration" {
    const t = std.testing;
    var owner = std.heap.ArenaAllocator.init(t.allocator);
    defer owner.deinit();
    const a = owner.allocator();
    var fixture: FixtureStore = .{ .owner = a };
    var driver: octoii.NativeDriver = .{ .io = t.io, .gpa = t.allocator, .store = octoii.Store.init(&fixture) };
    var left: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer left.deinit();
    var right: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer right.deinit();
    const original: octoii.ExecutionEnv = .{ .fs = left.interface("left"), .cwd = "/left" };
    var next: octoii.ExecutionEnv = .{ .fs = right.interface("right"), .cwd = "/right" };
    try original.fs.write.?(original.fs.context, t.io, "/left/AGENTS.md", "Left guidance");
    try next.fs.write.?(next.fs.context, t.io, "/right/AGENTS.md", "Right guidance");
    next.fs.write = null;
    const options = octoii.ThreadOptions{ .id = octoii.ThreadId.init(1, 37), .model = try octoii.ModelRef.parse("demo/test"), .env = original, .durable = true, .code_mode = true, .disabled_tools = &.{"grep"} };
    var th = try octoii.Thread.init(t.allocator, options);
    defer th.deinit();
    const initial = try th.step(start_input);
    try t.expectEqual(.running, th.status());
    try t.expectError(error.Busy, th.replaceEnv(next));
    const first = (try publish(&th, driver.store, a, try driveDiscovery(&th, initial)))[4].effect.model;
    try t.expect(std.mem.find(u8, first.instructions, "Left guidance") != null);
    try t.expectError(error.Busy, th.replaceEnv(next));
    _ = try publish(&th, driver.store, a, try sendCalls(&th, first.ticket, &.{.{ .text = .{ .text = "ok" } }}));
    const pos = th.position;
    var missing = next;
    missing.cwd = "/missing";
    try t.expectError(error.FileNotFound, driver.replaceEnv(&th, missing));
    try t.expectEqualStrings("/left", th.env.?.cwd);
    const old = (try th.replaceEnv(next))[0].effect.discover;
    const binding = try a.dupe(u8, old.binding);
    try t.expectError(error.Busy, th.step(start_input));
    th.cancelEnvChange(old.ticket);
    const current = (try th.replaceEnv(next))[0].effect.discover;
    const late = try th.step(.{ .discovered = .{ .ticket = old.ticket, .binding = binding, .timestamp = 5, .result = .failed } });
    try t.expectEqual(0, late.len);
    try t.expectError(error.DiscoveryFailed, th.step(.{ .discovered = .{ .ticket = current.ticket, .binding = current.binding, .timestamp = 5, .result = .failed } }));
    try t.expectEqualStrings("/left", th.env.?.cwd);
    try driver.replaceEnv(&th, next);
    try t.expectEqual(pos, th.position);
    try t.expectEqual(0, th.config.revision);
    try t.expect(th.catalog.find("write") == null and th.catalog.find("grep") == null);
    try t.expect(std.mem.find(u8, th.catalog.directory, "\"write\"") == null);
    const start = try publish(&th, driver.store, a, try th.step(start_input));
    const second = start[start.len - 1].effect.model;
    try t.expect(std.mem.find(u8, second.instructions, "Right guidance") != null);
    try t.expect(std.mem.find(u8, second.instructions, "Left guidance") == null);
    const delta = th.history()[th.history().len - 1].data.message.system;
    try t.expectEqual(2, delta.tools_removed.len);
    try t.expectEqual(0, delta.tools_added.len);
    _ = try publish(&th, driver.store, a, try sendCalls(&th, second.ticket, &.{.{ .text = .{ .text = "ok" } }}));
    try driver.replaceEnv(&th, null);
    const third = (try publish(&th, driver.store, a, try th.step(start_input)))[4].effect.model;
    try t.expectEqual(1, third.tools.len);
    try t.expectEqualStrings("execute", third.tools[0].name);
    try t.expect(std.mem.find(u8, third.instructions, "Right guidance") == null);
    _ = try publish(&th, driver.store, a, try sendCalls(&th, third.ticket, &.{.{ .text = .{ .text = "ok" } }}));
    for (th.history()) |row| if (row.data == .message) {
        _ = try row.data.message.encode(a);
    };
    var restored = try octoii.Thread.init(t.allocator, options);
    defer restored.deinit();
    _ = try recover(&restored, driver.store, a);
    _ = try publish(&restored, driver.store, a, try driveDiscovery(&restored, try restored.step(start_input)));
    try t.expectEqual(4, restored.history()[restored.history().len - 1].data.message.system.tools_added.len);
}

test "blocked shell progress does not delay capture or affect the exit status" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const Slow = struct {
        seen: bool = false,
        stalled: bool = false,
        released: std.Io.Event = .unset,
        fn emit(ctx: *anyopaque, _: []const u8) void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            self.seen = true;
            self.released.waitTimeout(t.io, .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(4) } }) catch |err| {
                if (err != error.Canceled) self.stalled = true;
            };
        }
    };
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const dir = try tmp.dir.realPathFileAlloc(t.io, ".", a);
    var base = std.process.Environ.Map.init(a);
    var host = try octoii.NativeShell.init(t.io, &base, tmp.dir, "local", "/bin/sh");
    var slow: Slow = .{};
    const result = try host.interface().exec(t.io, a, .{ .shell = "printf 'start\\n'; /bin/sleep 0.1; /usr/bin/yes abc | /usr/bin/head -n 60000; printf 'tail\\n'; exit 7" }, .{ .cwd = dir, .timeout_ms = 2500, .max_output_lines = 1 }, .{ .context = &slow, .emit = Slow.emit });
    try t.expect(slow.seen and !slow.stalled);
    try t.expectEqual(.exited, result.termination);
    try t.expectEqual(7, result.exit_code.?);
    try t.expectEqual(240011, result.total_bytes);
    try t.expectEqualStrings("tail\n", result.output);
    const all = try std.Io.Dir.cwd().readFileAlloc(t.io, result.full_output_path.?, a, .limited(300000));
    try t.expectEqual(result.total_bytes, all.len);
    const failed = try host.interface().exec(t.io, a, .{ .shell = "printf 'first\\nlast\\n'" }, .{ .cwd = dir, .max_output_lines = 1, .max_file_bytes = 3 }, null);
    try t.expectEqualStrings("last\n", failed.output);
    try t.expectEqualStrings("OutputFileLimit", failed.output_error.?);
    try t.expect(failed.saved == null and failed.full_output_path == null and failed.exit_code == 0);
}

test "a failed script transcript preserves the preview, images and Store without replay" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    for ([_]bool{ false, true }) |hook| {
        var tmp = t.tmpDir(.{});
        defer tmp.cleanup();
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        const id = octoii.ThreadId.init(95, 1);
        var disk = try octoii.DiskStore.open(t.io, tmp.dir, id);
        defer disk.deinit();
        const store = octoii.Store.init(&disk);
        const opts: octoii.ThreadOptions = .{ .id = id, .model = try octoii.ModelRef.parse("demo/one"), .durable = true, .code_mode = true, .hooks = .{ .after_tool_call = hook }, .output_directory = try disk.outputDirectory(a) };
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const req = (try flushScript(&th, store, a, try th.step(start_input)))[4].effect.model;
        const begin = try sendCalls(&th, req.ticket, &.{try scriptBlock(a, "store('count',(load('count')||0)+1); image('data:image/png;base64," ++ tiny_png ++ "'); text('HEAD'+'x'.repeat(80000)+'TAIL')")});
        const parent = try th.step(.{ .committed = try store.commit(a, begin[0].effect.commit) });
        const original = parent[parent.len - 1].effect.commit;
        try t.expectEqual(2, original.attachments.len);
        try disk.dir.deleteDir(t.io, "outputs");
        try disk.dir.writeFile(t.io, .{ .sub_path = "outputs", .data = "unavailable" });
        try t.expectError(error.OutputUnavailable, store.commit(a, original));
        const retry = (try th.step(.{ .commit_failed = .{ .ticket = original.ticket, .kind = .output_unavailable } }))[0].effect.commit;
        try t.expectEqual(try original.ticket.retry(), retry.ticket);
        try t.expectEqual(1, retry.attachments.len);
        try t.expectEqual(.image, retry.attachments[0].kind);
        try t.expectEqual(0, (try th.step(.{ .committed = original.receipt() })).len);
        disk.interrupt = .after_rename;
        try t.expectError(error.OutcomeUnknown, store.commit(a, retry));
        const verify = (try th.step(.{ .commit_failed = .{ .ticket = retry.ticket, .kind = .unknown } }))[0].effect.load;
        var done = try th.step(.{ .loaded = try store.load(a, verify) });
        if (hook) {
            const h = done[done.len - 1].effect.hook;
            try t.expect(!h.result.?.details.?.object.contains("blob"));
            done = try flushScript(&th, store, a, try th.step(.{ .transformed = .{ .timestamp = 42, .ticket = h.call.ticket, .patch = .{} } }));
        }
        const result = done[done.len - 1].effect.model.items[2].tool_result;
        try t.expectEqual(.completed, result.status);
        try t.expectEqualStrings("output_unavailable", result.diagnostics[0].code.?);
        try t.expectEqualStrings("{\"count\":1}", th.code_store);
        try t.expect(!result.details.?.object.contains("fullOutputPath"));
        try t.expect(std.mem.startsWith(u8, result.content[1].text.text, "HEAD"));
        try t.expect(std.mem.find(u8, result.content[2].text.text, "Could not save") != null);
        try t.expect(std.mem.endsWith(u8, result.content[3].text.text, "TAIL"));
        try t.expectEqual(68, (try disk.readAttachment(a, .image, result.content[0].image.blob)).len);
        var fresh = try octoii.Thread.init(t.allocator, opts);
        defer fresh.deinit();
        const replay = try flushScript(&fresh, store, a, try recover(&fresh, store, a));
        try t.expectEqualStrings("output_unavailable", replay[replay.len - 1].effect.model.items[2].tool_result.diagnostics[0].code.?);
    }
}

test "native script hooks pair the parent and child and deliver the patched program value" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const Host = struct {
        parent: ?octoii.Ticket = null,
        child: ?octoii.Ticket = null,
        calls: usize = 0,
        phases: usize = 0,

        fn before(ctx: *anyopaque, _: std.Io, _: std.mem.Allocator, h: octoii.Hook) !octoii.HookAction {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            if (h.parent) |parent| {
                if (self.parent == null or parent != self.parent.?.id) return error.InvalidParent;
                self.child = h.call.ticket;
            } else self.parent = h.call.ticket;
            self.phases += 1;
            return .{ .proceed = null };
        }

        fn call(ctx: *anyopaque, _: std.Io, _: std.mem.Allocator, invocation: octoii.Invocation, _: u64) !octoii.ToolResult {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            try t.expectEqual(self.child.?, invocation.ticket);
            self.calls += 1;
            return childReply(invocation.ticket, 41).tool_result;
        }

        fn after(ctx: *anyopaque, _: std.Io, _: std.mem.Allocator, h: octoii.Hook) !octoii.ToolResultPatch {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            self.phases += 1;
            if (h.parent) |parent| {
                if (parent != self.parent.?.id or !std.meta.eql(h.call.ticket, self.child.?)) return error.InvalidChild;
                return .{ .structured_output = .{ .integer = 42 } };
            }
            if (!std.meta.eql(h.call.ticket, self.parent.?)) return error.InvalidParent;
            if (!std.mem.eql(u8, h.result.?.content[0].text.text, "42")) return error.InvalidValue;
            return .{ .output = &.{.{ .text = .{ .text = "complete" } }} };
        }

        fn answer(_: *anyopaque, _: std.mem.Allocator, req: octoii.ModelRequest, _: ?octoii.TextObserver) !octoii.ModelResponse {
            try t.expectEqualStrings("complete", req.items[2].tool_result.content[0].text.text);
            return .{ .content = &.{.{ .text = .{ .text = "done" } }} };
        }
    };
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fixture: FixtureStore = .{ .owner = a };
    var host: Host = .{};
    var driver: octoii.NativeDriver = .{
        .io = t.io,
        .gpa = t.allocator,
        .store = octoii.Store.init(&fixture),
        .external = .{ .context = &host, .call = Host.call },
        .hooks = .{ .context = &host, .before = Host.before, .after = Host.after },
        .model = .{ .id = "demo", .context = &host, .generate_fn = Host.answer },
    };
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(11, 22), .model = try octoii.ModelRef.parse("demo/test"), .external_tools = &.{api}, .hooks = .{ .before_tool_call = true, .after_tool_call = true } });
    defer th.deinit();
    const req = (try th.step(start_input))[4].effect.model;
    try driver.drive(&th, try sendCalls(&th, req.ticket, &.{try scriptBlock(a,
        \\return await tools["my-api"]["issue.get"]({})
    )}), null);
    try t.expectEqual(1, host.calls);
    try t.expectEqual(4, host.phases);
    try t.expectEqual(.idle, th.status());
}

test "native driver delivers live text on the foreground and never admits a conflicting terminal" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const Host = struct {
        first: std.Io.Event = .unset,
        start: ?octoii.EntryId = null,
        deltas: usize = 0,
        ends: usize = 0,
        conflict: bool,

        fn generate(ctx: *anyopaque, _: std.mem.Allocator, _: octoii.ModelRequest, sink: ?octoii.TextObserver) !octoii.ModelResponse {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            const observer = sink orelse return error.NoObserver;
            var byte = "x".*;
            try observer.text(observer.context, &byte);
            byte[0] = 'y';
            // The first update must arrive while this request is still open.
            try self.first.waitTimeout(t.io, .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(5) } });
            for (0..64) |_| try observer.text(observer.context, "x");
            return .{ .content = if (self.conflict)
                &.{.{ .text = .{ .text = "not the streamed response" } }}
            else
                &.{.{ .text = .{ .text = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx!" } }} };
        }

        fn observe(ctx: *anyopaque, ev: octoii.Event) !void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            switch (ev) {
                .message_start => |v| {
                    try t.expectEqual(null, self.start);
                    self.start = v.id;
                },
                .message_update => |v| {
                    try t.expectEqual(self.start.?, v.id);
                    try t.expectEqualStrings(if (self.deltas < 65) "x" else "!", v.delta.text);
                    self.deltas += 1;
                    self.first.set(t.io);
                },
                .message_end => |v| {
                    self.ends += 1;
                    try t.expectEqual(self.start.?, v.id);
                },
                .tool_start => return error.UnexpectedTool,
                else => {},
            }
        }
    };
    for ([_]bool{ false, true }) |conflict| {
        var host: Host = .{ .conflict = conflict };
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        var store: FixtureStore = .{ .owner = arena.allocator() };
        var driver: octoii.NativeDriver = .{
            .io = t.io,
            .gpa = t.allocator,
            .store = octoii.Store.init(&store),
            .model = .{ .id = "demo", .context = &host, .generate_fn = Host.generate },
            .observer = .{ .context = &host, .event = Host.observe },
        };
        var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(20, 3), .model = try octoii.ModelRef.parse("demo/one"), .durable = true });
        defer th.deinit();
        const start = try th.step(start_input);
        if (conflict) try t.expectError(error.TurnFailed, driver.drive(&th, start, null)) else try driver.drive(&th, start, null);
        try t.expectEqual(@as(usize, if (conflict) 65 else 66), host.deltas);
        try t.expectEqual(@intFromBool(!conflict), host.ends);
        try t.expectEqual(.idle, th.status());
        try t.expectEqual(@as(usize, if (conflict) 1 else 2), th.context.items.len);
    }
}

test "Windows path resolution uses target separators for drive, UNC and home on every host" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    var view = fs.interface("windows");
    view.path_style = .windows;
    const win = try (octoii.ExecutionEnv{ .fs = view, .cwd = "C:\\work", .home = "D:\\home" }).clone(a);
    try t.expectEqualStrings("C:\\work\\a.txt", try win.resolve(a, "a.txt"));
    try t.expectEqualStrings("D:\\home\\file", try win.resolve(a, "~\\file"));
    try t.expectEqualStrings("D:\\home\\file", try win.resolve(a, "~/file"));
    try t.expectEqualStrings("D:\\other", try win.resolve(a, "D:\\other"));
    try t.expectEqualStrings("\\\\host\\share\\other", try win.resolve(a, "\\\\host\\share\\other"));
}

test "native controls revoke a waiting write hook only after configuration publication" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const Host = struct {
        entered: std.Io.Event = .unset,
        blocked: std.Io.Event = .unset,
        cancelled: bool = false,
        sent: bool = false,
        writes: usize = 0,

        fn before(ctx: *anyopaque, io: std.Io, _: std.mem.Allocator, h: octoii.Hook) !octoii.HookAction {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            try t.expectEqualStrings("write", h.call.name);
            self.entered.set(io);
            self.blocked.waitTimeout(io, .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(6) } }) catch |err| {
                self.cancelled = err == error.Canceled;
                return err;
            };
            return .{ .proceed = null };
        }
        fn wait(ctx: *anyopaque, signal: *const std.Io.Event) !?octoii.native_driver.Control {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            if (self.sent) {
                while (!signal.isSet()) try t.io.sleep(.fromMilliseconds(1), .awake);
                return null;
            }
            try self.entered.waitTimeout(t.io, .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(4) } });
            self.sent = true;
            return .{ .configure = .{ .timestamp = 6, .disabled_tools = &.{"write"} } };
        }
        fn notice(_: *anyopaque, _: []const u8) !void {}
        fn observe(ctx: *anyopaque, e: octoii.Event) !void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            if (e == .tool_start) self.writes += 1;
        }
        fn answer(_: *anyopaque, _: std.mem.Allocator, req: octoii.ModelRequest, _: ?octoii.TextObserver) !octoii.ModelResponse {
            try t.expectEqual(1, req.config_revision);
            for (req.tools) |definition| try t.expect(!std.mem.eql(u8, definition.name, "write"));
            try t.expectEqualStrings("unavailable", req.items[2].tool_result.diagnostics[0].code.?);
            return .{ .content = &.{.{ .text = .{ .text = "done" } }} };
        }
    };
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs = octoii.MemoryFS{ .gpa = t.allocator };
    defer fs.deinit();
    var host = Host{};
    var fixture: FixtureStore = .{ .owner = a };
    var driver: octoii.NativeDriver = .{
        .io = t.io,
        .gpa = t.allocator,
        .store = octoii.Store.init(&fixture),
        .model = .{ .id = "demo", .context = &host, .generate_fn = Host.answer },
        .hooks = .{ .context = &host, .before = Host.before },
        .controls = .{ .context = &host, .wait = Host.wait, .notice = Host.notice },
        .observer = .{ .context = &host, .event = Host.observe },
    };
    var th = try octoii.Thread.init(t.allocator, .{ .id = octoii.ThreadId.init(21, 3), .model = try octoii.ModelRef.parse("demo/one"), .durable = true, .env = .{ .fs = fs.interface("memory"), .cwd = "/" }, .hooks = .{ .before_tool_call = true } });
    defer th.deinit();
    const req = (try publish(&th, driver.store, a, try driveDiscovery(&th, try th.step(start_input))))[4].effect.model;
    const write = try callBlock(a, "write",
        \\{"path":"file","content":"never"}
    );
    try driver.drive(&th, try sendCalls(&th, req.ticket, &.{write}), null);
    try t.expect(host.cancelled);
    try t.expectEqual(0, host.writes);
    try t.expectEqual(.idle, th.status());
    try t.expectError(error.FileNotFound, th.env.?.fs.readAll(t.io, a, "/file", 100));
}

test "offline namespaces park only undispatched calls and restore the frozen contract" {
    const t = std.testing;
    const Case = enum { reconnect, transformed, replaced, withdrawn, dispatched, cancel };
    for (std.meta.tags(Case)) |mode| {
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        var fixture: FixtureStore = .{ .owner = a };
        const store = octoii.Store.init(&fixture);
        var opts: octoii.ThreadOptions = .{ .id = octoii.ThreadId.init(92, 4), .model = try octoii.ModelRef.parse("demo/one"), .external_tools = &.{api}, .durable = true, .hooks = .{ .before_tool_call = true } };
        const child = blk: {
            var th = try octoii.Thread.init(t.allocator, opts);
            defer th.deinit();
            try t.expectError(error.InvalidTools, th.replaceBindings(&.{api}, &.{"my-api"}));
            const req = (try flushScript(&th, store, a, try th.step(start_input)))[4].effect.model;
            var out = try flushScript(&th, store, a, try sendCalls(&th, req.ticket, &.{try scriptBlock(a,
                \\try {return await tools["my-api"]["issue.get"]({})} catch(e) {return e.code}
            )}));
            const parent = out[out.len - 1].effect.hook.call.ticket;
            out = try flushScript(&th, store, a, try th.step(.{ .hook_resolved = .{ .ticket = parent, .timestamp = 4, .action = .{ .proceed = null } } }));
            const ticket = out[out.len - 1].effect.hook.call.ticket;
            if (mode == .transformed) {
                try th.replaceBindings(&.{}, &.{"my-api"});
                const changed = try std.json.parseFromSliceLeaky(std.json.Value, a, "{\"id\":42}", .{ .parse_numbers = false });
                out = try flushScript(&th, store, a, try th.step(.{ .hook_resolved = .{ .ticket = ticket, .timestamp = 5, .action = .{ .proceed = changed } } }));
                try t.expectEqual(ticket, out[out.len - 1].event.binding_required.ticket);
            } else if (mode == .dispatched) {
                out = try flushScript(&th, store, a, try th.step(.{ .hook_resolved = .{ .ticket = ticket, .timestamp = 5, .action = .{ .proceed = null } } }));
                try t.expectEqual(ticket, out[out.len - 1].effect.tool.ticket);
            }
            break :blk ticket;
        };
        opts.external_tools = &.{};
        opts.offline_namespaces = &.{"my-api"};
        const rebind: octoii.Input = .{ .resume_binding = .{ .timestamp = 11, .ticket = child } };
        {
            var th = try octoii.Thread.init(t.allocator, opts);
            defer th.deinit();
            const out = try flushScript(&th, store, a, try recover(&th, store, a));
            if (mode == .dispatched) {
                try t.expectEqualStrings("interrupted", out[out.len - 1].effect.model.items[2].tool_result.content[0].text.text);
                continue;
            }
            try t.expectEqual(.waiting, th.status());
            try t.expectEqual(child, out[out.len - 1].event.binding_required.ticket);
            try t.expectEqual(0, (try th.step(rebind)).len);
            try t.expectEqual(0, (try th.step(childReply(child, 9))).len);
        }
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        var out = try flushScript(&th, store, a, try recover(&th, store, a));
        try t.expectEqual(child, th.pendingBinding().?.ticket);
        if (mode == .cancel) {
            _ = try flushScript(&th, store, a, try th.step(.{ .cancel = .{ .turn = th.currentTurn().?, .timestamp = 12 } }));
            try t.expectEqual(.idle, th.status());
            continue;
        }
        var current = api;
        if (mode == .replaced) current.source = "different-host";
        try th.replaceExternalTools(if (mode == .withdrawn) &.{} else &.{current});
        out = try flushScript(&th, store, a, try th.step(rebind));
        try t.expect(th.pendingBinding() == null);
        if (mode == .reconnect) {
            try t.expectEqual(child, out[out.len - 1].effect.hook.call.ticket);
            out = try flushScript(&th, store, a, try th.step(.{ .hook_resolved = .{ .ticket = child, .timestamp = 12, .action = .{ .proceed = null } } }));
        }
        if (mode == .transformed or mode == .reconnect) {
            try t.expectEqual(child, out[out.len - 1].effect.tool.ticket);
            if (mode == .transformed) {
                const args = out[out.len - 1].effect.tool.arguments;
                try t.expectEqualStrings("{\"id\":42}", try std.json.Stringify.valueAlloc(a, args, .{}));
            }
            try t.expectEqual(0, (try th.step(rebind)).len);
            out = try flushScript(&th, store, a, try th.step(childReply(child, 9)));
        }
        try t.expectEqualStrings(if (mode == .reconnect or mode == .transformed) "9" else "unavailable", out[out.len - 1].effect.model.items[2].tool_result.content[0].text.text);
    }
}

test "full model feed admits one control, verifies a lost receipt and joins before returning" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const Io = std.Io;
    const Mode = enum { steer, tail, cancel, detach, immediate };
    const Host = struct {
        mode: Mode,
        fixture: FixtureStore,
        thread: *octoii.Thread,
        driver: *octoii.NativeDriver = undefined,
        full: Io.Event = .unset,
        joined: Io.Event = .unset,
        ticket: ?octoii.Ticket = null,
        queued: bool = false,
        verified: usize = 0,
        accepted: usize = 0,
        updates: usize = 0,
        requests: usize = 0,
        ends: usize = 0,
        notices: usize = 0,

        pub fn commit(self: *@This(), a: std.mem.Allocator, c: octoii.Commit) !octoii.CommitReceipt {
            const receipt = try self.fixture.commit(a, c);
            if (c.position.revision == 2) {
                try t.expect(self.full.isSet() and self.joined.isSet() == (self.mode == .tail));
                return error.OutcomeUnknown;
            }
            return receipt;
        }
        pub fn load(self: *@This(), a: std.mem.Allocator, q: octoii.Load) !octoii.Loaded {
            try t.expect(q.verify != null and self.joined.isSet() == (self.mode == .tail));
            self.verified += 1;
            return self.fixture.load(a, q);
        }
        fn generate(ctx: *anyopaque, _: std.mem.Allocator, req: octoii.ModelRequest, sink: ?octoii.TextObserver) !octoii.ModelResponse {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            self.requests += 1;
            if (self.requests == 2) {
                try t.expectEqualStrings(&@as([64]u8, @splat(120)), req.items[1].assistant.content[0].text.text);
                try t.expectEqualStrings("follow", req.items[2].user.content[0].text.text);
                return .{ .content = &.{.{ .text = .{ .text = "done" } }} };
            }
            defer self.joined.set(t.io);
            const obs = sink.?;
            if (self.mode == .immediate) {
                try obs.text(obs.context, "old");
                return .{ .content = &.{.{ .text = .{ .text = "old" } }} };
            }
            for (0..64) |i| {
                try obs.text(obs.context, "x");
                // One begin plus 31 deltas. The foreground pauses at item
                // 16, so the next put cannot complete until it drains again.
                if (i == 30) self.full.set(t.io);
            }
            return .{ .content = &.{.{ .text = .{ .text = &@as([64]u8, @splat(120)) } }} };
        }
        fn observe(ctx: *anyopaque, ev: octoii.Event) !void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            switch (ev) {
                .step_start => |ticket| if (self.ticket == null) {
                    self.ticket = ticket;
                },
                .message_start => if (self.mode == .immediate) {
                    try self.joined.waitTimeout(t.io, .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(5) } });
                    return error.HostDetached;
                },
                .message_update => |m| {
                    if (!std.meta.eql(m.ticket, self.ticket.?)) return;
                    try t.expectEqualStrings("x", m.delta.text);
                    self.updates += 1;
                    if (self.updates == @as(usize, if (self.mode == .tail) 64 else 1)) {
                        try t.expectError(error.Busy, self.driver.drive(self.thread, &.{}, null));
                        try t.expectError(error.Busy, self.driver.configure(self.thread, .{ .timestamp = 1, .reserve_tokens = 100 }));
                        self.queued = true;
                    }
                },
                .input_accepted => {
                    if (self.accepted == 1) {
                        try t.expectEqual(1, self.verified);
                        try t.expectEqual(if (self.mode == .tail) @as(usize, 64) else 15, self.updates);
                        try t.expectEqual(self.mode == .tail, self.joined.isSet());
                    }
                    self.accepted += 1;
                },
                .turn_end => self.ends += 1,
                else => {},
            }
        }
        fn poll(ctx: *anyopaque) !?octoii.native_driver.Control {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            if (!self.queued) return null;
            self.queued = false;
            try self.full.waitTimeout(t.io, .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(5) } });
            return switch (self.mode) {
                .steer, .tail => .{ .prompt = "follow" },
                .cancel => .cancel,
                .detach, .immediate => error.HostDetached,
            };
        }
        fn wait(_: *anyopaque, _: *const Io.Event) !?octoii.native_driver.Control {
            return null;
        }
        fn notice(ctx: *anyopaque, message: []const u8) !void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            if (std.mem.eql(u8, message, "Guidance accepted.")) self.notices += 1;
        }
    };
    for (std.meta.tags(Mode)) |mode| {
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        const options: octoii.ThreadOptions = .{ .id = .init(47, 1), .model = try octoii.ModelRef.parse("demo/one"), .durable = true };
        var fixture: FixtureStore = .{ .owner = a };
        var stale: octoii.Ticket = undefined;
        {
            var th = try octoii.Thread.init(t.allocator, options);
            defer th.deinit();
            var host: Host = .{ .mode = mode, .fixture = fixture, .thread = &th };
            var driver: octoii.NativeDriver = .{
                .io = t.io,
                .gpa = t.allocator,
                .store = octoii.Store.init(&host),
                .model = .{ .id = "demo", .context = &host, .generate_fn = Host.generate },
                .controls = .{ .context = &host, .wait = Host.wait, .notice = Host.notice, .poll = Host.poll },
                .observer = .{ .context = &host, .event = Host.observe },
            };
            host.driver = &driver;
            const run = driver.drive(&th, try th.step(start_input), null);
            switch (mode) {
                .steer, .tail => try run,
                .cancel => try t.expectError(error.TurnCancelled, run),
                .detach, .immediate => try t.expectError(error.HostDetached, run),
            }
            try t.expect(host.joined.isSet());
            const updates: usize = switch (mode) {
                .steer, .tail => 64,
                .immediate => 0,
                else => 15,
            };
            try t.expectEqual(updates, host.updates);
            try t.expectEqual(if (mode == .steer or mode == .tail) @as(usize, 2) else 1, host.requests);
            try t.expectEqual(host.requests, host.accepted);
            try t.expectEqual(@intFromBool(mode == .steer or mode == .tail), host.notices);
            try t.expectEqual(@intFromBool(mode == .steer or mode == .tail or mode == .cancel), host.verified);
            try t.expectEqual(host.verified, host.ends);
            stale = host.ticket.?;
            fixture = host.fixture;
        }
        var fresh = try octoii.Thread.init(t.allocator, options);
        defer fresh.deinit();
        const store = octoii.Store.init(&fixture);
        const restored = try publish(&fresh, store, a, try recover(&fresh, store, a));
        if (mode == .detach or mode == .immediate) {
            const next = restored[restored.len - 1].effect.model.ticket;
            try t.expectEqual(try stale.retry(), next);
            try t.expectEqual(0, (try sendCalls(&fresh, stale, &.{.{ .text = .{ .text = "late" } }})).len);
            _ = try publish(&fresh, store, a, try sendCalls(&fresh, next, &.{.{ .text = .{ .text = "resumed" } }}));
            try t.expect(std.mem.find(u8, fixture.segment, "late") == null);
            try t.expect(std.mem.find(u8, fixture.segment, "old") == null);
            try t.expect(std.mem.find(u8, fixture.segment, "resumed") != null);
        } else try t.expectEqual(0, restored.len);
        try t.expectEqual(.idle, fresh.status());
    }
}

test "an unpriced nonzero cache read leaves total cost unknown and a provider zero wins" {
    const prices: octoii.Pricing = .{ .input = 2.5, .output = 10 };
    var usage: octoii.Usage = .{ .input = 2000, .output = 1500, .cache_read = 8000, .cache_write = 0 };
    try std.testing.expect(prices.estimate(usage) == null);
    usage.cost = .{ .source = .provider, .total = 0 };
    try std.testing.expectEqual(0, prices.estimate(usage).?.total.?);
}

test "shell cwd and exported variables are scoped to one tool invocation" {
    const t = std.testing;
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    try tmp.dir.createDir(t.io, "sub", .default_dir);
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.NativeFS = .{};
    const cwd = try tmp.dir.realPathFileAlloc(t.io, ".", a);
    const base = std.process.Environ.Map.init(a);
    var host = try octoii.NativeShell.init(t.io, &base, tmp.dir, "local", "/bin/sh");
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("local"), .cwd = cwd, .shell = host.interface() };
    const cases = [_][]const u8{
        \\{"command":"export OCTOII_TEMP=changed; printf '%s:%s' \"$PWD\" \"$OCTOII_TEMP\"","cwd":"sub"}
        ,
        \\{"command":"printf '%s:%s' \"$PWD\" \"${OCTOII_TEMP-unset}\""}
        ,
    };
    for (cases, [_][]const u8{ "/sub:changed", ":unset" }, 1..) |json, suffix, i| {
        const call = (try callBlock(a, "shell", json)).tool_call;
        const result = try octoii.executeTool(env, t.io, a, .{ .ticket = .{ .id = @fromBackingInt(i) }, .arguments = call.arguments, .name = call.name }, 1);
        try t.expectEqual(.completed, result.status);
        try t.expectEqualStrings(try std.mem.concat(a, u8, &.{ cwd, suffix }), result.structured_output.?.object.get("output").?.string);
    }
}

test "direct and nested shell omit deadlines and accept results after ten minutes" {
    const t = std.testing;
    const Recorder = struct {
        calls: usize = 0,

        fn exec(ctx: *anyopaque, _: std.Io, _: std.mem.Allocator, command: octoii.Command, options: octoii.ExecOptions, _: ?octoii.ShellProgress) !octoii.ExecResult {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            try t.expectEqualStrings("work", command.shell);
            try t.expectEqual(null, options.timeout_ms);
            self.calls += 1;
            return .{ .termination = .exited, .exit_code = 0, .output = "done", .duration_ms = 601000, .total_bytes = 4, .total_lines = 1 };
        }
    };
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    var recorder: Recorder = .{};
    const env: octoii.ExecutionEnv = .{ .fs = fs.interface("memory"), .cwd = "/project", .shell = .{ .context = &recorder, .name = "sh", .binding = "test", .exec_fn = Recorder.exec } };
    for ([_]bool{ false, true }) |nested| {
        var th = try octoii.Thread.init(t.allocator, .{ .id = .init(1, 1), .env = env, .model = try octoii.ModelRef.parse("demo/one"), .code_mode = true });
        defer th.deinit();
        const first = try driveDiscovery(&th, try th.step(start_input));
        const part = if (nested) try scriptBlock(a, "return (await tools.shell({command:'work'})).output") else try callBlock(a, "shell",
            \\{"command":"work"}
        );
        const dispatch = try sendCalls(&th, first[4].effect.model.ticket, &.{part});
        const invocation = dispatch[dispatch.len - 1].effect.tool;
        const result = try octoii.executeTool(env, t.io, a, invocation, 601002);
        try t.expectEqual(.completed, result.status);
        const out = try th.step(.{ .tool_result = result });
        const items = out[out.len - 1].effect.model.items;
        const reply = items[items.len - 1].tool_result;
        try t.expectEqual(.completed, reply.status);
        try t.expect(std.mem.startsWith(u8, reply.content[0].text.text, "done"));
        try t.expectEqual(0, (try th.step(.{ .tool_result = result })).len);
    }
    try t.expectEqual(2, recorder.calls);
}

test "HTTP, host transport and a typed provider share admission and billing" {
    const t = std.testing;
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const A = std.mem.Allocator;
    const Io = std.Io;
    const def: octoii.ModelDefinition = .{ .id = "one", .context_window = 32768 };
    const Fixture = struct {
        sent: []const u8 = "",
        const body =
            \\{"status":"completed","output":[
            \\{"type":"function_call","name":"write","arguments":"{}"},
            \\{"type":"function_call","name":"read","arguments":"{\"path\":\"fixture\"}"}],
            \\"usage":{"input_tokens":40,"output_tokens":10,"total_tokens":50,"cost":0.25,
            \\"input_tokens_details":{"cached_tokens":6,"cache_write_tokens":4},
            \\"output_tokens_details":{"reasoning_tokens":3}}}
        ;

        fn serve(server: *Io.net.Server) ![]u8 {
            const stream = try server.accept(t.io);
            defer stream.close(t.io);
            var input: [16384]u8 = undefined;
            var output: [2048]u8 = undefined;
            var reader = stream.reader(t.io, &input);
            var writer = stream.writer(t.io, &output);
            var http = std.http.Server.init(&reader.interface, &writer.interface);
            var req = try http.receiveHead();
            try t.expectEqual(.POST, req.head.method);
            try t.expectEqualStrings("/v1/responses", req.head.target);
            var buffer: [4096]u8 = undefined;
            const data = try (try req.readerExpectContinue(&buffer)).allocRemaining(t.allocator, .limited(65536));
            errdefer t.allocator.free(data);
            try req.respond(body, .{ .keep_alive = false, .extra_headers = &.{.{ .name = "Content-Type", .value = "application/json" }} });
            return data;
        }

        fn transport(ctx: *anyopaque, a: A, req: octoii.ModelRequest, _: ?octoii.TextObserver) !octoii.ModelResponse {
            const fixture: *@This() = @ptrCast(@alignCast(ctx));
            try t.expectEqualStrings(fixture.sent, try octoii.encodeRequest(a, def, .responses, req, false));
            return octoii.decodeResponse(a, .responses, body);
        }

        fn typed(_: *anyopaque, a: A, req: octoii.ModelRequest, _: ?octoii.TextObserver) !octoii.ModelResponse {
            try t.expectEqualStrings("Fix the typo", req.items[0].user.content[0].text.text);
            return .{
                .content = try a.dupe(octoii.AssistantContent, &.{
                    try callBlock(a, "write", "{}"),
                    try callBlock(a, "read",
                        \\{"path":"fixture"}
                    ),
                }),
                .usage = .{ .input = 30, .output = 10, .cache_read = 6, .cache_write = 4, .reasoning = 3, .total = 50, .cost = .{ .source = .provider, .total = 0.25 } },
            };
        }
    };
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const address: Io.net.IpAddress = .{ .ip4 = .loopback(0) };
    var server = try address.listen(t.io, .{});
    defer server.deinit(t.io);
    var client: std.http.Client = .{ .io = t.io, .allocator = t.allocator };
    defer client.deinit();
    const url = try std.fmt.allocPrint(a, "http://127.0.0.1:{d}/v1", .{server.socket.address.getPort()});
    var http: octoii.HttpProvider = .{ .client = &client, .streaming = false, .definition = .{ .id = "demo", .models = &.{def}, .base_url = url } };
    const ref = try octoii.ModelRef.parse("demo/one");
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    var fixture: Fixture = .{};
    defer t.allocator.free(fixture.sent);
    const providers = [_]octoii.Provider{
        http.interface(),
        .{ .id = "demo", .context = &fixture, .generate_fn = Fixture.transport },
        .{ .id = "demo", .context = &fixture, .generate_fn = Fixture.typed },
    };
    for (providers, 0..) |provider, i| {
        var th = try octoii.Thread.init(t.allocator, .{
            .id = .init(1, 1),
            .model = ref,
            .source = try http.source(a, ref),
            .env = .{ .fs = fs.interface("shared"), .cwd = "/work" },
        });
        defer th.deinit();
        const req = (try driveDiscovery(&th, try th.step(start_input)))[4].effect.model;
        const ticket = req.ticket;
        const finished = if (i == 0) blk: {
            var worker = try t.io.concurrent(Fixture.serve, .{&server});
            defer _ = worker.cancel(t.io) catch {};
            const response = try provider.generate(a, req, null);
            try t.expectEqual(.completed, response.status);
            fixture.sent = try worker.await(t.io);
            break :blk response;
        } else try provider.generate(a, req, null);
        const terminal: octoii.Input = .{ .model_event = .{ .ticket = ticket, .timestamp = 3, .data = .{ .finished = finished } } };
        const actions = try driveDiscovery(&th, try th.step(terminal));
        const accepted = actions[actions.len - 1].effect.tool;
        try t.expectEqualStrings("read", accepted.name);
        try t.expectEqualStrings("fixture", accepted.arguments.object.get("path").?.string);
        try t.expectEqual(0, (try th.step(terminal)).len);
        const out = try driveDiscovery(&th, try th.step(.{ .tool_result = .{ .ticket = accepted.ticket, .timestamp = 4, .status = .completed, .output = &.{} } }));
        const items = out[out.len - 1].effect.model.items;
        try t.expectEqual(4, items.len);
        try t.expectEqual(.failed, items[2].tool_result.status);
        try t.expectEqualStrings("invalid_arguments", items[2].tool_result.diagnostics[0].code.?);
        try t.expectEqual(.completed, items[3].tool_result.status);
        for (items[1].assistant.content, items[2..]) |call, result| try t.expectEqual(call.tool_call.id, result.tool_result.call_id);
        try t.expectEqual(30, th.usage.input.?);
        try t.expectEqual(10, th.usage.output.?);
        try t.expectEqual(6, th.usage.cache_read.?);
        try t.expectEqual(4, th.usage.cache_write.?);
        try t.expectEqual(3, th.usage.reasoning.?);
        try t.expectEqual(50, th.usage.total.?);
        try t.expectEqual(0.25, th.usage.provider_usd.?);
    }
}

test "shared filesystem and cwd cannot redirect a shell call to another container" {
    const t = std.testing;
    const Host = struct {
        fn exec(_: *anyopaque, _: std.Io, _: std.mem.Allocator, _: octoii.Command, _: octoii.ExecOptions, _: ?octoii.ShellProgress) !octoii.ExecResult {
            return error.UnexpectedDispatch;
        }
    };
    for ([_]bool{ false, true }) |running| {
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        var fixture: FixtureStore = .{ .owner = a };
        const store = octoii.Store.init(&fixture);
        var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
        defer fs.deinit();
        var opts: octoii.ThreadOptions = .{
            .id = .init(15, 7),
            .model = try octoii.ModelRef.parse("demo/test"),
            .durable = true,
            .hooks = .{ .before_tool_call = true },
            .env = .{ .cwd = "/work", .fs = fs.interface("shared"), .shell = .{ .name = "sh", .binding = "container-a", .context = &fs, .exec_fn = Host.exec } },
        };
        var ticket: octoii.Ticket = undefined;
        {
            var th = try octoii.Thread.init(t.allocator, opts);
            defer th.deinit();
            const req = (try publish(&th, store, a, try driveDiscovery(&th, try th.step(start_input))))[4].effect.model;
            const before = try flushScript(&th, store, a, try sendCalls(&th, req.ticket, &.{try callBlock(a, "shell",
                \\{"command":"pwd"}
            )}));
            ticket = before[before.len - 1].effect.hook.call.ticket;
            if (running) {
                const out = try flushScript(&th, store, a, try th.step(.{ .hook_resolved = .{ .timestamp = 4, .ticket = ticket, .action = .{ .proceed = null } } }));
                try t.expectEqual(ticket, out[out.len - 1].effect.tool.ticket);
            }
        }
        opts.env.?.shell.?.binding = "container-b";
        var fresh = try octoii.Thread.init(t.allocator, opts);
        defer fresh.deinit();
        if (!running) {
            try t.expectError(error.BindingMismatch, recover(&fresh, store, a));
            continue;
        }
        const out = try flushScript(&fresh, store, a, try recover(&fresh, store, a));
        for (out) |item| try t.expect(item == .event);
        const result = fresh.history()[fresh.history().len - 2].data.message.tool_result;
        try t.expectEqual(.interrupted, result.status);
        try t.expectEqual(ticket.id, result.call_id);
        try t.expectEqual(0, (try fresh.step(childReply(ticket, 7))).len);
    }
}

test "published execute result and Store recover before model dispatch without opening a VM" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fixture: FixtureStore = .{ .owner = a };
    const store = octoii.Store.init(&fixture);
    const opts: octoii.ThreadOptions = .{ .id = .init(21, 6), .model = try octoii.ModelRef.parse("demo/test"), .durable = true, .code_mode = true };
    {
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const req = (try publish(&th, store, a, try th.step(start_input)))[4].effect.model;
        var out = try sendCalls(&th, req.ticket, &.{try scriptBlock(a, "store('count',(load('count')||0)+1); return load('count')")});
        while (true) {
            const c = out[out.len - 1].effect.commit;
            const receipt = try store.commit(a, c);
            if (c.code_store != null) break;
            out = try th.step(.{ .committed = receipt });
        }
    }
    var fresh = try octoii.Thread.init(t.allocator, opts);
    defer fresh.deinit();
    const pending = try recover(&fresh, store, a);
    try t.expect(fresh.vm.machine == null);
    const c = pending[0].effect.commit;
    try t.expect(c.code_store == null and c.execution_log == null);
    const out = try fresh.step(.{ .committed = try store.commit(a, c) });
    try t.expect(fresh.vm.machine == null);
    try t.expectEqualStrings("{\"count\":1}", fresh.code_store);
    const items = out[out.len - 1].effect.model.items;
    try t.expectEqual(3, items.len);
    try t.expectEqualStrings("1", items[2].tool_result.content[0].text.text);
}

test "native driver and explicit step agree on an external call through both hooks" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const A = std.mem.Allocator;
    const Host = struct {
        owner: A,
        events: std.ArrayList(std.meta.Tag(octoii.Event)) = .empty,
        commits: std.ArrayList(u64) = .empty,
        inputs: std.ArrayList([]const u8) = .empty,
        receipt: ?octoii.Receipt = null,
        dispatched: ?octoii.Ticket = null,
        hooks: usize = 0,

        fn from(ptr: *anyopaque) *@This() {
            return @ptrCast(@alignCast(ptr));
        }
        fn observe(ptr: *anyopaque, event: octoii.Event) !void {
            const self = from(ptr);
            try self.events.append(self.owner, std.meta.activeTag(event));
            switch (event) {
                .input_accepted => |r| {
                    try t.expect(self.receipt == null);
                    self.receipt = r;
                },
                .committed => |c| try self.commits.append(self.owner, c.position.revision),
                .turn_end => |end| try t.expectEqual(.completed, end.status),
                else => {},
            }
        }
        fn answer(ptr: *anyopaque, a: A, req: octoii.ModelRequest, _: ?octoii.TextObserver) !octoii.ModelResponse {
            const self = from(ptr);
            const encoded = try octoii.encodeRequest(self.owner, .{ .id = "test", .context_window = 32000 }, .responses, req, false);
            try self.inputs.append(self.owner, encoded);
            if (self.inputs.items.len == 1) {
                const block = try scriptBlock(a, "return await tools['my-api']['issue.get']({n:1})");
                return .{ .content = try a.dupe(octoii.AssistantContent, &.{block}) };
            }
            try t.expectEqualStrings("42", req.items[2].tool_result.content[0].text.text);
            return .{ .content = &.{.{ .text = .{ .text = "done" } }} };
        }
        fn before(ptr: *anyopaque, _: std.Io, a: A, hook: octoii.Hook) !octoii.HookAction {
            from(ptr).hooks += 1;
            if (hook.parent == null) return .{ .proceed = null };
            return .{ .proceed = try std.json.parseFromSliceLeaky(std.json.Value, a,
                \\{"n":2}
            , .{}) };
        }
        fn after(ptr: *anyopaque, _: std.Io, _: A, hook: octoii.Hook) !octoii.ToolResultPatch {
            from(ptr).hooks += 1;
            return if (hook.parent == null) .{} else .{ .structured_output = .{ .integer = 42 } };
        }
        fn call(ptr: *anyopaque, _: std.Io, _: A, invocation: octoii.Invocation, _: u64) !octoii.ToolResult {
            const self = from(ptr);
            try t.expect(self.dispatched == null);
            self.dispatched = invocation.ticket;
            try t.expectEqualStrings("my-api.issue.get", invocation.name);
            try t.expectEqualStrings("2", invocation.arguments.object.get("n").?.number_string);
            return childReply(invocation.ticket, 41).tool_result;
        }
        fn manual(self: *@This(), th: *octoii.Thread, store: octoii.Store, initial: []const octoii.Output) !void {
            var out = initial;
            for (0..32) |_| {
                var next: ?octoii.Input = null;
                for (out) |item| switch (item) {
                    .event => |ev| try observe(self, ev),
                    .effect => |effect| {
                        try t.expect(next == null);
                        next = switch (effect) {
                            .commit => |c| .{ .committed = try store.commit(self.owner, c) },
                            .model => |req| .{ .model_event = .{ .ticket = req.ticket, .timestamp = 3, .data = .{ .finished = try answer(self, self.owner, req, null) } } },
                            .hook => |h| switch (h.phase) {
                                .before => .{ .hook_resolved = .{ .ticket = h.call.ticket, .timestamp = 4, .action = try before(self, t.io, self.owner, h) } },
                                .after => .{ .transformed = .{ .ticket = h.call.ticket, .timestamp = 5, .patch = try after(self, t.io, self.owner, h) } },
                            },
                            .tool => |invoke| .{ .tool_result = try call(self, t.io, self.owner, invoke, 6) },
                            else => return error.UnexpectedEffect,
                        };
                    },
                };
                out = try th.step(next orelse return);
            }
            return error.TooManyTransitions;
        }
    };
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var hosts = [_]Host{ .{ .owner = a }, .{ .owner = a } };
    for (&hosts, 0..) |*host, i| {
        var fixture: FixtureStore = .{ .owner = a };
        var driver: octoii.NativeDriver = .{
            .gpa = t.allocator,
            .io = t.io,
            .store = octoii.Store.init(&fixture),
            .model = .{ .id = "demo", .context = host, .generate_fn = Host.answer },
            .external = .{ .context = host, .call = Host.call },
            .hooks = .{ .context = host, .before = Host.before, .after = Host.after },
            .observer = .{ .context = host, .event = Host.observe },
        };
        var th = try octoii.Thread.init(t.allocator, .{ .id = .init(17, 5), .durable = true, .model = try octoii.ModelRef.parse("demo/test"), .external_tools = &.{api}, .hooks = .{ .before_tool_call = true, .after_tool_call = true } });
        defer th.deinit();
        const initial = try th.step(start_input);
        if (i == 0) try driver.drive(&th, initial, null) else try host.manual(&th, driver.store, initial);
        try t.expectEqual(.idle, th.status());
        try t.expect(host.dispatched != null and host.receipt != null);
        try t.expectEqual(4, host.hooks);
        try t.expectEqual(2, host.inputs.items.len);
    }
    try t.expectEqual(hosts[0].receipt.?, hosts[1].receipt.?);
    try t.expectEqual(hosts[0].dispatched.?, hosts[1].dispatched.?);
    try t.expectEqualSlices(std.meta.Tag(octoii.Event), hosts[0].events.items, hosts[1].events.items);
    try t.expectEqualSlices(u64, hosts[0].commits.items, hosts[1].commits.items);
    for (hosts[0].inputs.items, hosts[1].inputs.items) |l, r| try t.expectEqualStrings(l, r);
}

test "known output capacity rejects excess SDK requests before a model effect" {
    const t = std.testing;
    const ref = try octoii.ModelRef.parse("demo/one");
    var opts: octoii.ThreadOptions = .{ .id = .init(42, 8), .model = ref, .context_window = 8192, .max_output_tokens = 1024, .model_options = .{ .max_output_tokens = 1025 } };
    try t.expectError(error.InvalidLimits, octoii.Thread.init(t.allocator, opts));
    opts.model_options.max_output_tokens = 1024;
    var th = try octoii.Thread.init(t.allocator, opts);
    defer th.deinit();
    const initial = th.position;
    try t.expectError(error.InvalidLimits, th.step(.{ .configure = .{
        .timestamp = 1,
        .binding = .{ .ref = try octoii.ModelRef.parse("demo/other"), .context_window = 64000, .max_output_tokens = 512, .options = opts.model_options },
    } }));
    try t.expectEqual(initial, th.position);
    try t.expectEqual(.idle, th.status());
    const req = (try th.step(start_input))[4].effect.model;
    try t.expectEqualStrings("one", req.model.id);
    try t.expectEqual(1024, req.options.max_output_tokens.?);
}

test "two tool calls keep declaration order across providers, reverse delivery and steering" {
    const t = std.testing;
    const A = std.mem.Allocator;
    const Host = struct {
        fn answer(_: *anyopaque, a: A, _: octoii.ModelRequest, _: ?octoii.TextObserver) !octoii.ModelResponse {
            return .{ .content = try a.dupe(octoii.AssistantContent, &.{
                try callBlock(a, "read", "{\"path\":\"a\"}"),
                try callBlock(a, "read", "{\"path\":\"b\"}"),
            }) };
        }
    };
    const snapshots = [_][]const u8{
        \\{"status":"completed","output":[{"type":"function_call","name":"read","call_id":"dup","arguments":"{\"path\":\"a\"}"},{"type":"function_call","name":"read","call_id":"dup","arguments":"{\"path\":\"b\"}"}]}
        ,
        \\{"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[{"id":"dup","type":"function","function":{"name":"read","arguments":"{\"path\":\"a\"}"}},{"id":"dup","type":"function","function":{"name":"read","arguments":"{\"path\":\"b\"}"}}]}}]}
        ,
        \\{"role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"dup","name":"read","input":{"path":"a"}},{"type":"tool_use","id":"dup","name":"read","input":{"path":"b"}}]}
        ,
    };
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const provider: octoii.Provider = .{ .id = "demo", .context = &fs, .generate_fn = Host.answer };
    var reference: ?[]const u8 = null;
    for (0..7) |i| {
        var th = try octoii.Thread.init(t.allocator, .{ .id = .init(7, 9), .model = try octoii.ModelRef.parse("demo/test"), .env = .{ .cwd = "/work", .fs = fs.interface("mem") } });
        defer th.deinit();
        const req = (try driveDiscovery(&th, try th.step(start_input)))[4].effect.model;
        const response = if (i == 0) try provider.generate(a, req, null) else blk: {
            const index = (i - 1) % 3;
            const id_field = if (index == 0) "\"call_id\":\"dup\"," else "\"id\":\"dup\",";
            const data = if (i <= 3) snapshots[index] else try std.mem.replaceOwned(u8, a, snapshots[index], id_field, "");
            break :blk try octoii.decodeResponse(a, std.meta.tags(octoii.Protocol)[index], data);
        };
        const out = try th.step(.{ .model_event = .{ .ticket = req.ticket, .timestamp = 2, .data = .{ .finished = response } } });
        var tickets: [2]octoii.Ticket = undefined;
        var n: usize = 0;
        for (out) |row| if (row == .effect) {
            try t.expectEqualStrings("read", row.effect.tool.name);
            try t.expectEqualStrings(if (n == 0) "a" else "b", row.effect.tool.arguments.object.get("path").?.string);
            tickets[n] = row.effect.tool.ticket;
            n += 1;
        };
        try t.expectEqual(2, n);
        try t.expect(tickets[0].id != tickets[1].id);
        _ = try th.step(.{ .prompt = .{ .timestamp = 3, .content = &.{.{ .text = .{ .text = "continue" } }} } });
        var next: ?octoii.ModelRequest = null;
        for ([_]usize{ 1, 0 }) |pos| {
            const batch = try driveDiscovery(&th, try th.step(.{ .tool_result = .{
                .ticket = tickets[pos],
                .timestamp = 4,
                .status = .completed,
                .output = &.{.{ .text = .{ .text = if (pos == 0) "A" else "B" } }},
            } }));
            for (batch) |row| if (row == .effect) {
                try t.expect(pos == 0 and next == null);
                next = row.effect.model;
            };
        }
        const request = next.?;
        try t.expectEqual(5, request.items.len);
        for (tickets, 0..) |ticket, k| {
            try t.expectEqual(ticket.id, request.items[1].assistant.content[k].tool_call.id);
            try t.expectEqual(ticket.id, request.items[k + 2].tool_result.call_id);
        }
        const data = try octoii.encodeRequest(a, .{ .id = "test", .context_window = 8192 }, .messages, request, false);
        if (reference) |expected| try t.expectEqualStrings(expected, data) else reference = data;
        const json = try std.json.parseFromSliceLeaky(std.json.Value, a, data, .{});
        const messages = json.object.get("messages").?.array.items;
        try t.expectEqual(3, messages.len);
        const calls = messages[1].object.get("content").?.array.items;
        const results = messages[2].object.get("content").?.array.items;
        try t.expectEqual(3, results.len);
        for (calls, results[0..2], 0..) |c, r, k| {
            try t.expectEqualStrings(c.object.get("id").?.string, r.object.get("tool_use_id").?.string);
            try t.expectEqualStrings(if (k == 0) "A" else "B", r.object.get("content").?.string);
        }
        try t.expectEqualStrings("continue", results[2].object.get("text").?.string);
        var users: usize = 0;
        for (th.history()) |row| {
            if (row.data == .message and row.data.message == .user) users += 1;
        }
        try t.expectEqual(2, users);
    }
}

test "Messages closed tool blocks never reach hooks until a successful message_stop" {
    const t = std.testing;
    const Sink = struct {
        th: *octoii.Thread,
        ticket: octoii.Ticket,

        fn text(_: *anyopaque, _: []const u8) !void {
            return error.UnexpectedText;
        }
        fn fragment(ptr: *anyopaque, part: octoii.ModelFragment) !void {
            const self: *@This() = @ptrCast(@alignCast(ptr));
            const rows = try self.th.step(.{ .model_event = .{
                .ticket = self.ticket,
                .timestamp = 2,
                .data = switch (part) {
                    inline else => |value, tag| @unionInit(@FieldType(octoii.ModelEvent, "data"), @tagName(tag), value),
                },
            } });
            for (rows) |row| try t.expect(row == .event);
        }
    };
    const Mode = enum { disconnect, failed, truncated, success };
    for (std.meta.tags(Mode)) |mode| {
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        var fs: octoii.MemoryFS = .{ .gpa = t.allocator };
        defer fs.deinit();
        var th = try octoii.Thread.init(t.allocator, .{
            .id = .init(7, 19),
            .model = try octoii.ModelRef.parse("demo/test"),
            .env = .{ .cwd = "/work", .fs = fs.interface("mem") },
            .hooks = .{ .before_tool_call = true },
        });
        defer th.deinit();
        var sink = Sink{ .th = &th, .ticket = (try driveDiscovery(&th, try th.step(start_input)))[4].effect.model.ticket };
        var decoder: octoii.SSEDecoder = .{ .arena = arena.allocator(), .protocol = .messages, .observer = .{ .context = &sink, .text = Sink.text, .fragment = Sink.fragment } };
        const block =
            \\data: {"type":"message_start","message":{"role":"assistant"}}
            \\
            \\data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"read","input":{}}}
            \\
            \\data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}
            \\
            \\data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"file\"}"}}
            \\
            \\data: {"type":"content_block_stop","index":0}
            \\
            \\
        ;
        try decoder.push(t.allocator, block);
        const stop =
            \\{"type":"message_stop"}
        ;
        var response: octoii.ModelResponse = .{ .status = .incomplete };
        switch (mode) {
            .disconnect => try t.expectError(error.Interrupted, decoder.finish()),
            .failed => try t.expectError(error.ProviderFailed, decoder.pushEvent(t.allocator,
                \\{"type":"error","error":{"type":"api_error"}}
            )),
            .truncated => {
                try decoder.pushEvent(t.allocator,
                    \\{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}
                );
                try t.expectError(error.Truncated, decoder.pushEvent(t.allocator, stop));
            },
            .success => {
                try decoder.pushEvent(t.allocator,
                    \\{"type":"message_delta","delta":{"stop_reason":"tool_use"}}
                );
                try decoder.pushEvent(t.allocator, stop);
                response = try decoder.finish();
            },
        }
        const terminal: octoii.Input = .{ .model_event = .{ .ticket = sink.ticket, .timestamp = 3, .data = .{ .finished = response } } };
        const rows = try th.step(terminal);
        if (mode != .success) {
            for (rows) |item| try t.expect(item == .event);
            try t.expectEqual(.failed, rows[rows.len - 1].event.turn_end.status);
        } else {
            const hook = rows[rows.len - 1].effect.hook;
            for (rows[0 .. rows.len - 1]) |item| try t.expect(item == .event);
            const invoked = try th.step(.{ .hook_resolved = .{ .ticket = hook.call.ticket, .timestamp = 4, .action = .{ .proceed = null } } });
            try t.expectEqualStrings("read", invoked[invoked.len - 1].effect.tool.name);
        }
        try t.expectEqual(0, (try th.step(terminal)).len);
    }
}

test "a single script survives interruptions before and after publication without repeating its child" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const opts = octoii.ThreadOptions{ .id = .init(80, 21), .model = try octoii.ModelRef.parse("demo/one"), .durable = true, .external_tools = &.{api} };
    var path: []const u8 = undefined;
    var saved: []const u8 = undefined;
    for (0..3) |phase| {
        var disk = try octoii.DiskStore.open(t.io, tmp.dir, opts.id);
        defer disk.deinit();
        const store = octoii.Store.init(&disk);
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        var out: []const octoii.Output = undefined;
        if (phase == 0) {
            const req = (try flushScript(&th, store, a, try th.step(start_input)))[4].effect.model;
            const start = try sendCalls(&th, req.ticket, &.{try scriptBlock(a,
                \\const value = await tools["my-api"]["issue.get"]({});
                \\store("value", value); return value;
            )});
            const log = start[0].effect.commit.execution_log.?;
            path = try std.fmt.allocPrint(a, "executions/{d}.jsonl", .{@backingInt(log.parent)});
            const run = try flushScript(&th, store, a, start);
            out = try th.step(childReply(run[run.len - 1].effect.tool.ticket, 73));
        } else {
            try t.expectEqualStrings(saved, try disk.dir.readFileAlloc(t.io, path, a, .limited(65536)));
            out = try recover(&th, store, a);
        }
        if (phase == 2) {
            try t.expectError(error.FileNotFound, disk.dir.statFile(t.io, path, .{}));
            try t.expectError(error.FileNotFound, disk.dir.statFile(t.io, "retire.json", .{}));
            const ready = try flushScript(&th, store, a, out);
            const model = ready[ready.len - 1].effect.model;
            try t.expectEqual(3, model.items.len);
            try t.expectEqualStrings("73", model.items[2].tool_result.content[0].text.text);
            try t.expectEqualStrings("{\"value\":73}", th.code_store);
            const history = try disk.history.readFileAlloc(t.io, "000001.jsonl", a, .limited(65536));
            try t.expectEqual(1, std.mem.count(u8, history, "\"role\":\"tool_result\""));
            continue;
        }
        for (0..8) |_| {
            for (out) |row| if (row == .effect) try t.expect(row.effect == .commit);
            const c = out[out.len - 1].effect.commit;
            if (c.code_store != null) {
                saved = try disk.dir.readFileAlloc(t.io, path, a, .limited(65536));
                try t.expect(std.mem.find(u8, saved, "\"delivery\"") != null);
                disk.interrupt = if (phase == 0) .after_history else .after_rename;
                try t.expectError(error.OutcomeUnknown, disk.commit(a, c));
                try t.expectEqualStrings(saved, try disk.dir.readFileAlloc(t.io, path, a, .limited(65536)));
                break;
            }
            out = try th.step(.{ .committed = try store.commit(a, c) });
        } else return error.MissingScriptCommit;
    }
}

test "an idle fork discovers its own read-only project while the parent refreshes independently" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    var worker_arena = std.heap.ArenaAllocator.init(t.allocator);
    defer worker_arena.deinit();
    const a = arena.allocator();
    var left = octoii.MemoryFS{ .gpa = t.allocator };
    defer left.deinit();
    var right = octoii.MemoryFS{ .gpa = t.allocator };
    defer right.deinit();
    const project: octoii.ExecutionEnv = .{ .fs = left.interface("left"), .cwd = "/original" };
    var other: octoii.ExecutionEnv = .{ .fs = right.interface("right"), .cwd = "/fork" };
    try project.fs.write.?(project.fs.context, t.io, "/original/AGENTS.md", "Original rules");
    try project.fs.write.?(project.fs.context, t.io, "/original/local", "not shared");
    try other.fs.write.?(other.fs.context, t.io, "/fork/AGENTS.md", "Independent rules");
    other.fs.write = null;
    var parent = try octoii.Thread.init(t.allocator, .{ .id = .init(81, 1), .model = try octoii.ModelRef.parse("demo/one"), .env = project, .durable = true });
    defer parent.deinit();
    var child = try octoii.Thread.init(t.allocator, .{ .id = .init(81, 2), .model = parent.model, .env = other, .durable = true });
    defer child.deinit();
    var source = try octoii.DiskStore.open(t.io, tmp.dir, parent.id);
    defer source.deinit();
    var dest = try octoii.DiskStore.open(t.io, tmp.dir, child.id);
    defer dest.deinit();
    const lhs = octoii.Store.init(&source);
    const rhs = octoii.Store.init(&dest);
    const start = try publish(&parent, lhs, a, try driveDiscovery(&parent, try parent.step(start_input)));
    const req = start[start.len - 1].effect.model;
    const binding = try a.dupe(u8, parent.catalog.binding.?);
    _ = try publish(&parent, lhs, a, try sendCalls(&parent, req.ticket, &.{.{ .text = .{ .text = "shared answer" } }}));
    _ = try publish(&child, rhs, a, try child.forkFrom(&parent, 8));
    const parent_query = (try parent.replaceEnv(project))[0].effect.discover;
    const child_query = (try child.step(start_input))[0].effect.discover;
    var worker = try t.io.concurrent(octoii.discover, .{ other, t.io, worker_arena.allocator(), child_query, 9 });
    defer _ = worker.cancel(t.io) catch {};
    const parent_reply = try octoii.discover(project, t.io, a, parent_query, 10);
    const child_reply = try worker.await(t.io);
    const c = try publish(&child, rhs, a, try child.step(.{ .discovered = child_reply }));
    _ = try parent.step(.{ .discovered = parent_reply });
    const p = try publish(&parent, lhs, a, try parent.step(start_input));
    for ([_]octoii.ModelRequest{ p[p.len - 1].effect.model, c[c.len - 1].effect.model }, 0..) |model, i| {
        try t.expectEqualStrings("shared answer", model.items[1].assistant.content[0].text.text);
        try t.expectEqual(i == 0, std.mem.find(u8, model.instructions, "Original rules") != null);
        try t.expectEqual(i == 1, std.mem.find(u8, model.instructions, "Independent rules") != null);
        var writable = false;
        for (model.tools) |def| if (std.mem.eql(u8, def.name, "write")) {
            writable = true;
        };
        try t.expectEqual(i == 0, writable);
    }
    try t.expectEqualStrings(binding, parent.catalog.binding.?);
    try t.expect(!std.mem.eql(u8, binding, child.catalog.binding.?));
    try t.expectEqual(1, right.files.count());
    try t.expectEqualStrings("not shared", left.files.get("/original/local").?);
}

test "duplicate script transcripts and images are stored once and required on restore" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const id = octoii.ThreadId.init(85, 3);
    var opts = octoii.ThreadOptions{ .id = id, .model = try octoii.ModelRef.parse("demo/one"), .durable = true, .code_mode = true };
    var names: [2][]const u8 = undefined;
    {
        var disk = try octoii.DiskStore.open(t.io, tmp.dir, id);
        defer disk.deinit();
        opts.output_directory = try disk.outputDirectory(a);
        const store = octoii.Store.init(&disk);
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        var model = (try flushScript(&th, store, a, try th.step(start_input)))[4].effect.model;
        const block = try scriptBlock(a, "image('data:image/png;base64," ++ tiny_png ++ "'); text('begin'+'x'.repeat(80000)+'end')");
        for (0..2) |i| {
            const batch = try flushScript(&th, store, a, try sendCalls(&th, model.ticket, &.{block}));
            model = batch[batch.len - 1].effect.model;
            const result = model.items[model.items.len - 1].tool_result;
            try t.expectEqual(.completed, result.status);
            const keys = [_][]const u8{ result.content[0].image.blob, result.details.?.object.get("blob").?.string };
            for (keys, &names) |key, *name| {
                if (i == 0) name.* = try a.dupe(u8, key) else try t.expectEqualStrings(name.*, key);
            }
        }
    }
    var disk = try octoii.DiskStore.open(t.io, tmp.dir, id);
    defer disk.deinit();
    const store = octoii.Store.init(&disk);
    for ([_]octoii.Attachment.Kind{ .image, .output }, names, [_]usize{ 68, 80008 }) |kind, name, size| {
        const dir = try disk.dir.openDir(t.io, octoii.Attachment.directory(kind), .{ .iterate = true });
        defer dir.close(t.io);
        var it = dir.iterate();
        try t.expectEqualStrings(name, (try it.next(t.io)).?.name);
        try t.expectEqual(null, try it.next(t.io));
        const bytes = try disk.readAttachment(a, kind, name);
        try t.expectEqual(size, bytes.len);
        try dir.deleteFile(t.io, name);
        for ([_]anyerror{ error.FileNotFound, error.Corrupt }) |expected| {
            if (expected == error.Corrupt) {
                const changed = try a.dupe(u8, bytes);
                changed[bytes.len / 2] ^= 1;
                try dir.writeFile(t.io, .{ .sub_path = name, .data = changed });
            }
            var invalid = try octoii.Thread.init(t.allocator, opts);
            defer invalid.deinit();
            try t.expectError(expected, recover(&invalid, store, a));
            try t.expectEqual(0, invalid.history().len);
        }
        try dir.writeFile(t.io, .{ .sub_path = name, .data = bytes });
    }
    var valid = try octoii.Thread.init(t.allocator, opts);
    defer valid.deinit();
    const done = try flushScript(&valid, store, a, try recover(&valid, store, a));
    const items = done[done.len - 1].effect.model.items;
    try t.expectEqual(5, items.len);
    for ([_]usize{ 2, 4 }) |i| {
        const result = items[i].tool_result;
        try t.expectEqualStrings(names[0], result.content[0].image.blob);
        try t.expectEqualStrings(names[1], result.details.?.object.get("blob").?.string);
    }
}

test "an image held only by a pending script delivery must exist before replay" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const opts = octoii.ThreadOptions{ .id = .init(85, 4), .model = try octoii.ModelRef.parse("demo/one"), .durable = true, .external_tools = &.{api} };
    const decoder = std.base64.standard.Decoder;
    var bytes: [try decoder.calcSizeForSlice(tiny_png)]u8 = undefined;
    try decoder.decode(&bytes, tiny_png);
    const blob = std.fmt.bytesToHex(octoii.Attachment.init(.image, &bytes).digest, .lower);
    {
        var disk = try octoii.DiskStore.open(t.io, tmp.dir, opts.id);
        defer disk.deinit();
        const store = octoii.Store.init(&disk);
        var th = try octoii.Thread.init(t.allocator, opts);
        defer th.deinit();
        const first = (try flushScript(&th, store, a, try th.step(start_input)))[4].effect.model;
        const block = try scriptBlock(a, "image(await tools['my-api']['issue.get']({}));");
        const run = try flushScript(&th, store, a, try sendCalls(&th, first.ticket, &.{block}));
        try disk.saveImage(a, &bytes);
        const out = try th.step(.{ .tool_result = .{
            .ticket = run[run.len - 1].effect.tool.ticket,
            .timestamp = 6,
            .status = .completed,
            .output = &.{.{ .image = .{ .mime_type = "image/png", .width = 1, .height = 1, .blob = &blob } }},
        } });
        const pending = out[0].effect.commit;
        try t.expect(std.mem.find(u8, pending.execution_log.?.bytes, &blob) != null);
        try t.expect(std.mem.find(u8, pending.state, &blob) == null);
        _ = try disk.commit(a, pending);
    }
    var disk = try octoii.DiskStore.open(t.io, tmp.dir, opts.id);
    defer disk.deinit();
    const store = octoii.Store.init(&disk);
    try disk.dir.deleteFile(t.io, "images/" ++ blob);
    {
        var blocked = try octoii.Thread.init(t.allocator, opts);
        defer blocked.deinit();
        try t.expectError(error.FileNotFound, recover(&blocked, store, a));
        try t.expectEqual(0, blocked.history().len);
    }
    try disk.saveImage(a, &bytes);
    var fresh = try octoii.Thread.init(t.allocator, opts);
    defer fresh.deinit();
    const batch = try flushScript(&fresh, store, a, try recover(&fresh, store, a));
    const restored = batch[batch.len - 1].effect.model.items[2].tool_result;
    try t.expectEqual(.completed, restored.status);
    try t.expectEqualStrings(&blob, restored.content[0].image.blob);
}

test "a synchronous store cannot release a pending turn with an inconclusive verification" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const Failure = enum { failed, wrong_ticket, wrong_receipt, conflict };
    const Host = struct {
        failure: Failure,
        commits: usize = 0,
        checks: usize = 0,

        pub fn commit(self: *@This(), _: std.mem.Allocator, _: octoii.Commit) !octoii.CommitReceipt {
            self.commits += 1;
            return error.OutcomeUnknown;
        }

        pub fn load(self: *@This(), _: std.mem.Allocator, q: octoii.Load) !octoii.Loaded {
            self.checks += 1;
            const candidate = q.verify orelse return error.UnexpectedLoad;
            var receipt = candidate.receipt();
            switch (self.failure) {
                .failed => return .{ .ticket = q.ticket, .result = .failed },
                .wrong_ticket => return .{ .ticket = try q.ticket.retry(), .result = .unpublished },
                .wrong_receipt => receipt.position.revision += 1,
                .conflict => return error.Conflict,
            }
            return .{ .ticket = q.ticket, .result = .{ .verified = receipt } };
        }
    };
    for (std.enums.values(Failure)) |failure| {
        var host = Host{ .failure = failure };
        var driver = octoii.NativeDriver{ .gpa = t.allocator, .io = t.io, .store = octoii.Store.init(&host) };
        var th = try octoii.Thread.init(t.allocator, .{ .id = .init(4, 2), .model = try octoii.ModelRef.parse("demo/one"), .durable = true });
        defer th.deinit();
        const pending = try th.step(start_input);
        const late = pending[0].effect.commit.receipt();
        try t.expectError(error.CommitUnconfirmed, driver.drive(&th, pending, null));
        try t.expectEqual(1, host.commits);
        try t.expectEqual(1, host.checks);
        try t.expectEqual(0, th.history().len);
        try t.expectEqual(.waiting, th.status());
        try t.expectEqual(0, (try th.step(.{ .committed = late })).len);
    }
}

test "a rejected additional prompt does not strand the model task already in flight" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const Kind = @FieldType(octoii.InputError, "kind");
    const Host = struct {
        fixture: FixtureStore,
        checks: usize = 0,
        rejected: ?Kind = null,
        accepted: usize = 0,
        answers: usize = 0,
        ends: usize = 0,

        pub fn commit(self: *@This(), a: std.mem.Allocator, c: octoii.Commit) !octoii.CommitReceipt {
            return self.fixture.commit(a, c);
        }

        pub fn load(self: *@This(), _: std.mem.Allocator, request: octoii.Load) !octoii.Loaded {
            const lookup = request.lookup orelse return error.UnexpectedLoad;
            try t.expectEqualStrings("old", lookup.key);
            self.checks += 1;
            return error.InputOutput;
        }

        fn observe(ctx: *anyopaque, ev: octoii.Event) !void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            switch (ev) {
                .input_rejected => |failure| {
                    try t.expect(self.rejected == null);
                    self.rejected = failure.kind;
                },
                .input_accepted => self.accepted += 1,
                .turn_end => |end| {
                    try t.expectEqual(.completed, end.status);
                    self.ends += 1;
                },
                else => {},
            }
        }

        fn answer(ctx: *anyopaque, _: std.mem.Allocator, req: octoii.ModelRequest, _: ?octoii.TextObserver) !octoii.ModelResponse {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            try t.expect(self.rejected != null);
            try t.expectEqualStrings("current", req.items[req.items.len - 1].user.content[0].text.text);
            self.answers += 1;
            return .{ .content = &.{.{ .text = .{ .text = "finished original" } }} };
        }
    };
    for ([_]Kind{ .storage, .input_too_large }) |kind| {
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        var host = Host{ .fixture = .{ .owner = a } };
        const store = octoii.Store.init(&host);
        var th = try octoii.Thread.init(t.allocator, .{ .id = .init(77, 3), .model = try octoii.ModelRef.parse("demo/one"), .durable = true });
        defer th.deinit();
        const old = try publish(&th, store, a, try th.step(.{ .prompt = .{
            .timestamp = 1,
            .request_id = "old",
            .content = &.{.{ .text = .{ .text = "prior" } }},
        } }));
        _ = try publish(&th, store, a, try sendCalls(&th, old[old.len - 1].effect.model.ticket, &.{.{ .text = .{ .text = "answer" } }}));
        const summary = try publish(&th, store, a, try th.step(.{ .compact = .{ .timestamp = 3, .keep_recent_tokens = 0 } }));
        _ = try publish(&th, store, a, try sendCalls(&th, summary[summary.len - 1].effect.model.ticket, &.{.{ .text = .{ .text = "recap" } }}));
        const current = try publish(&th, store, a, try th.step(.{ .prompt = .{
            .timestamp = 4,
            .content = &.{.{ .text = .{ .text = "current" } }},
        } }));
        const bytes = try a.alloc(u8, 200000);
        @memset(bytes, 0);
        const extra: octoii.Prompt = .{
            .timestamp = 5,
            .request_id = if (kind == .storage) "old" else null,
            .content = &.{.{ .text = .{ .text = if (kind == .storage) "prior" else bytes } }},
        };
        var driver = octoii.NativeDriver{
            .gpa = t.allocator,
            .io = t.io,
            .store = store,
            .model = .{ .id = "demo", .context = &host, .generate_fn = Host.answer },
            .observer = .{ .context = &host, .event = Host.observe },
        };
        try t.expectError(error.InputRejected, driver.drive(&th, current, extra));
        try t.expectEqual(kind, host.rejected.?);
        try t.expectEqual(1, host.accepted);
        try t.expectEqual(@intFromBool(kind == .storage), host.checks);
        try t.expectEqual(1, host.answers);
        try t.expectEqual(1, host.ends);
        try t.expectEqual(.idle, th.status());
        try t.expectEqual(1, std.mem.count(u8, host.fixture.segment, "finished original"));
    }
}

const EditFixture = struct {
    memory: octoii.MemoryFS = .{ .gpa = std.testing.allocator },
    writes: usize = 0,

    fn put(self: *@This(), bytes: []const u8) !void {
        const fs = self.memory.interface("project");
        try fs.write.?(fs.context, std.testing.io, "/work/file", bytes);
    }

    fn write(ctx: *anyopaque, io: std.Io, path: []const u8, data: []const u8) !void {
        const fs: *octoii.MemoryFS = @ptrCast(@alignCast(ctx));
        const self: *EditFixture = @fieldParentPtr("memory", fs);
        self.writes += 1;
        try fs.interface("project").write.?(ctx, io, path, data);
    }

    fn environment(self: *@This()) octoii.ExecutionEnv {
        var fs = self.memory.interface("project");
        fs.write = write;
        return .{ .fs = fs, .cwd = "/work" };
    }

    fn expectBytes(self: *EditFixture, count: usize, expected: []const u8) !void {
        try std.testing.expectEqual(count, self.writes);
        try std.testing.expectEqualStrings(expected, self.memory.files.get("/work/file").?);
    }
};

// Enter through the model and let the kernel perform admission and discovery.
// Count actual writes independently of model calls and script promises.
fn editThroughThread(env: octoii.ExecutionEnv, args: []const u8, scripted: bool, expected: ?usize) !void {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var th = try octoii.Thread.init(t.allocator, .{ .id = .init(79, 1), .env = env, .model = try octoii.ModelRef.parse("demo/one"), .code_mode = true });
    defer th.deinit();
    const initial = try driveDiscovery(&th, try th.step(start_input));
    const req = initial[initial.len - 1].effect.model;
    const block = if (scripted)
        try scriptBlock(a, try std.mem.concat(a, u8, &.{ "return await tools.edit(", args, ")" }))
    else
        try callBlock(a, "edit", args);
    var out = try driveDiscovery(&th, try sendCalls(&th, req.ticket, &.{block}));
    const last = out[out.len - 1];
    if (last == .effect and last.effect == .tool) {
        const invocation = last.effect.tool;
        try t.expectEqualStrings("edit", invocation.name);
        const reply = try octoii.executeTool(env, t.io, a, invocation, 5);
        if (expected) |count| {
            try t.expectEqual(.completed, reply.status);
            try t.expectEqual(@as(i64, @intCast(count)), reply.structured_output.?.integer);
        } else try t.expectEqual(.failed, reply.status);
        out = try driveDiscovery(&th, try th.step(.{ .tool_result = reply }));
    }
    const next = out[out.len - 1].effect.model;
    const result = next.items[next.items.len - 1].tool_result;
    try t.expectEqualStrings(if (scripted) "execute" else "edit", result.name);
    if (expected) |count| {
        try t.expectEqual(.completed, result.status);
        const message = if (scripted) try std.fmt.allocPrint(a, "{d}", .{count}) else try std.fmt.allocPrint(a, "Applied {d} edits.", .{count});
        try t.expectEqualStrings(message, result.content[0].text.text);
    } else try t.expectEqual(.failed, result.status);
}

test "adjacent edits use original coordinates and local line endings in either order" {
    const first =
        \\{"old":"alpha\n","new":"A\nA2\n"}
    ;
    const second =
        \\{"old":"beta\n","new":"B\r\nB2\r\n"}
    ;
    const prefix = "{\"path\":\"file\",\"edits\":[";
    for ([_]bool{ false, true }) |scripted| {
        for ([_][]const u8{ prefix ++ first ++ "," ++ second ++ "]}", prefix ++ second ++ "," ++ first ++ "]}" }) |args| {
            var fixture: EditFixture = .{};
            defer fixture.memory.deinit();
            try fixture.put("\xef\xbb\xbfalpha\r\nbeta\nlast");
            try editThroughThread(fixture.environment(), args, scripted, 2);
            try fixture.expectBytes(1, "\xef\xbb\xbfA\r\nA2\r\nB\nB2\nlast");
        }
        var fixture: EditFixture = .{};
        defer fixture.memory.deinit();
        try fixture.put("top\nleft\nmiddle\r\nright\r\nend");
        try editThroughThread(fixture.environment(),
            \\{"path":"file","edits":[{"old":"end","new":"end\nlast"},{"old":"left","new":"l1\nl2"},{"old":"right","new":"r1\nr2"}]}
        , scripted, 3);
        try fixture.expectBytes(1, "top\nl1\nl2\nmiddle\r\nr1\r\nr2\r\nend\r\nlast");
    }
}

test "edit reports the original failing index and never writes a rejected batch" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const original = "same\r\nsame\n  indented\nunique";
    var fixture: EditFixture = .{};
    defer fixture.memory.deinit();
    try fixture.put(original);
    const Case = struct { args: []const u8, reason: ?[]const u8 = null };
    for ([_]Case{
        .{ .args =
        \\{"path":"file","edits":[]}
        },
        .{ .args =
        \\{"path":"file","old":"unique","new":"x"}
        },
        .{ .args =
        \\{"path":"file","edits":[{"old":"unique","new":"x"},{"old":"same\n","new":"y"}]}
        , .reason = "edits[1] matched 2 times" },
        .{ .args =
        \\{"path":"file","edits":[{"old":"unique","new":"x"},{"old":"    indented","new":"y"}]}
        , .reason = "edits[1] not found" },
        .{ .args =
        \\{"path":"file","edits":[{"old":"unique","new":"x"},{"old":"unique","new":"y"}]}
        , .reason = "overlaps" },
        .{ .args =
        \\{"path":"file","edits":[{"old":"ique","new":"x"},{"old":"uni","new":"y"}]}
        , .reason = "edits[1] overlaps edits[0]" },
        .{ .args =
        \\{"path":"file","edits":[{"old":"unique","new":"created"},{"old":"created","new":"y"}]}
        , .reason = "edits[1] not found" },
    }) |case| {
        const env = fixture.environment();
        const result = try tool(arena.allocator(), env, "edit", case.args);
        try t.expectEqual(.failed, result.status);
        try t.expect(result.structured_output == null);
        if (case.reason) |reason| try t.expect(std.mem.find(u8, result.diagnostics[0].message, reason) != null);
        for ([_]bool{ false, true }) |scripted| try editThroughThread(env, case.args, scripted, null);
        try fixture.expectBytes(0, original);
    }
}

test "grep alone supplies the unique edit target after an unrelated external change" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fixture: EditFixture = .{};
    defer fixture.memory.deinit();
    try fixture.put("header\noption=old\nfooter");
    const env = fixture.environment();
    const grep = try tool(a, env, "grep",
        \\{"pattern":"^option="}
    );
    const matches = grep.structured_output.?.object.get("matches").?.array.items;
    try t.expectEqual(1, matches.len);
    const hit = matches[0].object;
    try fixture.put("new header\ninserted\noption=old\nfooter");
    const args = try std.json.Stringify.valueAlloc(a, .{
        .path = hit.get("path").?.string,
        .edits = &.{.{ .old = hit.get("text").?.string, .new = "option=new" }},
    }, .{});
    try editThroughThread(env, args, false, 1);
    try fixture.expectBytes(1, "new header\ninserted\noption=new\nfooter");
}

test "provider schema simplification cannot bypass typed or semantic tool checks" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const Adapter = struct {
        requests: usize = 0,
        fn generate(ctx: *anyopaque, a: std.mem.Allocator, req: octoii.ModelRequest, _: ?octoii.TextObserver) !octoii.ModelResponse {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            self.requests += 1;
            // A provider accepts only the object type and strips all other
            // keywords in its private projection of the catalog.
            var simplified = req;
            const defs = try a.dupe(octoii.ToolDefinition, req.tools);
            for (defs) |*def| {
                try t.expect(def.input_schema.object.contains("properties"));
                if (std.mem.eql(u8, def.name, "read")) {
                    const limit = def.input_schema.object.get("properties").?.object.get("limit").?;
                    try t.expectEqualStrings("2000", try std.json.Stringify.valueAlloc(a, limit.object.get("maximum").?, .{}));
                }
                def.input_schema = .{ .object = .empty };
                try def.input_schema.object.put(a, "type", .{ .string = "object" });
            }
            simplified.tools = defs;
            const body = try octoii.encodeRequest(a, .{ .id = req.model.id, .context_window = 32000 }, .responses, simplified, false);
            const sent = try std.json.parseFromSliceLeaky(std.json.Value, a, body, .{});
            const tools = sent.object.get("tools").?.array.items;
            try t.expectEqual(req.tools.len, tools.len);
            for (tools) |def| try t.expectEqual(1, def.object.get("parameters").?.object.count());
            if (self.requests == 1) {
                const calls = try a.alloc(octoii.AssistantContent, 2);
                calls[0] = try callBlock(a, "write",
                    \\{"path":"should-not-exist","content":"unexpected","extra":true}
                );
                calls[1] = try callBlock(a, "read",
                    \\{"path":"config","limit":2001}
                );
                calls[1].tool_call.id = @fromBackingInt(1001);
                return .{ .content = calls };
            }
            try t.expectEqual(2, self.requests);
            try t.expectEqual(4, req.items.len);
            for (req.items[2..]) |item| {
                try t.expectEqual(.failed, item.tool_result.status);
                try t.expectEqualStrings("invalid_arguments", item.tool_result.diagnostics[0].code.?);
            }
            return .{ .content = &.{.{ .text = .{ .text = "done" } }} };
        }
        fn observe(_: *anyopaque, ev: octoii.Event) !void {
            if (ev == .tool_start) return error.UnexpectedDispatch;
        }
    };
    var fixture: EditFixture = .{};
    defer fixture.memory.deinit();
    var th = try octoii.Thread.init(t.allocator, .{ .id = .init(79, 2), .env = fixture.environment(), .model = try octoii.ModelRef.parse("demo/one") });
    defer th.deinit();
    var host: Adapter = .{};
    var store: FixtureStore = .{ .owner = t.allocator };
    var driver: octoii.NativeDriver = .{
        .io = t.io,
        .gpa = t.allocator,
        .store = octoii.Store.init(&store),
        .model = .{ .id = "demo", .context = &host, .generate_fn = Adapter.generate },
        .observer = .{ .context = &host, .event = Adapter.observe },
    };
    try driver.drive(&th, try th.step(start_input), null);
    try t.expectEqual(2, host.requests);
    try t.expectEqual(0, fixture.writes);
    try t.expectEqual(0, fixture.memory.files.count());
}

test "a remote environment without a shell cannot dispatch locally through either entry" {
    const t = std.testing;
    var fs = octoii.MemoryFS{ .gpa = t.allocator };
    defer fs.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const remote = octoii.ExecutionEnv{ .cwd = "/", .fs = fs.interface("remote"), .platform = "linux" };
    var th = try octoii.Thread.init(t.allocator, .{ .env = remote, .id = .init(8, 9), .model = try octoii.ModelRef.parse("demo/one"), .code_mode = true });
    defer th.deinit();
    const ready = try driveDiscovery(&th, try th.step(start_input));
    const req = ready[ready.len - 1].effect.model;
    for (req.tools) |def| try t.expect(!std.mem.eql(u8, def.name, "shell"));
    const direct = try sendCalls(&th, req.ticket, &.{try callBlock(a, "shell",
        \\{"command":"printf unavailable"}
    )});
    for (direct) |row| if (row == .effect) try t.expect(row.effect != .tool);
    const next = direct[direct.len - 1].effect.model;
    try t.expectEqual(.failed, next.items[2].tool_result.status);
    const script = try sendCalls(&th, next.ticket, &.{try scriptBlock(a,
        \\return [typeof tools.shell, search("shell").matches.some(t => t.name === "shell")]
    )});
    for (script) |row| if (row == .effect) try t.expect(row.effect != .tool);
    const items = script[script.len - 1].effect.model.items;
    try t.expectEqualStrings("[\"undefined\",false]", items[items.len - 1].tool_result.content[0].text.text);
}

test "different reader chunk sizes produce identical parallel results and Thread effects" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const contents = "a字\n0123456789\n";
    var baseline: ?[]const u8 = null;
    var last_reads: usize = std.math.maxInt(usize);
    for ([_]usize{ 1, 3, 4096 }) |chunk| {
        var host: @import("readers.zig").Host = .{};
        defer host.fs.deinit();
        try host.write("/project/file", contents);
        try host.write("/project/another", "test");
        const env = host.view("/project");
        var th = try octoii.Thread.init(t.allocator, .{ .id = .init(98, 1), .model = try octoii.ModelRef.parse("demo/one"), .env = env });
        defer th.deinit();
        host.file.release.set(t.io);
        host.dir.release.set(t.io);
        const initial = try driveDiscovery(&th, try th.step(start_input));
        host.file = .{ .chunk = chunk };
        host.dir = .{};
        const out = try sendCalls(&th, initial[initial.len - 1].effect.model.ticket, &.{
            try callBlock(a, "read",
                \\{"path":"file"}
            ),
            try callBlock(a, "glob",
                \\{"pattern":"*"}
            ),
        });
        var calls: [2]octoii.Invocation = undefined;
        var count: usize = 0;
        for (out) |row| if (row == .effect) {
            try t.expect(row.effect == .tool and count < calls.len);
            calls[count] = row.effect.tool;
            count += 1;
        };
        try t.expectEqual(2, count);
        var file_arena = std.heap.ArenaAllocator.init(t.allocator);
        defer file_arena.deinit();
        var dirs = std.heap.ArenaAllocator.init(t.allocator);
        defer dirs.deinit();
        var read = try t.io.concurrent(octoii.executeTool, .{ env, t.io, file_arena.allocator(), calls[0], 5 });
        defer _ = read.cancel(t.io) catch {};
        var list = try t.io.concurrent(octoii.executeTool, .{ env, t.io, dirs.allocator(), calls[1], 4 });
        defer _ = list.cancel(t.io) catch {};
        const timeout: std.Io.Timeout = .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(5) } };
        try host.file.blocked.waitTimeout(t.io, timeout);
        try host.dir.blocked.waitTimeout(t.io, timeout);
        host.dir.release.set(t.io);
        const listed = try list.await(t.io);
        host.file.release.set(t.io);
        const loaded = try read.await(t.io);
        try t.expectEqual(.completed, loaded.status);
        try t.expectEqual(.completed, listed.status);
        try t.expect(host.file.calls < last_reads);
        last_reads = host.file.calls;
        try t.expectEqual(1, host.file.closed);
        try t.expectEqual(1, host.dir.closed);
        for (try th.step(.{ .tool_result = listed })) |row| try t.expect(row == .event);
        const next = try th.step(.{ .tool_result = loaded });
        for (next[0 .. next.len - 1]) |row| try t.expect(row == .event);
        const check = next[next.len - 1].effect.discover;
        const ready = try th.step(.{ .discovered = try octoii.discover(env, t.io, a, check, 6) });
        for (ready[0 .. ready.len - 1]) |row| try t.expect(row == .event);
        const items = ready[ready.len - 1].effect.model.items;
        try t.expectEqualStrings(contents, items[2].tool_result.content[0].text.text);
        const actual = try std.json.Stringify.valueAlloc(a, .{
            .read = loaded.structured_output.?,
            .glob = listed.structured_output.?,
            .text = items[3].tool_result.content[0].text.text,
        }, .{});
        if (baseline) |bytes| try t.expectEqualStrings(bytes, actual) else baseline = actual;
    }
}

test "SDK step and native driver consume empty, event-only, action-only and interleaved outputs in order without reentry" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();

    // Part 1: explicit Thread.step across all four output array shapes with a
    // non-reentrant FIFO queue and borrowed payload copies verified after reuse.
    {
        var fs = octoii.MemoryFS{ .gpa = t.allocator };
        defer fs.deinit();
        const env: octoii.ExecutionEnv = .{ .cwd = "/project", .fs = fs.interface("mem"), .platform = "linux" };
        try env.fs.write.?(env.fs.context, t.io, "/project/a.txt", "alpha");
        try env.fs.write.?(env.fs.context, t.io, "/project/b.txt", "beta");
        var fixture: FixtureStore = .{ .owner = a };
        var th = try octoii.Thread.init(t.allocator, .{
            .id = .init(99, 1),
            .model = try octoii.ModelRef.parse("demo/one"),
            .durable = true,
            .env = env,
        });
        defer th.deinit();

        var priority: std.ArrayList(octoii.Input) = .empty;
        var phead: usize = 0;
        var queue: std.ArrayList(octoii.Input) = .empty;
        var head: usize = 0;
        try queue.append(a, .{ .prompt = .{
            .request_id = "p1",
            .timestamp = 1,
            .content = &.{.{ .text = .{ .text = "read both" } }},
        } });

        var saw_empty: usize = 0;
        var saw_events_only: usize = 0;
        var saw_actions_only: usize = 0;
        var saw_interleaved: usize = 0;
        var saw_parallel_shape = false;
        var saw_cancel_shape = false;
        var in_dispatch = false;
        var model_calls: usize = 0;
        var ts: u64 = 1;
        var turn_id: ?octoii.EntryId = null;
        var copied_delta: ?[]const u8 = null;
        var copied_progress: ?[]const u8 = null;
        const CopiedTool = struct { ticket: octoii.Ticket, name: []const u8, path: []const u8 };
        var copied_tools: std.ArrayList(CopiedTool) = .empty;
        var consumption: std.ArrayList([]const u8) = .empty;

        while (phead < priority.items.len or head < queue.items.len) {
            try t.expect(!in_dispatch);
            const input = if (phead < priority.items.len) blk: {
                const item = priority.items[phead];
                phead += 1;
                break :blk item;
            } else blk: {
                const item = queue.items[head];
                head += 1;
                break :blk item;
            };
            const out = try th.step(input);

            in_dispatch = true;
            var events: usize = 0;
            var effects: usize = 0;
            var transitions: usize = 0;
            var last_kind: u8 = 0;
            const batch_start = consumption.items.len;
            for (out) |row| switch (row) {
                .event => |ev| {
                    events += 1;
                    if (last_kind == 2) transitions += 1;
                    last_kind = 1;
                    try consumption.append(a, try std.fmt.allocPrint(a, "event:{s}", .{@tagName(ev)}));
                    switch (ev) {
                        .turn_start => |id| turn_id = id,
                        .message_update => |u| if (copied_delta == null) {
                            copied_delta = try a.dupe(u8, u.delta.text);
                        },
                        .tool_update => |u| if (copied_progress == null) {
                            copied_progress = try a.dupe(u8, u.output);
                        },
                        else => {},
                    }
                },
                .effect => |ef| {
                    effects += 1;
                    if (last_kind == 1) transitions += 1;
                    last_kind = 2;
                    try consumption.append(a, try std.fmt.allocPrint(a, "effect:{s}", .{@tagName(ef)}));
                    switch (ef) {
                        .discover => |q| {
                            ts += 1;
                            try queue.append(a, .{ .discovered = .{
                                .ticket = q.ticket,
                                .timestamp = ts,
                                .binding = try a.dupe(u8, q.binding),
                                .result = .{ .found = .{} },
                            } });
                        },
                        .commit => |c| {
                            const receipt = try fixture.commit(a, c);
                            try priority.append(a, .{ .committed = receipt });
                        },
                        .model => |req| {
                            model_calls += 1;
                            if (model_calls == 1) {
                                ts += 1;
                                try queue.append(a, .{ .model_event = .{ .ticket = req.ticket, .timestamp = ts, .data = .{ .began = .{ .index = 0, .part = .text } } } });
                                ts += 1;
                                try queue.append(a, .{ .model_event = .{ .ticket = req.ticket, .timestamp = ts, .data = .{ .delta = .{ .index = 0, .part = .text, .text = "hi" } } } });
                                ts += 1;
                                try queue.append(a, .{ .model_event = .{ .ticket = req.ticket, .timestamp = ts, .data = .{ .ended = .{ .index = 0, .part = .text } } } });
                                ts += 1;
                                try queue.append(a, .{ .model_event = .{ .ticket = req.ticket, .timestamp = ts, .data = .{ .began = .{ .index = 1, .part = .arguments, .name = "read" } } } });
                                ts += 1;
                                try queue.append(a, .{ .model_event = .{ .ticket = req.ticket, .timestamp = ts, .data = .{ .ended = .{ .index = 1, .part = .arguments, .snapshot = "{\"path\":\"a.txt\"}" } } } });
                                ts += 1;
                                try queue.append(a, .{ .model_event = .{ .ticket = req.ticket, .timestamp = ts, .data = .{ .began = .{ .index = 2, .part = .arguments, .name = "read" } } } });
                                ts += 1;
                                try queue.append(a, .{ .model_event = .{ .ticket = req.ticket, .timestamp = ts, .data = .{ .ended = .{ .index = 2, .part = .arguments, .snapshot = "{\"path\":\"b.txt\"}" } } } });
                                ts += 1;
                                try queue.append(a, .{ .prompt = .{ .request_id = "steer", .timestamp = ts, .content = &.{.{ .text = .{ .text = "note" } }} } });
                                ts += 1;
                                try queue.append(a, .{ .prompt = .{ .request_id = "steer", .timestamp = ts, .content = &.{.{ .text = .{ .text = "note" } }} } });
                                ts += 1;
                                try queue.append(a, .{ .cancel = .{ .turn = @fromBackingInt(999), .timestamp = ts } });
                                ts += 1;
                                try queue.append(a, .{ .model_event = .{ .ticket = req.ticket, .timestamp = ts, .data = .{ .finished = .{} } } });
                            } else {
                                ts += 1;
                                try queue.append(a, .{ .cancel = .{ .turn = turn_id.?, .timestamp = ts } });
                                ts += 1;
                                try queue.append(a, .{ .cancel = .{ .turn = turn_id.?, .timestamp = ts } });
                            }
                        },
                        .tool => |call| {
                            // Copy borrowed fields before stepping again; enqueue immediate completions.
                            try copied_tools.append(a, .{
                                .ticket = call.ticket,
                                .name = try a.dupe(u8, call.name),
                                .path = try a.dupe(u8, call.arguments.object.get("path").?.string),
                            });
                            if (copied_tools.items.len == 2) {
                                try queue.append(a, .{ .tool_progress = .{ .ticket = copied_tools.items[0].ticket, .output = "chunk-a" } });
                                ts += 1;
                                try queue.append(a, .{ .tool_result = .{ .ticket = copied_tools.items[0].ticket, .timestamp = ts, .status = .completed, .output = &.{.{ .text = .{ .text = "alpha" } }} } });
                                try queue.append(a, .{ .tool_progress = .{ .ticket = copied_tools.items[1].ticket, .output = "chunk-b" } });
                                ts += 1;
                                try queue.append(a, .{ .tool_result = .{ .ticket = copied_tools.items[1].ticket, .timestamp = ts, .status = .completed, .output = &.{.{ .text = .{ .text = "beta" } }} } });
                            }
                        },
                        .cancel => {},
                        else => return error.UnexpectedEffect,
                    }
                },
            };
            in_dispatch = false;

            const labels = consumption.items[batch_start..];
            if (events == 0 and effects == 0) saw_empty += 1 else if (events > 0 and effects == 0) saw_events_only += 1 else if (events == 0 and effects > 0) saw_actions_only += 1 else if (transitions >= 2) saw_interleaved += 1;
            if (labels.len == 5 and
                std.mem.eql(u8, labels[0], "event:message_end") and
                std.mem.eql(u8, labels[1], "event:tool_start") and
                std.mem.eql(u8, labels[2], "effect:tool") and
                std.mem.eql(u8, labels[3], "event:tool_start") and
                std.mem.eql(u8, labels[4], "effect:tool")) saw_parallel_shape = true;
            if (labels.len == 3 and
                std.mem.eql(u8, labels[0], "event:committed") and
                std.mem.eql(u8, labels[1], "effect:cancel") and
                std.mem.eql(u8, labels[2], "effect:commit")) saw_cancel_shape = true;
        }

        try t.expect(saw_empty >= 4 and saw_events_only >= 6 and saw_actions_only >= 4 and saw_interleaved >= 1);
        try t.expect(saw_parallel_shape and saw_cancel_shape);
        try t.expectEqualStrings("hi", copied_delta.?);
        try t.expectEqualStrings("chunk-a", copied_progress.?);
        try t.expectEqual(2, copied_tools.items.len);
        try t.expectEqualStrings("a.txt", copied_tools.items[0].path);
        try t.expectEqualStrings("b.txt", copied_tools.items[1].path);
        try t.expectEqual(.idle, th.status());
    }

    if (@import("builtin").os.tag == .wasi) return;

    // Part 2: NativeDriver consumes streaming deltas, immediate parallel reads,
    // and interleaved outputs in order while rejecting every reentrant call.
    {
        var fs = octoii.MemoryFS{ .gpa = t.allocator };
        defer fs.deinit();
        const env: octoii.ExecutionEnv = .{ .cwd = "/project", .fs = fs.interface("mem"), .platform = "linux" };
        try env.fs.write.?(env.fs.context, t.io, "/project/a.txt", "alpha");
        try env.fs.write.?(env.fs.context, t.io, "/project/b.txt", "beta");
        var fixture: FixtureStore = .{ .owner = a };
        var th = try octoii.Thread.init(t.allocator, .{
            .id = .init(99, 2),
            .model = try octoii.ModelRef.parse("demo/one"),
            .durable = true,
            .env = env,
        });
        defer th.deinit();

        const SdkHost = struct {
            alloc: std.mem.Allocator,
            thread: *octoii.Thread,
            driver: *octoii.NativeDriver = undefined,
            requests: usize = 0,
            starts: usize = 0,
            ends: usize = 0,
            deltas: std.ArrayList([]const u8) = .empty,
            events: std.ArrayList(std.meta.Tag(octoii.Event)) = .empty,

            fn observe(ctx: *anyopaque, ev: octoii.Event) !void {
                const self: *@This() = @ptrCast(@alignCast(ctx));
                try t.expectError(error.Busy, self.driver.drive(self.thread, &.{}, null));
                try t.expectError(error.Busy, self.driver.configure(self.thread, .{ .timestamp = 1, .reserve_tokens = 128 }));
                try t.expectError(error.Busy, self.driver.replaceEnv(self.thread, null));
                try self.events.append(self.alloc, std.meta.activeTag(ev));
                switch (ev) {
                    .message_update => |u| try self.deltas.append(self.alloc, try self.alloc.dupe(u8, u.delta.text)),
                    .tool_start => self.starts += 1,
                    .tool_end => {
                        try t.expectEqual(2, self.starts);
                        self.ends += 1;
                    },
                    else => {},
                }
            }

            fn generate(ctx: *anyopaque, _: std.mem.Allocator, req: octoii.ModelRequest, sink: ?octoii.TextObserver) !octoii.ModelResponse {
                const self: *@This() = @ptrCast(@alignCast(ctx));
                self.requests += 1;
                if (self.requests == 1) {
                    if (sink) |obs| {
                        try obs.emit(.{ .began = .{ .index = 0, .part = .text } });
                        try obs.emit(.{ .delta = .{ .index = 0, .part = .text, .text = "hi" } });
                        try obs.emit(.{ .ended = .{ .index = 0, .part = .text } });
                        try obs.emit(.{ .began = .{ .index = 1, .part = .arguments, .name = "read" } });
                        try obs.emit(.{ .ended = .{ .index = 1, .part = .arguments, .snapshot = "{\"path\":\"a.txt\"}" } });
                        try obs.emit(.{ .began = .{ .index = 2, .part = .arguments, .name = "read" } });
                        try obs.emit(.{ .ended = .{ .index = 2, .part = .arguments, .snapshot = "{\"path\":\"b.txt\"}" } });
                    }
                    return .{};
                }
                try t.expectEqualStrings("alpha", req.items[2].tool_result.content[0].text.text);
                try t.expectEqualStrings("beta", req.items[3].tool_result.content[0].text.text);
                return .{ .content = &.{.{ .text = .{ .text = "done" } }} };
            }
        };

        var host: SdkHost = .{ .alloc = a, .thread = &th };
        var driver: octoii.NativeDriver = .{
            .gpa = t.allocator,
            .io = t.io,
            .store = octoii.Store.init(&fixture),
            .model = .{ .id = "demo", .context = &host, .generate_fn = SdkHost.generate },
            .observer = .{ .context = &host, .event = SdkHost.observe },
        };
        host.driver = &driver;
        try driver.drive(&th, try th.step(.{ .prompt = .{
            .request_id = "sdk-1",
            .timestamp = 1,
            .content = &.{.{ .text = .{ .text = "read both" } }},
        } }), null);
        try t.expectEqual(.idle, th.status());
        try t.expectEqual(2, host.requests);
        try t.expectEqual(2, host.starts);
        try t.expectEqual(2, host.ends);
        try t.expectEqual(1, host.deltas.items.len);
        try t.expectEqualStrings("hi", host.deltas.items[0]);
    }
}
