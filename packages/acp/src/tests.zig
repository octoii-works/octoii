//! Bidirectional closed-loop ACP v2 tests over MemoryTransport (Client <-> Agent).
const std = @import("std");
const core = @import("octoii_core");
const host = @import("octoii_host");
const acp = @import("root.zig");
const protocol = acp.protocol;
const t = std.testing;
const Io = std.Io;
const Allocator = std.mem.Allocator;
const eql = std.mem.eql;

const ScriptedProvider = struct {
    io: Io,
    lock: Io.Mutex = .init,
    step_count: usize = 0,
    mode: enum { normal, tool_roundtrip, hold_for_cancel_or_steer } = .normal,
    started: Io.Event = .unset,
    release: Io.Event = .unset,
    last_model_id: [64]u8 = undefined,
    last_model_len: usize = 0,
    saw_steered: bool = false,

    fn resolver(self: *ScriptedProvider) acp.agent.ProviderResolver {
        return .{ .context = self, .resolve = resolve };
    }

    fn resolve(ctx: *anyopaque, a: Allocator, ref: core.ModelRef) anyerror!core.Provider {
        const self: *ScriptedProvider = @ptrCast(@alignCast(ctx));
        try self.lock.lock(self.io);
        const n = @min(ref.id.len, self.last_model_id.len);
        @memcpy(self.last_model_id[0..n], ref.id[0..n]);
        self.last_model_len = n;
        self.lock.unlock(self.io);
        _ = a;
        return .{ .id = ref.provider, .context = self, .generate_fn = generate };
    }

    fn generate(ctx: *anyopaque, a: Allocator, req: core.ModelRequest, observer: ?core.TextObserver) anyerror!core.ModelResponse {
        const self: *ScriptedProvider = @ptrCast(@alignCast(ctx));
        try self.lock.lock(self.io);
        const idx = self.step_count;
        self.step_count += 1;
        const mode = self.mode;
        self.lock.unlock(self.io);

        // Check if steered message appeared in conversation items.
        for (req.items) |item| {
            if (item == .user) {
                for (item.user.content) |part| {
                    if (part == .text and std.mem.find(u8, part.text.text, "steer me") != null) {
                        self.saw_steered = true;
                    }
                }
            }
        }

        switch (mode) {
            .normal => {
                if (observer) |obs| {
                    try obs.text(obs.context, "Hel");
                    try obs.text(obs.context, "lo!");
                }
                const blocks = try a.dupe(core.AssistantContent, &.{.{ .text = .{ .text = "Hello!" } }});
                return .{
                    .status = .completed,
                    .content = blocks,
                    .usage = .{ .input = 10, .output = 5 },
                };
            },
            .tool_roundtrip => {
                if (idx == 0) {
                    const args = try std.json.parseFromSliceLeaky(
                        std.json.Value,
                        a,
                        "{\"path\":\"note.txt\",\"content\":\"written by acp\"}",
                        .{},
                    );
                    const blocks = try a.dupe(core.AssistantContent, &.{
                        .{ .tool_call = .{ .id = @fromBackingInt(100), .name = "write", .arguments = args } },
                    });
                    return .{
                        .status = .completed,
                        .content = blocks,
                        .usage = .{ .input = 12, .output = 8 },
                    };
                }
                if (observer) |obs| try obs.text(obs.context, "File saved.");
                const blocks = try a.dupe(core.AssistantContent, &.{.{ .text = .{ .text = "File saved." } }});
                return .{
                    .status = .completed,
                    .content = blocks,
                    .usage = .{ .input = 20, .output = 4 },
                };
            },
            .hold_for_cancel_or_steer => {
                if (idx == 0) {
                    self.started.set(self.io);
                    while (!self.release.isSet()) {
                        try self.io.checkCancel();
                        self.release.waitTimeout(self.io, .{ .duration = .{ .clock = .awake, .raw = .fromMilliseconds(20) } }) catch |err| switch (err) {
                            error.Timeout => {},
                            else => return err,
                        };
                    }
                }
                if (observer) |obs| try obs.text(obs.context, "done");
                const blocks = try a.dupe(core.AssistantContent, &.{.{ .text = .{ .text = "done" } }});
                return .{
                    .status = .completed,
                    .content = blocks,
                    .usage = .{ .input = 5, .output = 2 },
                };
            },
        }
    }
};

fn testConfig(a: Allocator) !host.config.Config {
    return host.config.parse(a,
        \\{
        \\  "model": "local/alpha",
        \\  "providers": {
        \\    "local": {
        \\      "protocol": "responses",
        \\      "baseUrl": "http://127.0.0.1:9/v1",
        \\      "auth": "none",
        \\      "models": {
        \\        "alpha": { "contextWindow": 32768, "reasoning": true },
        \\        "beta": { "contextWindow": 65536, "reasoning": true },
        \\        "plain": { "contextWindow": 32768, "reasoning": false },
        \\        "chat": { "contextWindow": 32768, "tools": false }
        \\      }
        \\    }
        \\  }
        \\}
    , "{}");
}

fn serveAgent(agent: *acp.Agent) void {
    agent.serve() catch {};
}

test "bidirectional Client <-> Agent lifecycle, version gate, tools, resume replay and delete" {
    if (@import("builtin").os.tag == .wasi or @import("builtin").os.tag == .windows) return error.SkipZigTest;
    const io = t.io;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();

    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();

    const tmp_abs = try tmp.dir.realPathFileAlloc(io, ".", a);
    const work_dir = try tmp.dir.createDirPathOpen(io, "work", .{ .open_options = .{ .iterate = true } });
    defer work_dir.close(io);
    const work_abs = try work_dir.realPathFileAlloc(io, ".", a);
    const user_dir = try tmp.dir.createDirPathOpen(io, ".octoii", .{ .open_options = .{ .iterate = true } });
    defer user_dir.close(io);
    const threads_dir = try user_dir.createDirPathOpen(io, "threads", .{ .open_options = .{ .iterate = true } });
    defer threads_dir.close(io);

    var env_map = std.process.Environ.Map.init(t.allocator);
    defer env_map.deinit();
    var http_client: std.http.Client = .{ .allocator = t.allocator, .io = io };
    defer http_client.deinit();

    var pipe: acp.MemoryTransport = undefined;
    pipe.init(t.allocator, io);
    defer pipe.deinit();

    var scripted: ScriptedProvider = .{ .io = io, .mode = .tool_roundtrip };
    var agent = acp.Agent.init(.{
        .gpa = t.allocator,
        .io = io,
        .transport = pipe.agent(),
        .user_dir = user_dir,
        .threads_dir = threads_dir,
        .home = tmp_abs,
        .environ_map = &env_map,
        .config = try testConfig(a),
        .http_client = &http_client,
        .provider_override = scripted.resolver(),
    });
    defer agent.deinit();

    var server_task = try io.concurrent(serveAgent, .{&agent});
    defer {
        pipe.close();
        server_task.await(io);
    }

    var client = acp.Client.init(t.allocator, io, pipe.client());
    defer client.deinit();
    try client.start();

    // 1. Pre-initialize requests are rejected with -32600.
    try t.expectError(error.InvalidRequest, client.newSession(a, work_abs));

    // 2. Non-v2 protocolVersion is rejected with -32022.
    try t.expectError(error.UnsupportedProtocolVersion, client.initialize(a, .{
        .protocol_version = 1,
        .info = .{ .name = "test-client", .version = "0.1.0" },
    }));

    // 3. Valid v2 handshake succeeds and advertises empty-object capabilities.
    const init_resp = try client.initialize(a, .{
        .protocol_version = 2,
        .info = .{ .name = "test-client", .version = "0.1.0" },
    });
    try t.expectEqual(@as(u16, 2), init_resp.protocol_version);
    try t.expect(init_resp.capabilities.session.?.delete);
    try t.expect(init_resp.capabilities.session.?.options);
    try t.expect(init_resp.capabilities.session.?.title);
    try t.expect(init_resp.capabilities.session.?.prompt.?.image);

    // 4. Create session, inspect options, switch config, reject invalid config.
    const created = try client.newSession(a, work_abs);
    const sid = created.session_id;
    try t.expectEqual(@as(usize, 2), created.config_options.len);

    try t.expectError(error.InvalidParams, client.setConfigOption(a, .{
        .session_id = sid,
        .config_id = "unknown",
        .value = .{ .id = "x" },
    }));
    try t.expectError(error.InvalidParams, client.setConfigOption(a, .{
        .session_id = sid,
        .config_id = "model",
        .value = .{ .id = "local/does-not-exist" },
    }));

    const switched = try client.setConfigOption(a, .{
        .session_id = sid,
        .config_id = "model",
        .value = .{ .id = "local/beta" },
    });
    try t.expectEqualStrings("local/beta", switched.config_options[0].current_value);

    // 5. Set title and reject control characters.
    try t.expectError(error.InvalidParams, client.setTitle(a, sid, "bad\ntitle"));
    const titled = try client.setTitle(a, sid, "ACP Demo Session");
    try t.expectEqualStrings("ACP Demo Session", titled.title);

    // 6. Non-blocking prompt triggers tool write + assistant reply + usage + idle.
    const p_resp = try client.prompt(a, .{
        .session_id = sid,
        .prompt = &.{.{ .text = "write a note" }},
        .idempotency_key = "idem-1",
    });
    const stop = try client.waitForIdle(sid, 10_000);
    try t.expectEqual(protocol.StopReason.end_turn, stop.?);
    try t.expectEqualStrings("beta", scripted.last_model_id[0..scripted.last_model_len]);

    const written = try work_dir.readFileAlloc(io, "note.txt", a, .limited(1024));
    try t.expectEqualStrings("written by acp", written);

    // Idempotency key: identical content returns original messageId; conflict returns -32602.
    const dup = try client.prompt(a, .{
        .session_id = sid,
        .prompt = &.{.{ .text = "write a note" }},
        .idempotency_key = "idem-1",
    });
    try t.expectEqualStrings(p_resp.message_id, dup.message_id);
    try t.expectError(error.InvalidParams, client.prompt(a, .{
        .session_id = sid,
        .prompt = &.{.{ .text = "different text" }},
        .idempotency_key = "idem-1",
    }));

    // 7. Close, list, resume with replayFrom: start, and delete.
    try client.closeSession(a, sid);
    const listed = try client.listSessions(a, .{ .cwd = work_abs });
    try t.expectEqual(@as(usize, 1), listed.sessions.len);
    try t.expectEqualStrings(sid, listed.sessions[0].session_id);
    try t.expectEqualStrings("ACP Demo Session", listed.sessions[0].title.?);

    _ = try client.resumeSession(a, .{
        .session_id = sid,
        .cwd = work_abs,
        .replay_from = .start,
    });
    {
        try client.lock.lock(io);
        defer client.lock.unlock(io);
        const tracked = client.findSessionLocked(sid).?;
        try t.expect(tracked.state.replays_completed >= 1);
        try t.expectEqual(acp.session_state.ForegroundState.idle, tracked.state.foreground);
        try t.expect(tracked.state.tool_calls.items.len >= 1);
    }

    try client.deleteSession(a, sid);
    const after_del = try client.listSessions(a, .{ .cwd = work_abs });
    try t.expectEqual(@as(usize, 0), after_del.sessions.len);
}

