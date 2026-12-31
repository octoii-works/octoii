//! MCP client, configuration, reload, shared-pool, grace-period and shutdown tests.
const std = @import("std");
const mcp = @import("../mcp.zig");
const config_mod = @import("config.zig");
const resources = @import("resources.zig");
const tools = @import("../tools.zig");
const OAuth = @import("../native/oauth.zig");
const Client = mcp.Client;
const Spec = config_mod.Spec;
const parse = config_mod.parse;
const json = std.json;
const A = std.mem.Allocator;
const Io = std.Io;
const V = json.Value;
const Text = []const u8;
const eq = std.mem.eql;

test "server configuration is inert and rejects ambiguous launch targets" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var client = try Client.init(a, t.allocator, t.io,
        \\{"mcpServers":{"sample":{"command":"not-started","args":["--stdio"]},"disabled":{"url":"https://example.invalid","enabled":false}}}
    );
    defer client.deinit();
    try t.expectEqual(2, client.servers.len);
    try t.expectEqual(null, client.servers[0].child);
    try t.expectEqual(0, client.definitions.len);
    for ([_][]const u8{
        \\{"mcpServers":{"sample":{"command":"demo","url":"https://example.invalid"}}}
        ,
        \\{"mcpServers":{"mcp":{"command":"demo"}}}
        ,
        \\{"mcpServers":{"execute":{"command":"demo"}}}
        ,
        \\{"mcpServers":{"sample":{"url":"https://example.invalid","headers":{"Connection":"upgrade"}}}}
        ,
    }) |bytes| try t.expectError(error.InvalidMcpConfig, Client.init(a, t.allocator, t.io, bytes));
}

test "fuzz bounded MCP documents" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            var buf: [4096]u8 = undefined;
            const bytes = buf[0..smith.slice(&buf)];
            var client = Client.initLayers(arena.allocator(), std.testing.allocator, std.testing.io, "{}", .{ .root = "/work", .bytes = bytes }) catch return;
            client.deinit();
        }
    }.check, .{});
}

test "resource helpers follow ready capabilities even for resource-only servers" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var client = try Client.init(a, t.allocator, t.io,
        \\{"mcpServers":{"docs":{"command":"offline"},"tools":{"command":"offline"}}}
    );
    defer client.deinit();
    try client.directory.ensureTotalCapacity(t.allocator, client.helpers.len);
    client.servers[1].connected = true;
    client.servers[0].resources_enabled = true;
    client.publish();
    try t.expectEqual(0, client.definitions.len);
    client.servers[0].connected = true;
    client.publish();
    try t.expectEqual(3, client.definitions.len);
    for (client.helpers) |*helper| {
        const names = resources.names(helper).items;
        try t.expectEqual(1, names.len);
        try t.expectEqualStrings("docs", names[0].string);
    }
    for ([_]Text{ "tools", "Docs", "unknown" }) |name| {
        var args: V = .{ .object = .empty };
        try args.object.put(a, "server", .{ .string = name });
        const output = try Client.call(&client, t.io, a, .{
            .ticket = .{ .id = @fromBackingInt(1) },
            .name = "mcp.list_resources",
            .arguments = args,
        }, 1);
        try t.expectEqual(.failed, output.status);
    }
    try t.expectEqual(0, client.servers[0].seq);
    try t.expectEqual(0, client.servers[1].seq);
    client.servers[0].stop();
    client.publish();
    try t.expectEqual(0, client.definitions.len);
}

test "a staged reload keeps the surviving transport and isolates changed bindings" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const original =
        \\{"mcpServers":{"a":{"command":"test","args":["one"],"env":{"X":"1","Y":"2"}},"b":{"url":"https://example.invalid","headers":{"X-Test":"first"}}}}
    ;
    const updated =
        \\{"mcpServers":{"b":{"url":"https://example.invalid","headers":{"X-Test":"second"}},"a":{"env":{"Y":"2","X":"1"},"command":"test","args":["one"]}}}
    ;
    var old = try Client.init(a, t.allocator, t.io, original);
    defer old.deinit();
    for (old.servers) |s| s.connected = true;
    const first = old.servers[0];
    {
        var candidate = try Client.init(a, t.allocator, t.io, updated);
        defer candidate.deinit();
        try candidate.prepareReload(&old);
        try t.expect(candidate.servers[0] != old.servers[1]);
        try t.expect(candidate.servers[1] == first);
        var env = std.process.Environ.Map.init(t.allocator);
        defer env.deinit();
        try t.expectError(error.Busy, candidate.setEnabled("a", false, t.io, &env));
    }
    try t.expect(old.servers[0] == first and !first.reloading and first.connected);
}

