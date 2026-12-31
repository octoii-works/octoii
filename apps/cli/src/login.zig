//! Interactive native OAuth. Authorization URLs never enter a Thread or reporter.
const std = @import("std");
const host_pkg = @import("octoii_host");
const cli = @import("cli.zig");
const Editor = @import("terminal.zig").Editor;
const oauth = host_pkg.oauth;
const Io = std.Io;
const A = std.mem.Allocator;
const Text = []const u8;
const path = "/oauth/callback";

fn receive(io: Io, stream: Io.net.Stream, a: A, grant: *const oauth.Grant, host: Text) !Text {
    var input: [12288]u8 = undefined;
    var output: [1024]u8 = undefined;
    var reader = stream.reader(io, &input);
    var writer = stream.writer(io, &output);
    var http = std.http.Server.init(&reader.interface, &writer.interface);
    var request = http.receiveHead() catch return error.InvalidCallback;
    var valid = false;
    defer request.respond(if (valid) "Callback received. Return to Octoii." else "Invalid callback.", .{
        .status = if (valid) .ok else .bad_request,
        .keep_alive = false,
        .extra_headers = &.{
            .{ .name = "Content-Type", .value = "text/plain" },
            .{ .name = "Cache-Control", .value = "no-store" },
            .{ .name = "Referrer-Policy", .value = "no-referrer" },
        },
    }) catch {};
    if (request.head.method != .GET or !std.mem.startsWith(u8, request.head.target, path ++ "?")) return error.InvalidCallback;
    var headers = request.iterateHeaders();
    var found = false;
    while (headers.next()) |header| {
        if (!std.ascii.eqlIgnoreCase(header.name, "Host")) continue;
        if (found or !std.mem.eql(u8, header.value, host)) return error.InvalidCallback;
        found = true;
    }
    if (!found) return error.InvalidCallback;
    const code = try grant.callback(a, request.head.target[path.len + 1 ..]);
    valid = true;
    return code;
}

fn wait(io: Io, server: *Io.net.Server, a: A, grant: *const oauth.Grant, host: Text, done: *Io.Event) anyerror!Text {
    defer done.set(io);
    for (0..16) |_| {
        const stream = try server.accept(io);
        defer stream.close(io);
        return receive(io, stream, a, grant, host) catch |err| switch (err) {
            error.InvalidCallback => continue,
            else => return err,
        };
    }
    return error.InvalidCallback;
}

pub fn run(a: A, client: *std.http.Client, dir: Io.Dir, editor: *Editor, target: oauth.Target) !void {
    const io = client.io;
    const transport: oauth.Transport = .{ .client = client };
    const endpoints = try oauth.discover(a, transport, target);
    const address: Io.net.IpAddress = .{ .ip4 = .loopback(0) };
    var server = try address.listen(io, .{});
    defer server.deinit(io);
    const host = try std.fmt.allocPrint(a, "127.0.0.1:{d}", .{server.socket.address.getPort()});
    const redirect = try std.mem.concat(a, u8, &.{ "http://", host, path });
    const grant = try oauth.Grant.start(io, target, endpoints, redirect);
    try cli.write(io, try std.mem.concat(a, u8, &.{ "Open in your browser to sign in (Esc cancels):\n", try grant.url(a), "\n" }));
    var done: Io.Event = .unset;
    var pending = try io.concurrent(wait, .{ io, &server, a, &grant, host, &done });
    editor.waitForLogin(&done) catch |err| {
        _ = pending.cancel(io) catch {};
        return err;
    };
    const code = try pending.await(io);
    const token = try grant.redeem(a, transport, code, host_pkg.driver.now(io));
    const store: host_pkg.CredentialStore = .{ .dir = dir, .io = io };
    try store.save(a, target, endpoints.token, token);
    try cli.write(io, "OAuth credentials saved.\n");
}

test "loopback ignores unrelated requests and acknowledges only the bound grant" {
    const t = std.testing;
    const io = t.io;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const address: Io.net.IpAddress = .{ .ip4 = .loopback(0) };
    var server = try address.listen(io, .{});
    defer server.deinit(io);
    const host = try std.fmt.allocPrint(a, "127.0.0.1:{d}", .{server.socket.address.getPort()});
    const redirect = try std.mem.concat(a, u8, &.{ "http://", host, path });
    const grant = try oauth.Grant.start(io, .{ .id = "demo", .base = "https://api.test", .config = .{ .clientId = "app", .issuer = "https://id.test" } }, .{ .authorize = "https://id.test/auth", .token = "https://id.test/token", .require_issuer = false }, redirect);
    const invalid = try std.mem.concat(a, u8, &.{ redirect, "?state=unrelated&code=unrelated" });
    const valid = try std.mem.concat(a, u8, &.{ redirect, "?code=sample%2Bcode&state=", &grant.state });
    var done: Io.Event = .unset;
    var future = try io.concurrent(wait, .{ io, &server, a, &grant, host, &done });
    defer _ = future.cancel(io) catch {};
    var client: std.http.Client = .{ .io = io, .allocator = t.allocator };
    defer client.deinit();
    try t.expectEqual(.bad_request, (try client.fetch(.{ .location = .{ .url = invalid } })).status);
    try t.expect(!done.isSet());
    try t.expectEqual(.ok, (try client.fetch(.{ .location = .{ .url = valid } })).status);
    try t.expectEqualStrings("sample+code", try future.await(io));
}