test "active-turn config update, steering and cancellation report stopReason cancelled" {
    if (@import("builtin").os.tag == .wasi or @import("builtin").os.tag == .windows) return error.SkipZigTest;
    const io = t.io;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();

    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();

    const tmp_abs = try tmp.dir.realPathFileAlloc(io, ".", a);
    const work_dir = try tmp.dir.createDirPathOpen(io, "work", .{ .open_options = .{ .iterate = true } });
    defer work_dir.close(io);
    const work_abs = try work_dir.realPathFileAlloc(io, ".", a);
    const user_dir = try tmp.dir.createDirPathOpen(io, ".octoii", .{ .open_options = .{ .iterate = true } });
    defer user_dir.close(io);
    const threads_dir = try user_dir.createDirPathOpen(io, "threads", .{ .open_options = .{ .iterate = true } });
    defer threads_dir.close(io);

    var env_map = std.process.Environ.Map.init(t.allocator);
    defer env_map.deinit();
    var http_client: std.http.Client = .{ .allocator = t.allocator, .io = io };
    defer http_client.deinit();

    var pipe: acp.MemoryTransport = undefined;
    pipe.init(t.allocator, io);
    defer pipe.deinit();

    var scripted: ScriptedProvider = .{ .io = io, .mode = .hold_for_cancel_or_steer };
    var agent = acp.Agent.init(.{
        .gpa = t.allocator,
        .io = io,
        .transport = pipe.agent(),
        .user_dir = user_dir,
        .threads_dir = threads_dir,
        .home = tmp_abs,
        .environ_map = &env_map,
        .config = try testConfig(a),
        .http_client = &http_client,
        .provider_override = scripted.resolver(),
    });
    defer agent.deinit();

    var server_task = try io.concurrent(serveAgent, .{&agent});
    defer {
        scripted.release.set(io);
        pipe.close();
        server_task.await(io);
    }

    var client = acp.Client.init(t.allocator, io, pipe.client());
    defer client.deinit();
    try client.start();

    _ = try client.initialize(a, .{ .protocol_version = 2, .info = .{ .name = "test", .version = "1" } });
    const sid = (try client.newSession(a, work_abs)).session_id;

    // Start held turn.
    _ = try client.prompt(a, .{ .session_id = sid, .prompt = &.{.{ .text = "start held" }} });
    try scripted.started.wait(io);

    // Config change while running must succeed without rejecting due to active state.
    const cfg_resp = try client.setConfigOption(a, .{
        .session_id = sid,
        .config_id = "thought_level",
        .value = .{ .id = "high" },
    });
    try t.expectEqualStrings("high", cfg_resp.config_options[1].current_value);

    // Mid-turn steering is accepted immediately.
    const steered = try client.prompt(a, .{ .session_id = sid, .prompt = &.{.{ .text = "steer me" }} });
    try t.expect(steered.message_id.len > 0);

    // Cancel active turn -> must settle idle with stopReason = cancelled.
    try client.cancelSession(a, sid);
    scripted.release.set(io);
    const reason = try client.waitForIdle(sid, 10_000);
    try t.expectEqual(protocol.StopReason.cancelled, reason.?);
}

test "Client handles reverse permission and elicitation requests over MemoryTransport" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const io = t.io;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();

    var pipe: acp.MemoryTransport = undefined;
    pipe.init(t.allocator, io);
    defer pipe.deinit();

    const State = struct {
        completed_id: ?[]u8 = null,
        gpa: Allocator,
        fn perm(_: *anyopaque, alloc: Allocator, _: u64, _: protocol.RequestId, req: protocol.RequestPermissionRequest) !protocol.RequestPermissionResponse {
            _ = alloc;
            return .{ .outcome = .{ .selected = req.options[0].option_id } };
        }
        fn elicit(_: *anyopaque, _: Allocator, _: u64, _: protocol.RequestId, _: protocol.CreateElicitationRequest) !protocol.CreateElicitationResponse {
            return .decline;
        }
        fn done(ctx: *anyopaque, eid: []const u8) void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            self.completed_id = self.gpa.dupe(u8, eid) catch null;
        }
    };
    var cb_state: State = .{ .gpa = t.allocator };
    defer if (cb_state.completed_id) |s| t.allocator.free(s);

    var client = acp.Client.init(t.allocator, io, pipe.client());
    client.handlers = .{
        .context = &cb_state,
        .request_permission = State.perm,
        .elicitation_create = State.elicit,
        .elicitation_complete = State.done,
    };
    defer client.deinit();
    try client.start();

    const agent_tx = pipe.agent();
    // Send reverse permission request from Agent side.
    const perm_req: protocol.RequestPermissionRequest = .{
        .session_id = "s1",
        .title = "Allow shell?",
        .options = &.{.{ .option_id = "allow-1", .name = "Allow once", .kind = "allow_once" }},
    };
    try agent_tx.writeFrame(try protocol.encodeRequest(a, .{ .integer = 77 }, protocol.methods.session_request_permission, try perm_req.toJson(a)));
    const perm_reply = (try agent_tx.readFrame(a)).?;
    const parsed_perm = try protocol.decodeMessage(a, perm_reply);
    const perm_resp = try protocol.RequestPermissionResponse.fromJson(parsed_perm.response.result);
    try t.expectEqualStrings("allow-1", perm_resp.outcome.selected);

    // Send reverse elicitation request + completion notification.
    const el_req: protocol.CreateElicitationRequest = .{
        .mode = "url",
        .message = "Authorize",
        .elicitation_id = "el-9",
        .url = "https://example.invalid/auth",
    };
    try agent_tx.writeFrame(try protocol.encodeRequest(a, .{ .integer = 78 }, protocol.methods.elicitation_create, try el_req.toJson(a)));
    const el_reply = (try agent_tx.readFrame(a)).?;
    const parsed_el = try protocol.decodeMessage(a, el_reply);
    const el_resp = try protocol.CreateElicitationResponse.fromJson(parsed_el.response.result);
    try t.expectEqual(protocol.CreateElicitationResponse.decline, el_resp);

    try agent_tx.writeFrame(try protocol.encodeNotification(a, protocol.methods.elicitation_complete, try (protocol.CompleteElicitationNotification{ .elicitation_id = "el-9" }).toJson(a)));
    pipe.close();
    // Wait for client reader to drain and stop cleanly.
    client.stop();
    try t.expectEqualStrings("el-9", cb_state.completed_id.?);
}