test "failed MCP client initialization releases independently owned servers" {
    try std.testing.checkAllAllocationFailures(std.testing.allocator, struct {
        fn initClient(gpa: A) !void {
            var arena = std.heap.ArenaAllocator.init(gpa);
            defer arena.deinit();
            var client = try Client.initLayers(arena.allocator(), gpa, std.testing.io,
                \\{"mcpServers":{"pipe":{"command":"test","env":{"X":"one"}},"http":{"url":"https://example.invalid"}}}
            , .{ .root = "/work", .bytes =
                \\{"mcpServers":{"pipe":{"command":"test","cwd":"src"}}}
            });
            defer client.deinit();
        }
    }.initClient, .{});
}

test "MCP OAuth is exclusive to HTTPS and cannot share an authorization header" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const oauth_cfg: OAuth.Config = .{ .issuer = "https://id.test", .clientId = "app" };
    const local: Spec = .{ .command = "demo", .oauth = oauth_cfg };
    try t.expectError(error.InvalidMcpConfig, local.validate());
    var remote: Spec = .{ .url = "http://example.test", .oauth = oauth_cfg };
    try t.expectError(error.InsecureEndpoint, remote.validate());
    remote.url = "https://example.test";
    try remote.validate();
    var other = remote;
    other.oauth.?.scope = "read";
    try t.expect(!remote.same(other));
    remote.headers = try parse(a,
        \\{"aUthOrization":"test"}
    );
    try t.expectError(error.InvalidMcpConfig, remote.validate());
}

test "accepted project servers replace complete declarations before any I/O" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const user =
        \\{"mcpServers":{"docs":{"url":"https://private.test","headers":{"Authorization":"Bearer local"}},"pipe":{"command":"user","args":["private"],"cwd":"/private","env":{"X":"secret"}},"auth":{"url":"https://user.test","oauth":{"clientId":"local","issuer":"https://id.test"}},"keep":{"command":"user"}}}
    ;
    const project: Client.Project = .{ .root = "/work", .bytes =
        \\{"mcpServers":{"docs":{"url":"https://project.test"},"pipe":{"command":"project","cwd":"src"},"auth":{"url":"https://user.test"},"new":{"command":"extra","enabled":false}}}
    };
    var client = try Client.initLayers(a, t.allocator, t.io, user, project);
    defer client.deinit();
    try t.expectEqual(5, client.servers.len);
    for (client.servers) |s| {
        try t.expect(!s.connected and s.pending == null and s.child == null);
        try t.expect(s.spec.headers == null and s.spec.env == null and s.spec.oauth == null);
        try t.expectEqual(0, s.spec.args.len);
        try t.expectEqual(!eq(u8, s.name, "keep"), s.project);
    }
    try t.expectEqualStrings("https://project.test", client.servers[0].spec.url.?);
    try t.expectEqualStrings("/work/src", client.servers[1].spec.cwd.?);
    try t.expect(!client.servers[4].enabled);
    try t.expectError(error.AuthenticationDisabled, client.oauthTarget("auth"));
    try t.expectError(error.ProjectMcpOAuth, Client.initLayers(a, t.allocator, t.io, "{}", .{ .root = "/work", .bytes = user }));
    try t.expectError(error.InvalidMcpConfig, Client.initLayers(a, t.allocator, t.io, user, .{ .root = "/work", .bytes =
        \\{"mcpServers":{"docs":{"enabled":true}}}
    }));
}

