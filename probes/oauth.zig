//! One independent credential-store client for probes/oauth.py. Only the
//! synthetic loopback issuer is trusted, without changing system trust.
const std = @import("std");
const oct = @import("octoii_host");
const Io = std.Io;
const eq = std.mem.eql;

pub fn main(init: std.process.Init) !void {
    const io = init.io;
    const a = init.arena.allocator();
    var args = try init.minimal.args.iterateAllocator(a);
    defer args.deinit();
    _ = args.next();
    const port = try std.fmt.parseInt(u16, args.next() orelse return error.MissingPort, 10);
    const kind = args.next() orelse return error.InvalidKind;
    const op = args.next() orelse return error.MissingAction;
    const proxy_port = if (args.next()) |raw| try std.fmt.parseInt(u16, raw, 10) else null;
    const mcp = eq(u8, kind, "mcp");
    if (!mcp and !eq(u8, kind, "provider") and !eq(u8, kind, "sdk")) return error.InvalidKind;
    const root = try std.fmt.allocPrint(a, "https://127.0.0.1:{d}", .{port});
    const target: oct.oauth.Target = .{
        .id = "fixture",
        .base = try std.mem.concat(a, u8, &.{ root, if (mcp) "/mcp" else "/v1" }),
        .config = .{ .issuer = root, .clientId = "local-test" },
        .mcp = mcp,
    };
    const now = Io.Clock.real.now(io);
    var client: std.http.Client = .{ .io = io, .allocator = init.gpa, .now = now };
    defer client.deinit();
    var proxy: std.http.Client.Proxy = undefined;
    if (proxy_port) |p| {
        proxy = .{ .protocol = .tls, .host = try .init("127.0.0.1"), .authorization = null, .port = p, .supports_connect = false };
        client.https_proxy = &proxy;
    }
    try client.ca_bundle.addCertsFromFilePath(init.gpa, io, now, .cwd(), "ca.pem");
    if (eq(u8, kind, "sdk")) return @import("credentials.zig").exercise(init, &client, root, op);
    const dir = try Io.Dir.cwd().openDir(io, "store", .{ .follow_symlinks = false });
    defer dir.close(io);
    const store: oct.CredentialStore = .{ .dir = dir, .io = io };
    if (eq(u8, op, "login")) {
        const http: oct.oauth.Transport = .{ .client = &client };
        const endpoints = try oct.oauth.discover(a, http, target);
        const grant = try oct.oauth.Grant.start(io, target, endpoints, "http://127.0.0.1:9000/oauth/callback");
        // Only the browser redirect is simulated. Backdate the grant to make
        // refresh due immediately, independently of probe execution speed.
        const reply = try http.fetch(a, try grant.url(a), null);
        const query = reply.object.get("query") orelse return error.MissingCallback;
        if (query != .string) return error.InvalidCallback;
        const code = try grant.callback(a, query.string);
        return store.save(a, target, endpoints.token, try grant.redeem(a, http, code, 0));
    }
    try Io.File.stdout().writeStreamingAll(io, "ready\n");
    if (eq(u8, op, "logout")) return store.logout(a, target.id, mcp);
    if (eq(u8, op, "other")) return store.saveKey(a, "other", target.base, "unrelated");
    const token = store.access(a, target, &client) catch |err| {
        if (eq(u8, op, @errorName(err))) return;
        return err;
    };
    if (!eq(u8, op, "access") or !eq(u8, token, "renewed")) return error.UnexpectedResult;
}