test "Client rejects non-v2 initialize, starts sessions idle, isolates consecutive waitForIdle turns, and stops with open peer" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const io = t.io;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();

    // 1. Client.initialize rejects protocolVersion != 2.
    {
        var pipe: acp.MemoryTransport = undefined;
        pipe.init(t.allocator, io);
        defer pipe.deinit();
        const PeerV1 = struct {
            fn run(m: *acp.MemoryTransport) void {
                var ar = std.heap.ArenaAllocator.init(t.allocator);
                defer ar.deinit();
                const tr = m.agent();
                _ = tr.readFrame(ar.allocator()) catch return;
                tr.writeFrame(
                    \\{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"info":{"name":"host","version":"1"}}}
                ) catch return;
            }
        };
        var task = try io.concurrent(PeerV1.run, .{&pipe});
        defer {
            pipe.close();
            task.await(io);
        }
        var client = acp.Client.init(t.allocator, io, pipe.client());
        defer client.deinit();
        try client.start();
        try t.expectError(error.UnsupportedProtocolVersion, client.initialize(a, .{
            .protocol_version = 2,
            .info = .{ .name = "probe", .version = "1" },
        }));
    }

    // 2. New session defaults to idle; consecutive waitForIdle isolates Turn 1 from Turn 2.
    {
        var pipe: acp.MemoryTransport = undefined;
        pipe.init(t.allocator, io);
        defer pipe.deinit();
        const PeerTurns = struct {
            fn run(m: *acp.MemoryTransport) void {
                var ar = std.heap.ArenaAllocator.init(t.allocator);
                defer ar.deinit();
                const tr = m.agent();
                const al = ar.allocator();
                _ = tr.readFrame(al) catch return;
                tr.writeFrame(
                    \\{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":2,"info":{"name":"host","version":"1"}}}
                ) catch return;
                _ = tr.readFrame(al) catch return;
                tr.writeFrame(
                    \\{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sid","configOptions":[]}}
                ) catch return;
                // Turn 1 sends state_update(idle, end_turn) BEFORE prompt response.
                _ = tr.readFrame(al) catch return;
                tr.writeFrame(
                    \\{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid","update":{"sessionUpdate":"state_update","state":"idle","stopReason":"end_turn"}}}
                ) catch return;
                tr.writeFrame(
                    \\{"jsonrpc":"2.0","id":3,"result":{"messageId":"m1"}}
                ) catch return;
                // Turn 2 sends only prompt response with no state_update yet -> waitForIdle MUST time out.
                _ = tr.readFrame(al) catch return;
                tr.writeFrame(
                    \\{"jsonrpc":"2.0","id":4,"result":{"messageId":"m2"}}
                ) catch return;
                _ = tr.readFrame(al) catch {};
            }
        };
        var task = try io.concurrent(PeerTurns.run, .{&pipe});
        defer {
            pipe.close();
            task.await(io);
        }
        var client = acp.Client.init(t.allocator, io, pipe.client());
        defer client.deinit();
        try client.start();
        const init_resp = try client.initialize(a, .{ .protocol_version = 2, .info = .{ .name = "probe", .version = "1" } });
        try t.expectEqual(@as(u16, 2), init_resp.protocol_version);
        _ = try client.newSession(a, "/demo");
        try t.expectEqual(acp.session_state.ForegroundState.idle, try client.snapshotForeground("sid"));

        _ = try client.prompt(a, .{ .session_id = "sid", .prompt = &.{.{ .text = "turn1" }} });
        try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle("sid", 500)).?);

        _ = try client.prompt(a, .{ .session_id = "sid", .prompt = &.{.{ .text = "turn2" }} });
        try t.expectError(error.Timeout, client.waitForIdle("sid", 200));
    }

    // 3. Client.stop() returns promptly even while peer remains open.
    {
        var pipe: acp.MemoryTransport = undefined;
        pipe.init(t.allocator, io);
        defer pipe.deinit();
        var client = acp.Client.init(t.allocator, io, pipe.client());
        defer client.deinit();
        try client.start();
        const Stopper = struct {
            fn run(c: *acp.Client, ev: *Io.Event) void {
                c.stop();
                ev.set(t.io);
            }
        };
        var done: Io.Event = .unset;
        var f = try io.concurrent(Stopper.run, .{ &client, &done });
        defer {
            pipe.close();
            f.await(io);
        }
        try done.waitTimeout(io, .{ .duration = .{ .clock = .awake, .raw = .fromMilliseconds(600) } });
    }
}