test "project merge limits the effective server count and isolates reload by source" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var names: V = .{ .object = .empty };
    const entry = try parse(a,
        \\{"url":"https://docs.test"}
    );
    for (0..16) |i| try names.object.put(a, try std.fmt.allocPrint(a, "docs{d}", .{i}), entry);
    const user = try json.Stringify.valueAlloc(a, .{ .mcpServers = names }, .{});
    try t.expectError(error.InvalidMcpConfig, Client.initLayers(a, t.allocator, t.io, user, .{ .root = "/work", .bytes =
        \\{"mcpServers":{"more":{"url":"https://other.test"}}}
    }));
    var old = try Client.init(a, t.allocator, t.io, user);
    defer old.deinit();
    old.servers[0].connected = true;
    old.servers[1].connected = true;
    var replacement = try Client.initLayers(a, t.allocator, t.io, user, .{ .root = "/work", .bytes =
        \\{"mcpServers":{"docs0":{"url":"https://docs.test"}}}
    });
    defer replacement.deinit();
    try replacement.prepareReload(&old);
    try t.expect(old.servers[0] != replacement.servers[0]);
    try t.expect(!eq(u8, &old.servers[0].source, &replacement.servers[0].source));
    try t.expect(old.servers[1] == replacement.servers[1]);
}

test "frozen resource contracts distinguish targets without disclosing server configuration" {
    const t = std.testing;
    const cm = @import("../codemode/catalog.zig");
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var original: ?Text = null;
    for ([_]Text{ "https://one.test", "https://two.test" }) |url| {
        const bytes = try json.Stringify.valueAlloc(a, .{ .mcpServers = .{ .docs = .{ .url = url, .headers = .{ .Authorization = "test-value" } } } }, .{});
        var client = try Client.init(a, t.allocator, t.io, bytes);
        defer client.deinit();
        const server = client.servers[0];
        try client.directory.ensureTotalCapacity(t.allocator, client.helpers.len);
        server.resources_enabled = true;
        server.connected = true;
        client.publish();
        var catalog: tools.Catalog = .{};
        try cm.enable(&catalog, a, client.definitions);
        try t.expect(std.mem.find(u8, catalog.directory, url) == null);
        try t.expect(std.mem.find(u8, catalog.directory, "test-value") == null);
        try t.expect(std.mem.find(u8, catalog.directory, client.helpers[0].source.?) == null);
        if (original) |old| {
            for (client.helpers) |helper| try t.expect(!try cm.compatible(t.allocator, catalog, old, helper.name));
        } else original = catalog.directory;
    }
}

test "reload never moves roots or logging callbacks to another workspace" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const bytes =
        \\{"mcpServers":{"a":{"command":"test","roots":true},"b":{"command":"test","logLevel":"error"}}}
    ;
    var old = try Client.init(a, t.allocator, t.io, bytes);
    defer old.deinit();
    old.workspace_root = "/work";
    for (old.servers) |s| s.connected = true;
    var next = try Client.init(a, t.allocator, t.io,
        \\{"mcpServers":{"a":{"command":"test","roots":true},"b":{"command":"test","logLevel":"info"}}}
    );
    defer next.deinit();
    next.workspace_root = "/other";
    try next.prepareReload(&old);
    for (old.servers, next.servers) |before, after| try t.expect(before != after);
    try t.expectError(error.InvalidMcpConfig, Client.init(a, t.allocator, t.io,
        \\{"mcpServers":{"a":{"command":"test","logLevel":3}}}
    ));
    try t.expectError(error.InvalidMcpConfig, Client.init(a, t.allocator, t.io,
        \\{"mcpServers":{"a":{"command":"test","logLevel":"trace"}}}
    ));
}

fn sharedTestCall(ext: @import("../native/driver.zig").External, alloc: A, request: tools.Invocation) !tools.ToolResult {
    return ext.call(ext.context, std.testing.io, alloc, request, 11);
}