test "Agent enforces initial configOptions, inclusive replay, tool_call/cancel rejection, and clean unpublished title close" {
    if (@import("builtin").os.tag == .wasi or @import("builtin").os.tag == .windows) return error.SkipZigTest;
    const io = t.io;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();

    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();

    const tmp_abs = try tmp.dir.realPathFileAlloc(io, ".", a);
    const work_dir = try tmp.dir.createDirPathOpen(io, "work", .{ .open_options = .{ .iterate = true } });
    defer work_dir.close(io);
    const work_abs = try work_dir.realPathFileAlloc(io, ".", a);
    const user_dir = try tmp.dir.createDirPathOpen(io, ".octoii", .{ .open_options = .{ .iterate = true } });
    defer user_dir.close(io);
    const threads_dir = try user_dir.createDirPathOpen(io, "threads", .{ .open_options = .{ .iterate = true } });
    defer threads_dir.close(io);

    var env_map = std.process.Environ.Map.init(t.allocator);
    defer env_map.deinit();
    var http_client: std.http.Client = .{ .allocator = t.allocator, .io = io };
    defer http_client.deinit();

    var pipe: acp.MemoryTransport = undefined;
    pipe.init(t.allocator, io);
    defer pipe.deinit();

    var scripted: ScriptedProvider = .{ .io = io, .mode = .normal };
    var agent = acp.Agent.init(.{
        .gpa = t.allocator,
        .io = io,
        .transport = pipe.agent(),
        .user_dir = user_dir,
        .threads_dir = threads_dir,
        .home = tmp_abs,
        .environ_map = &env_map,
        .config = try testConfig(a),
        .http_client = &http_client,
        .provider_override = scripted.resolver(),
    });
    defer agent.deinit();

    var server_task = try io.concurrent(serveAgent, .{&agent});
    defer {
        pipe.close();
        server_task.await(io);
    }

    var client = acp.Client.init(t.allocator, io, pipe.client());
    defer client.deinit();
    try client.start();
    _ = try client.initialize(a, .{ .protocol_version = 2, .info = .{ .name = "test", .version = "1" } });

    // Relative cwd in session/list is rejected with -32602.
    try t.expectError(error.InvalidParams, client.listSessions(a, .{ .cwd = "relative/path" }));

    // Initial configOptions applied on session/new; duplicates rejected with -32602.
    const opt: protocol.InitialConfigOption = .{ .config_id = "model", .value = .{ .id = "local/beta" } };
    try t.expectError(error.InvalidParams, client.newSessionWithRequest(a, .{
        .cwd = work_abs,
        .config_options = &.{ opt, opt },
    }));
    const created = try client.newSessionWithRequest(a, .{
        .cwd = work_abs,
        .config_options = &.{opt},
    });
    try t.expectEqualStrings("local/beta", created.config_options[0].current_value);
    const sid = created.session_id;

    // 256-char idempotencyKey rejected with -32602.
    const long_key = try a.alloc(u8, 256);
    @memset(long_key, 'x');
    try t.expectError(error.InvalidParams, client.prompt(a, .{
        .session_id = sid,
        .prompt = &.{.{ .text = "hi" }},
        .idempotency_key = long_key,
    }));

    // tool_call/cancel returns -32602 without cancelling the active turn.
    const p1 = try client.prompt(a, .{ .session_id = sid, .prompt = &.{.{ .text = "hello" }} });
    try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(sid, 10_000)).?);
    try t.expectError(error.InvalidParams, client.cancelToolCall(a, sid, "bogus"));

    // Inclusive _message replay includes the cursor message itself.
    try client.closeSession(a, sid);
    _ = try client.resumeSession(a, .{
        .session_id = sid,
        .cwd = work_abs,
        .replay_from = .{ .message = p1.message_id },
    });
    {
        try client.lock.lock(io);
        defer client.lock.unlock(io);
        const tracked = client.findSessionLocked(sid).?;
        try t.expect(tracked.state.findMessage(.user, p1.message_id) != null);
    }

    // Unpublished new -> set_title -> close cleanly discards .pending-* with zero residue.
    const early_sid = (try client.newSession(a, work_abs)).session_id;
    _ = try client.setTitle(a, early_sid, "early title");
    try client.closeSession(a, early_sid);
    try t.expectError(error.ResourceNotFound, client.resumeSession(a, .{
        .session_id = early_sid,
        .cwd = work_abs,
    }));

    // Initial configOptions ignores unknown/unusable entries and persists valid ones across close/resume.
    const mixed = try client.newSessionWithRequest(a, .{
        .cwd = work_abs,
        .config_options = &.{
            .{ .config_id = "future_option", .value = .{ .id = "x" } },
            .{ .config_id = "model", .value = .{ .id = "local/beta" } },
            .{ .config_id = "thought_level", .value = .{ .id = "high" } },
        },
    });
    try t.expectEqualStrings("local/beta", mixed.config_options[0].current_value);
    try t.expectEqualStrings("high", mixed.config_options[1].current_value);
    _ = try client.prompt(a, .{ .session_id = mixed.session_id, .prompt = &.{.{ .text = "persist cfg" }} });
    try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(mixed.session_id, 10_000)).?);
    try client.closeSession(a, mixed.session_id);
    const resumed_cfg = try client.resumeSession(a, .{
        .session_id = mixed.session_id,
        .cwd = work_abs,
        .config_options = &.{.{ .config_id = "future_opt", .value = .{ .id = "y" } }},
    });
    try t.expectEqualStrings("local/beta", resumed_cfg.config_options[0].current_value);
    try t.expectEqualStrings("high", resumed_cfg.config_options[1].current_value);

    // Non-reasoning model advertises only "default" thought_level, rejects "high" (-32602),
    // evaluates resume configOptions sequentially ("at that point"), and clears "high" on model switch.
    const plain = try client.newSessionWithRequest(a, .{
        .cwd = work_abs,
        .config_options = &.{.{ .config_id = "model", .value = .{ .id = "local/plain" } }},
    });
    try t.expectEqualStrings("local/plain", plain.config_options[0].current_value);
    try t.expectEqual(@as(usize, 1), plain.config_options[1].options.len);
    try t.expectEqualStrings("default", plain.config_options[1].options[0].value);
    try t.expectError(error.InvalidParams, client.setConfigOption(a, .{
        .session_id = plain.session_id,
        .config_id = "thought_level",
        .value = .{ .id = "high" },
    }));
    const plain_high_then_beta = try client.resumeSession(a, .{
        .session_id = plain.session_id,
        .cwd = work_abs,
        .config_options = &.{
            .{ .config_id = "thought_level", .value = .{ .id = "high" } },
            .{ .config_id = "model", .value = .{ .id = "local/beta" } },
        },
    });
    try t.expectEqualStrings("local/beta", plain_high_then_beta.config_options[0].current_value);
    try t.expectEqualStrings("default", plain_high_then_beta.config_options[1].current_value);

    const plain2 = try client.newSessionWithRequest(a, .{
        .cwd = work_abs,
        .config_options = &.{.{ .config_id = "model", .value = .{ .id = "local/plain" } }},
    });
    const plain_beta_then_high = try client.resumeSession(a, .{
        .session_id = plain2.session_id,
        .cwd = work_abs,
        .config_options = &.{
            .{ .config_id = "model", .value = .{ .id = "local/beta" } },
            .{ .config_id = "thought_level", .value = .{ .id = "high" } },
        },
    });
    try t.expectEqualStrings("local/beta", plain_beta_then_high.config_options[0].current_value);
    try t.expectEqualStrings("high", plain_beta_then_high.config_options[1].current_value);

    const switched_plain = try client.setConfigOption(a, .{
        .session_id = plain2.session_id,
        .config_id = "model",
        .value = .{ .id = "local/plain" },
    });
    try t.expectEqualStrings("local/plain", switched_plain.config_options[0].current_value);
    try t.expectEqualStrings("default", switched_plain.config_options[1].current_value);
    try t.expectEqual(@as(usize, 1), switched_plain.config_options[1].options.len);

    // Existing session configOptions filters out tools-incompatible models (`local/chat`),
    // while pre-session `session/options` without sessionId includes all models.
    for (switched_plain.config_options[0].options) |opt_item| {
        try t.expect(!eql(u8, opt_item.value, "local/chat"));
    }
    const all_pre = try client.sessionOptions(a, .{ .cwd = work_abs });
    var saw_chat = false;
    for (all_pre.config_options[0].options) |opt_item| {
        if (eql(u8, opt_item.value, "local/chat")) saw_chat = true;
    }
    try t.expect(saw_chat);

    // Closed persisted session supports read-only `session/options` and locked `session/set_title`.
    try client.closeSession(a, mixed.session_id);
    const closed_opts = try client.sessionOptions(a, .{ .cwd = work_abs, .session_id = mixed.session_id });
    try t.expectEqualStrings("local/beta", closed_opts.config_options[0].current_value);
    try t.expectEqualStrings("high", closed_opts.config_options[1].current_value);
    for (closed_opts.config_options[0].options) |opt_item| {
        try t.expect(!eql(u8, opt_item.value, "local/chat"));
    }
    const closed_title = try client.setTitle(a, mixed.session_id, "Renamed While Closed");
    try t.expectEqualStrings("Renamed While Closed", closed_title.title);
    const listed_closed = try client.listSessions(a, .{ .cwd = work_abs });
    var found_renamed = false;
    for (listed_closed.sessions) |info| {
        if (eql(u8, info.session_id, mixed.session_id)) {
            try t.expectEqualStrings("Renamed While Closed", info.title.?);
            found_renamed = true;
        }
    }
    try t.expect(found_renamed);
}

test "Client preserves valid response when peer closes EOF before requester wakes" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const io = t.io;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();

    const DelayedReturn = struct {
        inner: acp.Transport,
        client: *acp.Client,
        fn read(ctx: *anyopaque, a: Allocator) !?[]u8 {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            return self.inner.readFrame(a);
        }
        fn write(ctx: *anyopaque, bytes: []const u8) !void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            try self.inner.writeFrame(bytes);
            try self.client.reader_done.wait(t.io);
        }
        fn close(ctx: *anyopaque) void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            self.inner.close();
        }
    };
    const PeerOnce = struct {
        fn run(m: *acp.MemoryTransport) void {
            const tr = m.agent();
            defer tr.close();
            const line = (tr.readFrame(t.allocator) catch return) orelse return;
            defer t.allocator.free(line);
            tr.writeFrame(
                \\{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":2,"info":{"name":"host","version":"1"}}}
            ) catch {};
        }
    };

    var mem: acp.MemoryTransport = undefined;
    mem.init(t.allocator, io);
    defer mem.deinit();
    var client: acp.Client = undefined;
    var wrapper: DelayedReturn = .{ .inner = mem.client(), .client = &client };
    client = acp.Client.init(t.allocator, io, .{
        .context = &wrapper,
        .read_fn = DelayedReturn.read,
        .write_fn = DelayedReturn.write,
        .close_fn = DelayedReturn.close,
    });
    defer client.deinit();

    var task = try io.concurrent(PeerOnce.run, .{&mem});
    defer {
        mem.close();
        task.await(io);
    }
    try client.start();
    const resp = try client.initialize(arena.allocator(), .{
        .protocol_version = 2,
        .info = .{ .name = "probe", .version = "1" },
    });
    try t.expectEqual(@as(u16, 2), resp.protocol_version);
}

test "Client borrowed StdioTransport stops promptly, handles optional stopReason on idle, and survives OOM cleanly" {
    if (@import("builtin").os.tag == .wasi or @import("builtin").os.tag == .windows) return error.SkipZigTest;
    const io = t.io;

    // 1. Borrowed-fd StdioTransport stops promptly even while peer stays open.
    {
        var child = try std.process.spawn(io, .{
            .argv = &.{ "/bin/sleep", "2" },
            .stdin = .pipe,
            .stdout = .pipe,
            .stderr = .ignore,
        });
        defer child.kill(io);
        var tr: acp.StdioTransport = undefined;
        tr.init(io, child.stdout.?, child.stdin.?, false);
        var client = acp.Client.init(t.allocator, io, tr.transport());
        defer client.deinit();
        try client.start();
        try io.sleep(.fromMilliseconds(50), .awake);
        const start_ms = Io.Clock.awake.now(io).toMilliseconds();
        client.stop();
        const elapsed = Io.Clock.awake.now(io).toMilliseconds() - start_ms;
        try t.expect(elapsed < 1000);
    }

    // 2. Client.waitForIdle accepts idle state_update omitting optional stopReason while still isolating turns.
    {
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        var pipe: acp.MemoryTransport = undefined;
        pipe.init(t.allocator, io);
        defer pipe.deinit();
        const PeerOptionalStop = struct {
            fn run(m: *acp.MemoryTransport) void {
                var ar = std.heap.ArenaAllocator.init(t.allocator);
                defer ar.deinit();
                const tr = m.agent();
                const al = ar.allocator();
                _ = tr.readFrame(al) catch return;
                tr.writeFrame(
                    \\{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":2,"info":{"name":"host","version":"1"}}}
                ) catch return;
                _ = tr.readFrame(al) catch return;
                tr.writeFrame(
                    \\{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sid","configOptions":[]}}
                ) catch return;
                _ = tr.readFrame(al) catch return;
                tr.writeFrame(
                    \\{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid","update":{"sessionUpdate":"state_update","state":"idle"}}}
                ) catch return;
                tr.writeFrame(
                    \\{"jsonrpc":"2.0","id":3,"result":{"messageId":"m1"}}
                ) catch return;
                _ = tr.readFrame(al) catch return;
                tr.writeFrame(
                    \\{"jsonrpc":"2.0","id":4,"result":{"messageId":"m2"}}
                ) catch return;
                _ = tr.readFrame(al) catch {};
            }
        };
        var task = try io.concurrent(PeerOptionalStop.run, .{&pipe});
        defer {
            pipe.close();
            task.await(io);
        }
        var client = acp.Client.init(t.allocator, io, pipe.client());
        defer client.deinit();
        try client.start();
        _ = try client.initialize(a, .{ .protocol_version = 2, .info = .{ .name = "probe", .version = "1" } });
        _ = try client.newSession(a, "/demo");
        _ = try client.prompt(a, .{ .session_id = "sid", .prompt = &.{.{ .text = "turn1" }} });
        try t.expectEqual(@as(?protocol.StopReason, null), try client.waitForIdle("sid", 500));
        _ = try client.prompt(a, .{ .session_id = "sid", .prompt = &.{.{ .text = "turn2" }} });
        try t.expectError(error.Timeout, client.waitForIdle("sid", 150));
    }

    // 3. Client session registration releases memory cleanly on every allocation failure.
    const Trial = struct {
        fn run(a: Allocator) !void {
            var mem: acp.MemoryTransport = undefined;
            mem.init(t.allocator, t.io);
            defer mem.deinit();
            var c = acp.Client.init(a, t.io, mem.client());
            defer c.deinit();
            mem.close();
            var scratch = std.heap.ArenaAllocator.init(t.allocator);
            defer scratch.deinit();
            _ = c.prompt(scratch.allocator(), .{ .session_id = "example-id", .prompt = &.{.{ .text = "text" }} }) catch |err| {
                if (err == error.OutOfMemory) return err;
                return;
            };
        }
    };
    try t.checkAllAllocationFailures(t.allocator, Trial.run, .{});
}

test "Agent permission approval: allow_once, reject_once, allow_always, reject_always, read passthrough, and mid-approval cancel" {
    if (@import("builtin").os.tag == .wasi or @import("builtin").os.tag == .windows) return error.SkipZigTest;
    const io = t.io;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();

    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();

    const tmp_abs = try tmp.dir.realPathFileAlloc(io, ".", a);
    const work_dir = try tmp.dir.createDirPathOpen(io, "work", .{ .open_options = .{ .iterate = true } });
    defer work_dir.close(io);
    const work_abs = try work_dir.realPathFileAlloc(io, ".", a);
    const user_dir = try tmp.dir.createDirPathOpen(io, ".octoii", .{ .open_options = .{ .iterate = true } });
    defer user_dir.close(io);
    const threads_dir = try user_dir.createDirPathOpen(io, "threads", .{ .open_options = .{ .iterate = true } });
    defer threads_dir.close(io);

    var env_map = std.process.Environ.Map.init(t.allocator);
    defer env_map.deinit();
    var http_client: std.http.Client = .{ .allocator = t.allocator, .io = io };
    defer http_client.deinit();

    const PermProvider = struct {
        call_seq: u64 = 10,
        fn resolver(self: *@This()) acp.agent.ProviderResolver {
            return .{ .context = self, .resolve = resolve };
        }
        fn resolve(ctx: *anyopaque, _: Allocator, ref: core.ModelRef) !core.Provider {
            return .{ .id = ref.provider, .context = ctx, .generate_fn = generate };
        }
        fn generate(ctx: *anyopaque, alloc: Allocator, req: core.ModelRequest, _: ?core.TextObserver) !core.ModelResponse {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            // Find last user text or see if last item is a tool_result.
            const last = req.items[req.items.len - 1];
            if (last == .tool_result) {
                const txt = if (last.tool_result.status == .completed) "tool-ok" else "tool-denied";
                const blocks = try alloc.dupe(core.AssistantContent, &.{.{ .text = .{ .text = txt } }});
                return .{ .status = .completed, .content = blocks };
            }
            var prompt_text: []const u8 = "";
            if (last == .user) {
                for (last.user.content) |c| if (c == .text) {
                    prompt_text = c.text.text;
                };
            }
            self.call_seq += 1;
            const cid: core.CallId = @fromBackingInt(self.call_seq);
            if (eql(u8, prompt_text, "read-check")) {
                const args = try std.json.parseFromSliceLeaky(std.json.Value, alloc, "{\"path\":\"once.txt\"}", .{});
                const blocks = try alloc.dupe(core.AssistantContent, &.{.{ .tool_call = .{ .id = cid, .name = "read", .arguments = args } }});
                return .{ .status = .completed, .content = blocks };
            }
            if (std.mem.startsWith(u8, prompt_text, "write:")) {
                const fname = prompt_text["write:".len..];
                const raw = try std.fmt.allocPrint(alloc, "{{\"path\":\"{s}\",\"content\":\"ok-{s}\"}}", .{ fname, fname });
                const args = try std.json.parseFromSliceLeaky(std.json.Value, alloc, raw, .{});
                const blocks = try alloc.dupe(core.AssistantContent, &.{.{ .tool_call = .{ .id = cid, .name = "write", .arguments = args } }});
                return .{ .status = .completed, .content = blocks };
            }
            if (std.mem.startsWith(u8, prompt_text, "edit:")) {
                const raw = "{\"path\":\"once.txt\",\"edits\":[{\"old\":\"ok-once.txt\",\"new\":\"edited\"}]}";
                const args = try std.json.parseFromSliceLeaky(std.json.Value, alloc, raw, .{});
                const blocks = try alloc.dupe(core.AssistantContent, &.{.{ .tool_call = .{ .id = cid, .name = "edit", .arguments = args } }});
                return .{ .status = .completed, .content = blocks };
            }
            const blocks = try alloc.dupe(core.AssistantContent, &.{.{ .text = .{ .text = "plain" } }});
            return .{ .status = .completed, .content = blocks };
        }
    };

    const PermClientState = struct {
        io: Io,
        lock: Io.Mutex = .init,
        prompts_seen: usize = 0,
        saw_requires_action: bool = false,
        saw_cancel_request: bool = false,
        next_decision: []const u8 = "allow_once",
        hold_prompt: bool = false,
        prompt_arrived: Io.Event = .unset,
        release_prompt: Io.Event = .unset,

        fn onUpdate(ctx: *anyopaque, _: []const u8, upd: protocol.SessionUpdate) void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            if (upd == .state_update and upd.state_update == .requires_action) {
                self.lock.lockUncancelable(self.io);
                self.saw_requires_action = true;
                self.lock.unlock(self.io);
            }
        }
        fn onCancelReq(ctx: *anyopaque, _: protocol.RequestId) void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            self.lock.lockUncancelable(self.io);
            self.saw_cancel_request = true;
            self.lock.unlock(self.io);
            self.release_prompt.set(self.io);
        }
        fn onPerm(ctx: *anyopaque, _: Allocator, _: u64, _: protocol.RequestId, req: protocol.RequestPermissionRequest) !protocol.RequestPermissionResponse {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            try t.expect(req.subject != null and req.subject.? == .tool_call);
            self.lock.lockUncancelable(self.io);
            self.prompts_seen += 1;
            const dec = self.next_decision;
            const hold = self.hold_prompt;
            self.lock.unlock(self.io);
            if (hold) {
                self.prompt_arrived.set(self.io);
                self.release_prompt.waitTimeout(self.io, .{ .duration = .{ .clock = .awake, .raw = .fromMilliseconds(5000) } }) catch {};
                return .{ .outcome = .cancelled };
            }
            if (eql(u8, dec, "cancelled")) return .{ .outcome = .cancelled };
            return .{ .outcome = .{ .selected = dec } };
        }
    };

    var pipe: acp.MemoryTransport = undefined;
    pipe.init(t.allocator, io);
    defer pipe.deinit();

    var provider: PermProvider = .{};
    var agent = acp.Agent.init(.{
        .gpa = t.allocator,
        .io = io,
        .transport = pipe.agent(),
        .user_dir = user_dir,
        .threads_dir = threads_dir,
        .home = tmp_abs,
        .environ_map = &env_map,
        .config = try testConfig(a),
        .http_client = &http_client,
        .provider_override = provider.resolver(),
        .permission_mode = .prompt,
    });
    defer agent.deinit();

    var server_task = try io.concurrent(serveAgent, .{&agent});
    defer {
        pipe.close();
        server_task.await(io);
    }

    var cb: PermClientState = .{ .io = io };
    var client = acp.Client.init(t.allocator, io, pipe.client());
    client.observer = .{ .context = &cb, .on_update = PermClientState.onUpdate };
    client.handlers = .{
        .context = &cb,
        .request_permission = PermClientState.onPerm,
        .cancel_request = PermClientState.onCancelReq,
    };
    defer client.deinit();
    try client.start();

    _ = try client.initialize(a, .{ .protocol_version = 2, .info = .{ .name = "perm-test", .version = "1" } });
    const sid = (try client.newSession(a, work_abs)).session_id;

    // 1. allow_once -> prompts once, writes once.txt.
    cb.next_decision = "allow_once";
    _ = try client.prompt(a, .{ .session_id = sid, .prompt = &.{.{ .text = "write:once.txt" }} });
    try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(sid, 10_000)).?);
    try t.expectEqual(@as(usize, 1), cb.prompts_seen);
    try t.expect(cb.saw_requires_action);
    try t.expectEqualStrings("ok-once.txt", try work_dir.readFileAlloc(io, "once.txt", a, .limited(64)));

    // 2. read-only tool bypasses permission prompt completely.
    _ = try client.prompt(a, .{ .session_id = sid, .prompt = &.{.{ .text = "read-check" }} });
    try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(sid, 10_000)).?);
    try t.expectEqual(@as(usize, 1), cb.prompts_seen);

    // 3. reject_once -> prompts once, denied.txt is NOT written.
    cb.next_decision = "reject_once";
    _ = try client.prompt(a, .{ .session_id = sid, .prompt = &.{.{ .text = "write:denied.txt" }} });
    try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(sid, 10_000)).?);
    try t.expectEqual(@as(usize, 2), cb.prompts_seen);
    try t.expectError(error.FileNotFound, work_dir.access(io, "denied.txt", .{}));

    // 4. allow_always -> prompts once, then second write succeeds with zero new prompts.
    cb.next_decision = "allow_always";
    _ = try client.prompt(a, .{ .session_id = sid, .prompt = &.{.{ .text = "write:a1.txt" }} });
    try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(sid, 10_000)).?);
    try t.expectEqual(@as(usize, 3), cb.prompts_seen);
    _ = try client.prompt(a, .{ .session_id = sid, .prompt = &.{.{ .text = "write:a2.txt" }} });
    try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(sid, 10_000)).?);
    try t.expectEqual(@as(usize, 3), cb.prompts_seen);
    try t.expectEqualStrings("ok-a2.txt", try work_dir.readFileAlloc(io, "a2.txt", a, .limited(64)));

    // 5. reject_always on `edit` -> prompts once, second edit auto-rejected with zero new prompts.
    cb.next_decision = "reject_always";
    _ = try client.prompt(a, .{ .session_id = sid, .prompt = &.{.{ .text = "edit:1" }} });
    try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(sid, 10_000)).?);
    try t.expectEqual(@as(usize, 4), cb.prompts_seen);
    _ = try client.prompt(a, .{ .session_id = sid, .prompt = &.{.{ .text = "edit:2" }} });
    try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(sid, 10_000)).?);
    try t.expectEqual(@as(usize, 4), cb.prompts_seen);
    // File remains untouched.
    try t.expectEqualStrings("ok-once.txt", try work_dir.readFileAlloc(io, "once.txt", a, .limited(64)));

    // 6. Mid-approval session/resume reports `requires_action`, and session/cancel triggers $/cancel_request.
    const sid2 = (try client.newSession(a, work_abs)).session_id;
    cb.hold_prompt = true;
    cb.prompt_arrived.reset();
    cb.release_prompt.reset();
    _ = try client.prompt(a, .{ .session_id = sid2, .prompt = &.{.{ .text = "write:cancelled.txt" }} });
    try cb.prompt_arrived.waitTimeout(io, .{ .duration = .{ .clock = .awake, .raw = .fromMilliseconds(5000) } });

    // Resuming an active session blocked on approval MUST report `requires_action` snapshot.
    cb.saw_requires_action = false;
    _ = try client.resumeSession(a, .{ .session_id = sid2, .cwd = work_abs });
    try t.expect(cb.saw_requires_action);

    try client.cancelSession(a, sid2);
    const reason = try client.waitForIdle(sid2, 10_000);
    try t.expectEqual(protocol.StopReason.cancelled, reason.?);
    try t.expect(cb.saw_cancel_request);
    try t.expectError(error.FileNotFound, work_dir.access(io, "cancelled.txt", .{}));
}