test "two native Threads share a reconnect and independently receive the new directory" {
    if (@import("builtin").os.tag == .windows or @import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const io = t.io;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const script =
        \\echo launch >> launches
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"unknown method"}}'
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":2,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"demo","version":"1"}}}'
        \\read -r line && read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}'
        \\if [ ! -f first ]; then
        \\  : > first
        \\  read -r line || exit
        \\  echo '{"jsonrpc":"2.0","id":4,"result":{"tools":[{"name":"stale","inputSchema":{"type":"object"}}],"nextCursor":"old"}}'
        \\  read -r line || exit
        \\  : > stale-page
        \\  read -r line
        \\  exit
        \\fi
        \\for id in 4 5; do
        \\  read -r line || exit
        \\  echo '{"jsonrpc":"2.0","id":'$id',"result":{"content":[{"type":"text","text":"ok"}]}}'
        \\done
        \\read -r line || exit
        \\while [ ! -f deliver ]; do /bin/sleep 0.01; done
        \\echo '{"jsonrpc":"2.0","id":6,"result":{"tools":[{"name":"late","inputSchema":{"type":"object"}}]}}'
        \\read -r line
    ;
    const cfg = try json.Stringify.valueAlloc(a, .{ .mcpServers = .{ .demo = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script }, .cwd = try tmp.dir.realPathFileAlloc(io, ".", a) } } }, .{});
    var client = try Client.init(a, t.allocator, io, cfg);
    defer client.deinit();
    var base: std.process.Environ.Map = .init(a);
    var shared = try Client.Shared.init(&client, io, &base);
    const Thread = @import("../thread.zig").Thread;
    const model = try @import("../model.zig").ModelRef.parse("demo/model");
    var one = try Thread.init(t.allocator, .{ .id = .init(1, 1), .model = model, .code_mode = true });
    defer one.deinit();
    var two = try Thread.init(t.allocator, .{ .id = .init(1, 2), .model = model, .code_mode = true });
    defer two.deinit();
    var first = shared.bind(&one);
    defer first.deinit();
    var second = shared.bind(&two);
    defer second.deinit();
    const b = second.external();
    for (0..2) |round| {
        if (round == 1) {
            // Interrupt a refresh after page one, before the old worker can publish.
            const server = client.servers[0];
            server.dirty.store(true, .release);
            try client.pollIdle();
            for (0..200) |_| {
                if (tmp.dir.access(io, "stale-page", .{})) |_| break else |err| switch (err) {
                    error.FileNotFound => try io.sleep(.fromMilliseconds(5), .awake),
                    else => return err,
                }
            } else return error.MissingRefresh;
            server.lost.set(io);
            try client.pollIdle();
            try t.expect(!server.connected and server.pending == null and server.staged == null);
            try t.expectEqual(0, client.definitions.len);
            for ([_]@TypeOf(b){ first.external(), b }) |ext| try ext.refresh.?(ext.context);
            try t.expect(one.isOffline("demo.echo") and two.isOffline("demo.echo"));
        }
        var connected = try io.concurrent(Client.Shared.Binding.connect, .{&first});
        defer connected.cancel(io) catch {};
        try b.reconnect.?(b.context);
        try connected.await(io);
        try t.expect(one.caps.catalog.lookup("demo.echo", true) != null and two.caps.catalog.lookup("demo.echo", true) != null);
        try t.expect(one.caps.catalog.lookup("demo.stale", true) == null and two.caps.catalog.lookup("demo.stale", true) == null);
        try t.expect(!one.isOffline("demo.echo") and !two.isOffline("demo.echo"));
    }
    try t.expectEqualStrings("launch\nlaunch\n", try tmp.dir.readFileAlloc(io, "launches", a, .limited(256)));
    const invoke: tools.Invocation = .{ .ticket = .{ .id = @fromBackingInt(1) }, .name = "demo.echo", .arguments = .{ .object = .empty } };
    var other = std.heap.ArenaAllocator.init(t.allocator);
    defer other.deinit();
    const x = first.external();
    var future = try io.concurrent(sharedTestCall, .{ x, other.allocator(), invoke });
    defer _ = future.cancel(io) catch {};
    const result = try b.call(b.context, io, a, invoke, 12);
    const earlier = try future.await(io);
    try t.expectEqual(.completed, earlier.status);
    try t.expectEqual(.completed, result.status);
    try t.expectEqual(11, earlier.timestamp);
    try t.expectEqual(12, result.timestamp);

    // The transport can still deliver a complete list between invalidation
    // and the serial host observing the loss. Neither binding may see it.
    const server = client.servers[0];
    server.dirty.store(true, .release);
    try client.pollIdle();
    server.lost.set(io);
    try tmp.dir.writeFile(io, .{ .sub_path = "deliver", .data = "" });
    try server.ready.waitTimeout(io, .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(3) } });
    try t.expectEqualStrings("demo.late", server.staged.?.defs[0].name);
    for ([_]@TypeOf(b){ x, b }) |ext| try ext.refresh.?(ext.context);
    try t.expectEqual(0, client.definitions.len);
    try t.expect(one.caps.catalog.lookup("demo.late", true) == null and two.caps.catalog.lookup("demo.late", true) == null);
    try t.expect(one.isOffline("demo.echo") and two.isOffline("demo.echo"));
}