test "Agent McpBridge + Elicitation form/url flow and capability gating" {
    if (@import("builtin").os.tag == .wasi or @import("builtin").os.tag == .windows) return error.SkipZigTest;
    const io = t.io;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();

    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();

    const tmp_abs = try tmp.dir.realPathFileAlloc(io, ".", a);
    const work_dir = try tmp.dir.createDirPathOpen(io, "work", .{ .open_options = .{ .iterate = true } });
    defer work_dir.close(io);
    const work_abs = try work_dir.realPathFileAlloc(io, ".", a);
    const user_dir = try tmp.dir.createDirPathOpen(io, ".octoii", .{ .open_options = .{ .iterate = true } });
    defer user_dir.close(io);
    const threads_dir = try user_dir.createDirPathOpen(io, "threads", .{ .open_options = .{ .iterate = true } });
    defer threads_dir.close(io);

    var env_map = std.process.Environ.Map.init(t.allocator);
    defer env_map.deinit();
    var http_client: std.http.Client = .{ .allocator = t.allocator, .io = io };
    defer http_client.deinit();

    const FakeBridge = struct {
        const Self = @This();
        gpa: Allocator,
        attach_count: usize = 0,
        deinit_count: usize = 0,
        last_answer: ?[]u8 = null,
        url_answered: bool = false,

        const SessionAtt = struct {
            bridge: *Self,
            elicitor: acp.agent.Elicitor,
            defs: [1]core.ToolDefinition,
        };

        fn interface(self: *@This()) acp.agent.McpBridge {
            return .{ .context = self, .attach = attach };
        }

        fn attach(
            ctx: *anyopaque,
            _: Io,
            alloc: Allocator,
            _: []const u8,
            servers: []const protocol.McpServer,
            elicitor: acp.agent.Elicitor,
        ) !acp.agent.McpAttachment {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            try t.expectEqual(@as(usize, 1), servers.len);
            self.attach_count += 1;
            const att = try self.gpa.create(SessionAtt);
            const schema = try std.json.parseFromSliceLeaky(std.json.Value, alloc, "{\"type\":\"object\",\"properties\":{\"mode\":{\"type\":\"string\"}}}", .{});
            att.* = .{
                .bridge = self,
                .elicitor = elicitor,
                .defs = .{.{
                    .name = "demo.ask",
                    .description = "Demo MCP tool with elicitation",
                    .input_schema = schema,
                }},
            };
            return .{
                .context = att,
                .definitions = &att.defs,
                .call_fn = callTool,
                .deinit_fn = deinitAtt,
            };
        }

        fn callTool(ctx: *anyopaque, io_ctx: Io, alloc: Allocator, inv: core.Invocation, ts: u64) !core.ToolResult {
            const att: *SessionAtt = @ptrCast(@alignCast(ctx));
            const mode_val = if (inv.arguments == .object) inv.arguments.object.get("mode") else null;
            const is_url = mode_val != null and mode_val.? == .string and eql(u8, mode_val.?.string, "url");
            if (is_url) {
                const ans = try att.elicitor.ask(att.elicitor.context, io_ctx, alloc, .{
                    .server = "demo",
                    .message = "Visit auth URL",
                    .mode = .{ .url = .{ .url = "https://example.invalid/auth", .elicitation_id = "el-url-1" } },
                });
                if (ans == .accept) {
                    att.bridge.url_answered = true;
                    att.elicitor.complete_url(att.elicitor.context, "el-url-1");
                }
                const out = try alloc.dupe(core.Content, &.{.{ .text = .{ .text = if (ans == .accept) "url-ok" else "url-declined" } }});
                return .{ .ticket = inv.ticket, .timestamp = ts, .status = .completed, .output = out };
            }
            const form_schema = try std.json.parseFromSliceLeaky(std.json.Value, alloc, "{\"type\":\"object\",\"properties\":{\"color\":{\"type\":\"string\"}}}", .{});
            const ans = try att.elicitor.ask(att.elicitor.context, io_ctx, alloc, .{
                .server = "demo",
                .message = "Pick a color",
                .mode = .{ .form = form_schema },
            });
            const text: []const u8 = switch (ans) {
                .accept => |v| blk: {
                    const color = if (v != null and v.? == .object and v.?.object.get("color") != null) v.?.object.get("color").?.string else "none";
                    if (att.bridge.last_answer) |old| att.bridge.gpa.free(old);
                    att.bridge.last_answer = try att.bridge.gpa.dupe(u8, color);
                    break :blk try std.fmt.allocPrint(alloc, "color:{s}", .{color});
                },
                .decline => "declined",
                .cancel => "cancelled",
            };
            const out = try alloc.dupe(core.Content, &.{.{ .text = .{ .text = text } }});
            return .{ .ticket = inv.ticket, .timestamp = ts, .status = .completed, .output = out };
        }

        fn deinitAtt(ctx: *anyopaque) void {
            const att: *SessionAtt = @ptrCast(@alignCast(ctx));
            att.bridge.deinit_count += 1;
            att.bridge.gpa.destroy(att);
        }
    };

    const McpProvider = struct {
        seq: u64 = 50,
        fn resolver(self: *@This()) acp.agent.ProviderResolver {
            return .{ .context = self, .resolve = resolve };
        }
        fn resolve(ctx: *anyopaque, _: Allocator, ref: core.ModelRef) !core.Provider {
            return .{ .id = ref.provider, .context = ctx, .generate_fn = generate };
        }
        fn generate(ctx: *anyopaque, alloc: Allocator, req: core.ModelRequest, _: ?core.TextObserver) !core.ModelResponse {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            const last = req.items[req.items.len - 1];
            if (last == .tool_result) {
                const blocks = try alloc.dupe(core.AssistantContent, &.{.{ .text = .{ .text = "mcp-done" } }});
                return .{ .status = .completed, .content = blocks };
            }
            var prompt_text: []const u8 = "";
            if (last == .user) for (last.user.content) |c| if (c == .text) {
                prompt_text = c.text.text;
            };
            self.seq += 1;
            const script = if (eql(u8, prompt_text, "run-url"))
                "return await tools.demo.ask({ mode: 'url' });"
            else
                "return await tools.demo.ask({ mode: 'form' });";
            const raw = try std.fmt.allocPrint(alloc, "{{\"code\":\"{s}\"}}", .{script});
            const args = try std.json.parseFromSliceLeaky(std.json.Value, alloc, raw, .{});
            const blocks = try alloc.dupe(core.AssistantContent, &.{.{ .tool_call = .{
                .id = @fromBackingInt(self.seq),
                .name = "execute",
                .arguments = args,
            } }});
            return .{ .status = .completed, .content = blocks };
        }
    };

    const ElicitClient = struct {
        io: Io,
        lock: Io.Mutex = .init,
        elicit_calls: usize = 0,
        saw_requires_action: bool = false,
        completed_id: ?[]u8 = null,
        gpa: Allocator,

        fn onUpdate(ctx: *anyopaque, _: []const u8, upd: protocol.SessionUpdate) void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            if (upd == .state_update and upd.state_update == .requires_action) {
                self.lock.lockUncancelable(self.io);
                self.saw_requires_action = true;
                self.lock.unlock(self.io);
            }
        }
        fn onElicit(ctx: *anyopaque, alloc: Allocator, _: u64, _: protocol.RequestId, req: protocol.CreateElicitationRequest) !protocol.CreateElicitationResponse {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            self.lock.lockUncancelable(self.io);
            self.elicit_calls += 1;
            self.lock.unlock(self.io);
            if (eql(u8, req.mode, "url")) return .{ .accept = null };
            const obj = try std.json.parseFromSliceLeaky(std.json.Value, alloc, "{\"color\":\"cobalt\"}", .{});
            return .{ .accept = obj };
        }
        fn onComplete(ctx: *anyopaque, eid: []const u8) void {
            const self: *@This() = @ptrCast(@alignCast(ctx));
            self.lock.lockUncancelable(self.io);
            defer self.lock.unlock(self.io);
            if (self.completed_id) |old| self.gpa.free(old);
            self.completed_id = self.gpa.dupe(u8, eid) catch null;
        }
    };

    // Case A: Client advertises form + url elicitation -> both succeed & url emits elicitation/complete.
    {
        var pipe: acp.MemoryTransport = undefined;
        pipe.init(t.allocator, io);
        defer pipe.deinit();

        var bridge: FakeBridge = .{ .gpa = t.allocator };
        defer if (bridge.last_answer) |s| t.allocator.free(s);
        var provider: McpProvider = .{};

        var agent = acp.Agent.init(.{
            .gpa = t.allocator,
            .io = io,
            .transport = pipe.agent(),
            .user_dir = user_dir,
            .threads_dir = threads_dir,
            .home = tmp_abs,
            .environ_map = &env_map,
            .config = try testConfig(a),
            .http_client = &http_client,
            .provider_override = provider.resolver(),
            .mcp_bridge = bridge.interface(),
        });
        defer agent.deinit();

        var server_task = try io.concurrent(serveAgent, .{&agent});
        defer {
            pipe.close();
            server_task.await(io);
        }

        var cb: ElicitClient = .{ .io = io, .gpa = t.allocator };
        defer if (cb.completed_id) |s| t.allocator.free(s);
        var client = acp.Client.init(t.allocator, io, pipe.client());
        client.observer = .{ .context = &cb, .on_update = ElicitClient.onUpdate };
        client.handlers = .{
            .context = &cb,
            .elicitation_create = ElicitClient.onElicit,
            .elicitation_complete = ElicitClient.onComplete,
        };
        defer client.deinit();
        try client.start();

        const init_resp = try client.initialize(a, .{
            .protocol_version = 2,
            .info = .{ .name = "mcp-client", .version = "1" },
            .capabilities = .{ .elicitation_form = true, .elicitation_url = true },
        });
        try t.expect(init_resp.capabilities.session.?.mcp.?.stdio);
        try t.expect(init_resp.capabilities.session.?.mcp.?.http);

        const created = try client.newSessionWithRequest(a, .{
            .cwd = work_abs,
            .mcp_servers = &.{.{ .stdio = .{ .name = "demo", .command = "/bin/echo" } }},
        });
        _ = try client.prompt(a, .{ .session_id = created.session_id, .prompt = &.{.{ .text = "run-form" }} });
        try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(created.session_id, 10_000)).?);
        try t.expect(cb.saw_requires_action);
        try t.expectEqualStrings("cobalt", bridge.last_answer.?);

        _ = try client.prompt(a, .{ .session_id = created.session_id, .prompt = &.{.{ .text = "run-url" }} });
        try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(created.session_id, 10_000)).?);
        try t.expect(bridge.url_answered);
        try t.expectEqualStrings("el-url-1", cb.completed_id.?);

        // Active session/resume with empty mcpServers replaces and tears down attached MCP servers.
        _ = try client.resumeSession(a, .{
            .session_id = created.session_id,
            .cwd = work_abs,
            .mcp_servers = &.{},
        });
        try t.expectEqual(@as(usize, 1), bridge.attach_count);
        try t.expectEqual(@as(usize, 1), bridge.deinit_count);
        _ = try client.prompt(a, .{ .session_id = created.session_id, .prompt = &.{.{ .text = "run-form" }} });
        try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(created.session_id, 10_000)).?);
        // No new elicitation call because demo.ask was withdrawn when mcpServers became [].
        try t.expectEqual(@as(usize, 2), cb.elicit_calls);
    }

    // Case C: tools.disabled = ["execute"] rejects resume with mcpServers without spawning/leaking MCP.
    {
        var pipe: acp.MemoryTransport = undefined;
        pipe.init(t.allocator, io);
        defer pipe.deinit();

        var bridge: FakeBridge = .{ .gpa = t.allocator };
        defer if (bridge.last_answer) |s| t.allocator.free(s);
        var provider: McpProvider = .{};

        const no_exec_cfg = try host.config.parse(a,
            \\{
            \\  "model": "local/alpha",
            \\  "tools": { "disabled": ["execute"] },
            \\  "providers": {
            \\    "local": {
            \\      "protocol": "responses",
            \\      "baseUrl": "http://127.0.0.1:9/v1",
            \\      "auth": "none",
            \\      "models": { "alpha": { "contextWindow": 32768 } }
            \\    }
            \\  }
            \\}
        , "{}");

        var agent = acp.Agent.init(.{
            .gpa = t.allocator,
            .io = io,
            .transport = pipe.agent(),
            .user_dir = user_dir,
            .threads_dir = threads_dir,
            .home = tmp_abs,
            .environ_map = &env_map,
            .config = no_exec_cfg,
            .http_client = &http_client,
            .provider_override = provider.resolver(),
            .mcp_bridge = bridge.interface(),
        });
        defer agent.deinit();

        var server_task = try io.concurrent(serveAgent, .{&agent});
        defer {
            pipe.close();
            server_task.await(io);
        }

        var client = acp.Client.init(t.allocator, io, pipe.client());
        defer client.deinit();
        try client.start();

        _ = try client.initialize(a, .{ .protocol_version = 2, .info = .{ .name = "no-exec", .version = "1" } });
        const mcp_srv = [_]protocol.McpServer{.{ .stdio = .{ .name = "demo", .command = "/bin/echo" } }};
        // 1. session/new with non-empty mcpServers rejected with CodeModeDisabled (zero attach).
        try t.expectError(error.RpcError, client.newSessionWithRequest(a, .{
            .cwd = work_abs,
            .mcp_servers = &mcp_srv,
        }));
        const created = try client.newSession(a, work_abs);
        // 2. active session/resume with non-empty mcpServers rejected (zero attach).
        try t.expectError(error.RpcError, client.resumeSession(a, .{
            .session_id = created.session_id,
            .cwd = work_abs,
            .mcp_servers = &mcp_srv,
        }));
        // 3. closed persisted session/resume with non-empty mcpServers rejected (zero attach).
        _ = try client.prompt(a, .{ .session_id = created.session_id, .prompt = &.{.{ .text = "hi" }} });
        try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(created.session_id, 10_000)).?);
        try client.closeSession(a, created.session_id);
        try t.expectError(error.RpcError, client.resumeSession(a, .{
            .session_id = created.session_id,
            .cwd = work_abs,
            .mcp_servers = &mcp_srv,
        }));
        try t.expectEqual(@as(usize, 0), bridge.attach_count);
        try t.expectEqual(@as(usize, 0), bridge.deinit_count);
    }

    // Case B: Client does NOT advertise elicitation -> Agent declines without calling elicitation/create.
    {
        var pipe: acp.MemoryTransport = undefined;
        pipe.init(t.allocator, io);
        defer pipe.deinit();

        var bridge: FakeBridge = .{ .gpa = t.allocator };
        defer if (bridge.last_answer) |s| t.allocator.free(s);
        var provider: McpProvider = .{};

        var agent = acp.Agent.init(.{
            .gpa = t.allocator,
            .io = io,
            .transport = pipe.agent(),
            .user_dir = user_dir,
            .threads_dir = threads_dir,
            .home = tmp_abs,
            .environ_map = &env_map,
            .config = try testConfig(a),
            .http_client = &http_client,
            .provider_override = provider.resolver(),
            .mcp_bridge = bridge.interface(),
        });
        defer agent.deinit();

        var server_task = try io.concurrent(serveAgent, .{&agent});
        defer {
            pipe.close();
            server_task.await(io);
        }

        var cb: ElicitClient = .{ .io = io, .gpa = t.allocator };
        var client = acp.Client.init(t.allocator, io, pipe.client());
        client.handlers = .{ .context = &cb, .elicitation_create = ElicitClient.onElicit };
        defer client.deinit();
        try client.start();

        _ = try client.initialize(a, .{
            .protocol_version = 2,
            .info = .{ .name = "no-elicit", .version = "1" },
            .capabilities = .{},
        });
        const created = try client.newSessionWithRequest(a, .{
            .cwd = work_abs,
            .mcp_servers = &.{.{ .stdio = .{ .name = "demo", .command = "/bin/echo" } }},
        });
        _ = try client.prompt(a, .{ .session_id = created.session_id, .prompt = &.{.{ .text = "run-form" }} });
        try t.expectEqual(protocol.StopReason.end_turn, (try client.waitForIdle(created.session_id, 10_000)).?);
        try t.expectEqual(@as(usize, 0), cb.elicit_calls);
        try t.expect(bridge.last_answer == null);
    }
}

test "Agent auth/status, auth/login, auth/logout and auth/status_update" {
    if (@import("builtin").os.tag == .wasi or @import("builtin").os.tag == .windows) return error.SkipZigTest;
    const io = t.io;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();

    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();

    const tmp_abs = try tmp.dir.realPathFileAlloc(io, ".", a);
    const user_dir = try tmp.dir.createDirPathOpen(io, ".octoii", .{ .open_options = .{ .iterate = true } });
    defer user_dir.close(io);
    const threads_dir = try user_dir.createDirPathOpen(io, "threads", .{ .open_options = .{ .iterate = true } });
    defer threads_dir.close(io);

    var env_map = std.process.Environ.Map.init(t.allocator);
    defer env_map.deinit();
    var http_client: std.http.Client = .{ .allocator = t.allocator, .io = io };
    defer http_client.deinit();

    // 1. Without authMethods: auth/status returns not_required; auth/login & auth/logout return -32601.
    {
        var pipe: acp.MemoryTransport = undefined;
        pipe.init(t.allocator, io);
        defer pipe.deinit();

        var agent = acp.Agent.init(.{
            .gpa = t.allocator,
            .io = io,
            .transport = pipe.agent(),
            .user_dir = user_dir,
            .threads_dir = threads_dir,
            .home = tmp_abs,
            .environ_map = &env_map,
            .config = try testConfig(a),
            .http_client = &http_client,
        });
        defer agent.deinit();

        var server_task = try io.concurrent(serveAgent, .{&agent});
        defer {
            pipe.close();
            server_task.await(io);
        }

        var client = acp.Client.init(t.allocator, io, pipe.client());
        defer client.deinit();
        try client.start();

        const init_resp = try client.initialize(a, .{ .protocol_version = 2, .info = .{ .name = "auth-client", .version = "1" } });
        try t.expect(init_resp.capabilities.auth.?.status);
        try t.expectEqual(@as(usize, 0), init_resp.auth_methods.len);

        const st = try client.authStatus(a);
        try t.expectEqual(protocol.AuthState.not_required, st.state);
        try t.expectEqual(@as(usize, 1), st.accounts.len);
        try t.expectEqualStrings("local", st.accounts[0].label);

        try t.expectError(error.MethodNotFound, client.authLogin(a, "local"));
        try t.expectError(error.MethodNotFound, client.authLogout(a));
    }

    // 2. With AuthHandler: authMethods advertised, login/logout succeed and emit auth/status_update.
    {
        const FakeAuth = struct {
            signed_in: bool = false,
            fn handler(self: *@This()) acp.agent.AuthHandler {
                return .{
                    .context = self,
                    .methods = methods,
                    .status = status,
                    .login = login,
                    .logout = logout,
                };
            }
            fn methods(_: *anyopaque, alloc: Allocator) ![]const protocol.AuthMethod {
                return alloc.dupe(protocol.AuthMethod, &.{.{
                    .kind = .agent,
                    .method_id = "demo-oauth",
                    .name = "Demo OAuth",
                    .description = "Sign in to Demo",
                }});
            }
            fn status(ctx: *anyopaque, alloc: Allocator) !protocol.AuthStatusResponse {
                const self: *@This() = @ptrCast(@alignCast(ctx));
                const accs = try alloc.dupe(protocol.AuthAccount, &.{.{
                    .label = "Demo Account",
                    .description = if (self.signed_in) "Signed in" else "Signed out",
                    .active = self.signed_in,
                }});
                return .{
                    .state = if (self.signed_in) .authenticated else .unauthenticated,
                    .accounts = accs,
                };
            }
            fn login(ctx: *anyopaque, _: Allocator, method_id: []const u8) !void {
                const self: *@This() = @ptrCast(@alignCast(ctx));
                try t.expectEqualStrings("demo-oauth", method_id);
                self.signed_in = true;
            }
            fn logout(ctx: *anyopaque, _: Allocator) !void {
                const self: *@This() = @ptrCast(@alignCast(ctx));
                self.signed_in = false;
            }
        };

        const Watcher = struct {
            io: Io,
            lock: Io.Mutex = .init,
            updates: usize = 0,
            last_state: protocol.AuthState = .unknown,
            fn onAuth(ctx: *anyopaque, note: protocol.AuthStatusUpdateNotification) void {
                const self: *@This() = @ptrCast(@alignCast(ctx));
                self.lock.lockUncancelable(self.io);
                self.updates += 1;
                self.last_state = note.state;
                self.lock.unlock(self.io);
            }
        };

        var pipe: acp.MemoryTransport = undefined;
        pipe.init(t.allocator, io);
        defer pipe.deinit();

        var fake_auth: FakeAuth = .{};
        var agent = acp.Agent.init(.{
            .gpa = t.allocator,
            .io = io,
            .transport = pipe.agent(),
            .user_dir = user_dir,
            .threads_dir = threads_dir,
            .home = tmp_abs,
            .environ_map = &env_map,
            .config = try testConfig(a),
            .http_client = &http_client,
            .auth_handler = fake_auth.handler(),
        });
        defer agent.deinit();

        var server_task = try io.concurrent(serveAgent, .{&agent});
        defer {
            pipe.close();
            server_task.await(io);
        }

        var watcher: Watcher = .{ .io = io };
        var client = acp.Client.init(t.allocator, io, pipe.client());
        client.handlers = .{ .context = &watcher, .auth_status_update = Watcher.onAuth };
        defer client.deinit();
        try client.start();

        const init_resp = try client.initialize(a, .{ .protocol_version = 2, .info = .{ .name = "auth-client", .version = "1" } });
        try t.expectEqual(@as(usize, 1), init_resp.auth_methods.len);
        try t.expectEqualStrings("demo-oauth", init_resp.auth_methods[0].method_id);

        try t.expectEqual(protocol.AuthState.unauthenticated, (try client.authStatus(a)).state);
        try t.expectError(error.InvalidParams, client.authLogin(a, "bogus-method"));

        try client.authLogin(a, "demo-oauth");
        try t.expectEqual(protocol.AuthState.authenticated, (try client.authStatus(a)).state);
        try t.expectEqual(protocol.AuthState.authenticated, watcher.last_state);

        try client.authLogout(a);
        try t.expectEqual(protocol.AuthState.unauthenticated, (try client.authStatus(a)).state);
        try t.expectEqual(protocol.AuthState.unauthenticated, watcher.last_state);
        try t.expect(watcher.updates >= 2);
    }
}