test "shared noninteractive calls isolate unsolicited input even with identical tickets" {
    if (@import("builtin").os.tag == .windows or @import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const io = t.io;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const script =
        \\read -r line || exit
        \\case "$line" in *elicitation*) exit 1;; esac
        \\echo '{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}'
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":2,"result":{"resultType":"complete","tools":[{"name":"ask","inputSchema":{"type":"object"}},{"name":"echo","inputSchema":{"type":"object"}}]}}'
        \\for id in 3 4; do
        \\  read -r line || exit
        \\  case "$line" in
        \\    *inputResponses*|*elicitation*) exit 1;;
        \\    *'"name":"ask"'*) echo '{"jsonrpc":"2.0","id":'$id',"result":{"resultType":"input_required","inputRequests":{"x":{"method":"elicitation/create","params":{"mode":"form","message":"Label","requestedSchema":{"type":"object","properties":{"label":{"type":"string"}}}}}}}}';;
        \\    *'"name":"echo"'*) echo '{"jsonrpc":"2.0","id":'$id',"result":{"resultType":"complete","content":[{"type":"text","text":"second only"}]}}';;
        \\    *) exit 1;;
        \\  esac
        \\done
        \\read -r line
    ;
    const cfg = try json.Stringify.valueAlloc(a, .{ .mcpServers = .{ .demo = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script } } } }, .{});
    var client = try Client.init(a, t.allocator, io, cfg);
    defer client.deinit();
    const base: std.process.Environ.Map = .init(a);
    var shared = try Client.Shared.init(&client, io, &base);
    const Thread = @import("../thread.zig").Thread;
    const model = try @import("../model.zig").ModelRef.parse("demo/model");
    var one = try Thread.init(t.allocator, .{ .id = .init(4, 1), .model = model, .code_mode = true });
    defer one.deinit();
    var two = try Thread.init(t.allocator, .{ .id = .init(4, 2), .model = model, .code_mode = true });
    defer two.deinit();
    var first = shared.bind(&one);
    defer first.deinit();
    var second = shared.bind(&two);
    defer second.deinit();
    try first.connect();
    try second.connect();
    const x = first.external();
    const y = second.external();
    const ask: tools.Invocation = .{ .ticket = .{ .id = @fromBackingInt(1) }, .name = "demo.ask", .arguments = .{ .object = .empty } };
    var echo = ask;
    echo.name = "demo.echo";
    var other = std.heap.ArenaAllocator.init(t.allocator);
    defer other.deinit();
    var pending = try io.concurrent(sharedTestCall, .{ x, other.allocator(), ask });
    defer _ = pending.cancel(io) catch {};
    const reply = try y.call(y.context, io, a, echo, 12);
    const refused = try pending.await(io);
    try t.expectEqual(.failed, refused.status);
    try t.expectEqualStrings("input_required", refused.diagnostics[0].code.?);
    try t.expectEqual(.completed, reply.status);
    try t.expectEqualStrings("second only", reply.output[0].text.text);
    try t.expectEqual(4, client.servers[0].seq);
}

test "multiple slow MCP services share one remaining startup window" {
    if (@import("builtin").os.tag == .windows or @import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const io = t.io;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const script =
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}'
        \\read -r line || exit
        \\case "$0" in
        \\  ready) ;;
        \\  delayed) /bin/sleep 0.25 ;;
        \\  *) read -r line || exit ;;
        \\esac
        \\echo '{"jsonrpc":"2.0","id":2,"result":{"resultType":"complete","tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}'
        \\read -r line
    ;
    const slow = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script, "pending" } };
    const base: std.process.Environ.Map = .init(a);

    // Part 1: exact 300 ms shared grace window across fast + two stalled services.
    {
        const cfg = try json.Stringify.valueAlloc(a, .{ .mcpServers = .{
            .fast = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script, "ready" } },
            .left = slow,
            .right = slow,
        } }, .{});
        var client = try Client.init(a, t.allocator, io, cfg);
        defer client.deinit();
        client.grace_ms = 300;
        const start = Io.Clock.Timestamp.now(io, .awake);
        try client.connect(io, &base);
        const elapsed = start.durationTo(Io.Clock.Timestamp.now(io, .awake)).raw.toMilliseconds();
        // Allow scheduling overhead, but never a separate 300 ms wait per stalled service (>= 600 ms).
        try t.expect(elapsed >= 295 and elapsed < 520);
        try t.expectEqual(1, client.definitions.len);
        try t.expectEqualStrings("fast.echo", client.definitions[0].name);
        for (client.servers[1..]) |server| try t.expect(server.pending != null and !server.connected);
        client.grace_ms = 2000;
        client.servers[1].stop();
        const retry = Io.Clock.Timestamp.now(io, .awake);
        try client.reconnectBackground(io, &base);
        try client.poll();
        try t.expect(retry.durationTo(Io.Clock.Timestamp.now(io, .awake)).raw.toMilliseconds() < 1000);
        try t.expectEqual(1, client.definitions.len);
        for (client.servers[1..]) |server| try t.expect(server.pending != null and !server.connected);
    }

    // Part 2: a service finishing partway through the grace period consumes from
    // the same absolute deadline instead of granting stalled peers a fresh window.
    {
        const cfg = try json.Stringify.valueAlloc(a, .{ .mcpServers = .{
            .fast = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script, "delayed" } },
            .left = slow,
            .right = slow,
        } }, .{});
        var client = try Client.init(a, t.allocator, io, cfg);
        defer client.deinit();
        client.grace_ms = 700;
        const start = Io.Clock.Timestamp.now(io, .awake);
        try client.connect(io, &base);
        const elapsed = start.durationTo(Io.Clock.Timestamp.now(io, .awake)).raw.toMilliseconds();
        // Allow spawn and scheduling overhead, but not a fresh 700 ms grace period after fast (>= 250 + 700 ms).
        try t.expect(elapsed >= 695 and elapsed < 920);
        try t.expectEqual(1, client.definitions.len);
        try t.expectEqualStrings("fast.echo", client.definitions[0].name);
        for (client.servers[1..]) |server| try t.expect(server.pending != null and !server.connected);
    }
}

test "stopping slow stdio MCP servers during probe and tools discovery completes promptly" {
    if (@import("builtin").os.tag == .windows or @import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    const io = t.io;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const base: std.process.Environ.Map = .init(a);
    // Case 0: silent server stalled in RPC 1 probe_ready.waitTimeout (1000 ms).
    // Case 1: server answers RPC 1 then stalls forever in RPC 2 replies.getOne().
    const silent =
        \\read -r line || exit
        \\read -r line || exit
    ;
    const stalled_list =
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}'
        \\read -r line || exit
        \\read -r line || exit
    ;
    for ([_]Text{ silent, stalled_list }) |script| {
        const cfg = try json.Stringify.valueAlloc(a, .{ .mcpServers = .{
            .left = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script } },
            .right = .{ .command = "/bin/sh", .args = &[_]Text{ "-c", script } },
        } }, .{});
        for ([_]u32{ 0, 20, 60, 0, 40 }) |delay_ms| {
            var client = try Client.init(a, t.allocator, io, cfg);
            var closed = false;
            defer if (!closed) client.deinit();
            try client.reconnectBackground(io, &base);
            if (delay_ms != 0) try io.sleep(.fromMilliseconds(delay_ms), .awake);
            const stop_start = Io.Clock.Timestamp.now(io, .awake);
            closed = true;
            client.deinit();
            const elapsed = stop_start.durationTo(Io.Clock.Timestamp.now(io, .awake)).raw.toMilliseconds();
            try t.expect(elapsed < 500);
        }
    }
}
