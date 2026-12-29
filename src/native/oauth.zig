//! OAuth authorization-code flow for pre-registered public native clients.
//! The host supplies the issuer. No endpoint is selected by the model.
const std = @import("std");
const wire = @import("../message/wire.zig");
const Io = std.Io;
const A = std.mem.Allocator;
const Text = []const u8;
const V = std.json.Value;
const eq = std.mem.eql;
const sha = std.crypto.hash.sha2.Sha256;
const encoder = std.base64.url_safe_no_pad.Encoder;
const max_response = 64 * 1024;

pub const Config = struct {
    issuer: Text,
    clientId: Text,
    scope: Text = "",

    pub fn validate(self: Config, base: Text) !void {
        _ = try origin(base);
        _ = try origin(self.issuer);
        if (self.clientId.len == 0 or self.clientId.len > 512 or self.scope.len > 2048) return error.InvalidOAuthConfig;
        for (self.clientId) |c| if (c < 33 or c > 126) return error.InvalidOAuthConfig;
        for (self.scope) |c| if (c < 32 or c > 126 or c == '"' or c == '\\') return error.InvalidOAuthConfig;
    }

    pub fn same(self: Config, other: Config) bool {
        return eq(u8, self.issuer, other.issuer) and eq(u8, self.clientId, other.clientId) and eq(u8, self.scope, other.scope);
    }
};

pub const Target = struct {
    id: Text,
    base: Text,
    config: Config,
    mcp: bool = false,

    fn resource(self: Target) ?Text {
        return if (self.mcp) self.base else null;
    }

    pub fn validateEndpoint(self: Target, url: Text) !void {
        try self.config.validate(self.base);
        if (!eq(u8, try origin(url), try origin(self.config.issuer))) return error.EndpointMismatch;
    }
};

fn origin(url: Text) !Text {
    if (url.len > 4096 or !std.mem.startsWith(u8, url, "https://")) return error.InsecureEndpoint;
    for (url) |c| if (c <= 32 or c >= 127 or c == '\\') return error.InvalidEndpoint;
    const uri = std.Uri.parse(url) catch return error.InvalidEndpoint;
    if (uri.host == null or uri.user != null or uri.password != null or uri.query != null or uri.fragment != null) return error.InvalidEndpoint;
    if (std.mem.findScalar(u8, uri.host.?.percent_encoded, '%') != null) return error.InvalidEndpoint;
    return url[0 .. std.mem.findScalarPos(u8, url, 8, '/') orelse url.len];
}

fn field(v: V, key: Text) !Text {
    if (v != .object) return error.InvalidOAuthResponse;
    const x = v.object.get(key) orelse return error.InvalidOAuthResponse;
    if (x != .string) return error.InvalidOAuthResponse;
    return x.string;
}

fn contains(v: V, key: Text, expected: Text) bool {
    if (v != .object) return false;
    const list = v.object.get(key) orelse return false;
    if (list != .array) return false;
    for (list.array.items) |item| if (item == .string and eq(u8, item.string, expected)) return true;
    return false;
}

pub fn document(a: A, bytes: Text) !V {
    try wire.checkJsonBounds(a, bytes, max_response, 8192);
    const result = try std.json.parseFromSliceLeaky(V, a, bytes, .{ .allocate = .alloc_always });
    if (result != .object) return error.InvalidOAuthResponse;
    return result;
}

pub const Transport = struct {
    client: *std.http.Client,

    fn timeout(io: Io) void {
        io.sleep(.fromSeconds(15), .awake) catch {};
    }

    pub fn fetch(self: Transport, a: A, url: Text, body: ?Text) !V {
        _ = try origin(url);
        const io = self.client.io;
        const Outcome = union(enum) { response: anyerror!V, deadline: void };
        var buf: [2]Outcome = undefined;
        var select = Io.Select(Outcome).init(io, &buf);
        defer select.cancelDiscard();
        try select.concurrent(.deadline, timeout, .{io});
        try select.concurrent(.response, exchange, .{ self, a, url, body });
        return switch (try select.await()) {
            .deadline => error.OAuthTimeout,
            .response => |reply| reply catch |err| switch (err) {
                error.OutOfMemory, error.Canceled, error.MetadataNotFound, error.OAuthLoginRequired => return err,
                else => return error.OAuthExchangeFailed,
            },
        };
    }

    fn exchange(self: Transport, a: A, url: Text, body: ?Text) anyerror!V {
        var buf: [max_response]u8 = undefined;
        var writer = Io.Writer.fixed(&buf);
        const reply = try self.client.fetch(.{
            .location = .{ .url = url },
            .method = if (body == null) .GET else .POST,
            .payload = body,
            .response_writer = &writer,
            .keep_alive = false,
            .redirect_behavior = .unhandled,
            .headers = .{ .content_type = if (body == null) .omit else .{ .override = "application/x-www-form-urlencoded" }, .accept_encoding = .{ .override = "identity" } },
            .extra_headers = &.{.{ .name = "Accept", .value = "application/json" }},
        });
        if (body == null and reply.status == .not_found) return error.MetadataNotFound;
        const v = try document(a, writer.buffered());
        if (reply.status != .ok or v.object.contains("error")) {
            if (eq(u8, field(v, "error") catch "", "invalid_grant")) return error.OAuthLoginRequired;
            return error.OAuthExchangeFailed;
        }
        return v;
    }
};

pub const Endpoints = struct {
    authorize: Text,
    token: Text,
    require_issuer: bool,
};

fn metadata(a: A, transport: anytype, issuer: Text, kind: Text, append: bool) !V {
    const root = try origin(issuer);
    const path = std.mem.trimEnd(u8, issuer[root.len..], "/");
    const url = try std.mem.concat(a, u8, &.{ root, if (append) path else "", "/.well-known/", kind, if (append) "" else path });
    return transport.fetch(a, url, null);
}

pub fn discover(a: A, transport: anytype, target: Target) !Endpoints {
    const issuer = target.config.issuer;
    try target.config.validate(target.base);
    if (target.mcp) {
        const root = try origin(target.base);
        const resource = metadata(a, transport, target.base, "oauth-protected-resource", false) catch |err| switch (err) {
            error.MetadataNotFound => if (!eq(u8, root, target.base)) try metadata(a, transport, root, "oauth-protected-resource", false) else return err,
            else => return err,
        };
        if (!eq(u8, try field(resource, "resource"), target.base) or !contains(resource, "authorization_servers", issuer)) return error.EndpointMismatch;
    }
    const doc = metadata(a, transport, issuer, "oauth-authorization-server", false) catch |err| switch (err) {
        error.MetadataNotFound => metadata(a, transport, issuer, "openid-configuration", false) catch |fallback| switch (fallback) {
            error.MetadataNotFound => if (!eq(u8, issuer, try origin(issuer))) try metadata(a, transport, issuer, "openid-configuration", true) else return fallback,
            else => return fallback,
        },
        else => return err,
    };
    if (!eq(u8, try field(doc, "issuer"), issuer)) return error.EndpointMismatch;
    if (!contains(doc, "code_challenge_methods_supported", "S256") or !contains(doc, "response_types_supported", "code")) return error.UnsupportedOAuthFlow;
    const auth = try field(doc, "authorization_endpoint");
    const token = try field(doc, "token_endpoint");
    try target.validateEndpoint(auth);
    try target.validateEndpoint(token);
    const require = doc.object.get("authorization_response_iss_parameter_supported") orelse V{ .bool = false };
    if (require != .bool) return error.InvalidOAuthResponse;
    return .{ .authorize = auth, .token = token, .require_issuer = require.bool };
}

const Pair = struct { Text, ?Text };
fn form(a: A, values: []const Pair) !Text {
    const hex = "0123456789ABCDEF";
    var output: std.ArrayList(u8) = .empty;
    for (values) |pair| {
        const value = pair[1] orelse continue;
        if (output.items.len > 0) try output.append(a, '&');
        try output.appendSlice(a, pair[0]);
        try output.append(a, '=');
        for (value) |c| {
            if (std.ascii.isAlphanumeric(c) or std.mem.findScalar(u8, "-._~", c) != null) {
                try output.append(a, c);
            } else try output.appendSlice(a, &.{ '%', hex[c >> 4], hex[c & 15] });
        }
    }
    return output.items;
}

fn random(io: Io) ![43]u8 {
    var bytes: [32]u8 = undefined;
    try io.randomSecure(&bytes);
    var out: [43]u8 = undefined;
    _ = encoder.encode(&out, &bytes);
    return out;
}

fn challenge(verifier: Text) [43]u8 {
    var digest: [32]u8 = undefined;
    sha.hash(verifier, &digest, .{});
    var out: [43]u8 = undefined;
    _ = encoder.encode(&out, &digest);
    return out;
}

pub const Grant = struct {
    target: Target,
    endpoints: Endpoints,
    redirect: Text,
    state: [43]u8,
    verifier: [43]u8,

    pub fn start(io: Io, target: Target, endpoints: Endpoints, redirect: Text) !Grant {
        try target.validateEndpoint(endpoints.authorize);
        try target.validateEndpoint(endpoints.token);
        return .{ .target = target, .endpoints = endpoints, .redirect = redirect, .state = try random(io), .verifier = try random(io) };
    }

    pub fn url(self: *const Grant, a: A) !Text {
        const cfg = self.target.config;
        const params = try form(a, &.{
            .{ "response_type", "code" },                              .{ "client_id", cfg.clientId },                    .{ "redirect_uri", self.redirect },
            .{ "state", &self.state },                                 .{ "code_challenge", &challenge(&self.verifier) }, .{ "code_challenge_method", "S256" },
            .{ "scope", if (cfg.scope.len == 0) null else cfg.scope }, .{ "resource", self.target.resource() },
        });
        return std.mem.concat(a, u8, &.{ self.endpoints.authorize, "?", params });
    }

    pub fn callback(self: *const Grant, a: A, query: Text) !Text {
        if (query.len > 8192) return error.InvalidCallback;
        var state: ?Text = null;
        var code: ?Text = null;
        var issuer: ?Text = null;
        var denied = false;
        var parts = std.mem.splitScalar(u8, query, '&');
        while (parts.next()) |part| {
            const i = std.mem.findScalar(u8, part, '=') orelse return error.InvalidCallback;
            const key = try decode(a, part[0..i]);
            const value = try decode(a, part[i + 1 ..]);
            if (eq(u8, key, "error")) {
                denied = true;
                continue;
            }
            const slot = if (eq(u8, key, "state")) &state else if (eq(u8, key, "code")) &code else if (eq(u8, key, "iss")) &issuer else continue;
            if (slot.* != null) return error.InvalidCallback;
            slot.* = value;
        }
        if (!eq(u8, state orelse return error.InvalidCallback, &self.state)) return error.InvalidCallback;
        if (issuer) |iss| {
            if (!eq(u8, iss, self.target.config.issuer)) return error.InvalidCallback;
        } else if (self.endpoints.require_issuer) return error.InvalidCallback;
        if (denied) return error.OAuthDenied;
        if (code == null or code.?.len == 0 or code.?.len > 4096) return error.InvalidCallback;
        return code.?;
    }

    pub fn redeem(self: *const Grant, a: A, transport: anytype, code: Text, now: u64) !Token {
        const body = try form(a, &.{
            .{ "grant_type", "authorization_code" }, .{ "client_id", self.target.config.clientId }, .{ "code", code },
            .{ "redirect_uri", self.redirect },      .{ "code_verifier", &self.verifier },          .{ "resource", self.target.resource() },
        });
        return Token.parse(try transport.fetch(a, self.endpoints.token, body), now, null);
    }
};

fn decode(a: A, raw: Text) !Text {
    const bytes = try a.alloc(u8, raw.len);
    var i: usize = 0;
    var n: usize = 0;
    while (i < raw.len) : (i += 1) {
        const c = raw[i];
        bytes[n] = if (c == '+') ' ' else if (c == '%') blk: {
            if (raw.len - i < 3 or !std.ascii.isHex(raw[i + 1]) or !std.ascii.isHex(raw[i + 2])) return error.InvalidCallback;
            i += 2;
            break :blk std.fmt.parseInt(u8, raw[i - 1 .. i + 1], 16) catch return error.InvalidCallback;
        } else c;
        if (bytes[n] < 32 or bytes[n] == 127) return error.InvalidCallback;
        n += 1;
    }
    if (!std.unicode.utf8ValidateSlice(bytes[0..n])) return error.InvalidCallback;
    return bytes[0..n];
}

pub const Token = struct {
    access: Text,
    refresh: ?Text = null,
    expires: u64,
    refreshAfter: ?u64 = null,

    pub fn due(self: Token) u64 {
        if (self.refresh == null) return self.expires;
        return self.refreshAfter orelse self.expires -| 60000;
    }

    pub fn validate(self: Token) !void {
        if (self.refreshAfter) |at| if (self.refresh == null or at > self.expires) return error.InvalidCredentials;
        for ([_]?Text{ self.access, self.refresh }) |maybe| if (maybe) |token| {
            if (token.len == 0 or token.len > 4096) return error.InvalidCredentials;
            for (token) |c| if (c <= 32 or c >= 127) return error.InvalidCredentials;
        };
    }

    fn parse(v: V, now: u64, prior: ?Text) !Token {
        if (!std.ascii.eqlIgnoreCase(try field(v, "token_type"), "Bearer")) return error.UnsupportedOAuthFlow;
        const ttl = v.object.get("expires_in") orelse return error.InvalidOAuthResponse;
        if (ttl != .integer or ttl.integer <= 0) return error.InvalidOAuthResponse;
        const lifetime = try std.math.mul(u64, @intCast(ttl.integer), 1000);
        const expiry = try std.math.add(u64, now, lifetime);
        const refresh = if (v.object.contains("refresh_token")) try field(v, "refresh_token") else prior;
        const token: Token = .{
            .access = try field(v, "access_token"),
            .refresh = refresh,
            .expires = expiry,
            .refreshAfter = if (refresh != null) expiry - @min(60000, lifetime / 5) else null,
        };
        try token.validate();
        return token;
    }

    pub fn renew(self: Token, a: A, transport: anytype, target: Target, endpoint: Text, now: u64) !Token {
        try target.validateEndpoint(endpoint);
        try self.validate();
        const refresh = self.refresh orelse return error.OAuthLoginRequired;
        const body = try form(a, &.{
            .{ "grant_type", "refresh_token" }, .{ "client_id", target.config.clientId },
            .{ "refresh_token", refresh },      .{ "resource", target.resource() },
        });
        return parse(try transport.fetch(a, endpoint, body), now, refresh);
    }
};

test "public client discovery, PKCE vector and resource-bound code exchange" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const target: Target = .{ .id = "docs", .base = "https://docs.test/mcp", .config = .{ .issuer = "https://id.test/team", .clientId = "native", .scope = "read docs" }, .mcp = true };
    const Fake = struct {
        pub fn fetch(_: @This(), alloc: A, url: Text, body: ?Text) anyerror!V {
            if (eq(u8, url, "https://docs.test/.well-known/oauth-protected-resource/mcp")) return document(alloc,
                \\{"resource":"https://docs.test/mcp","authorization_servers":["https://id.test/team"]}
            );
            if (eq(u8, url, "https://id.test/.well-known/oauth-authorization-server/team")) return error.MetadataNotFound;
            if (eq(u8, url, "https://id.test/.well-known/openid-configuration/team")) return document(alloc,
                \\{"issuer":"https://id.test/team","authorization_endpoint":"https://id.test/auth","token_endpoint":"https://id.test/token","code_challenge_methods_supported":["S256"],"response_types_supported":["code"],"authorization_response_iss_parameter_supported":true}
            );
            try t.expectEqualStrings("https://id.test/token", url);
            try t.expectEqualStrings("grant_type=authorization_code&client_id=native&code=a%2Bb&redirect_uri=http%3A%2F%2F127.0.0.1%3A4321%2Foauth%2Fcallback&code_verifier=dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk&resource=https%3A%2F%2Fdocs.test%2Fmcp", body.?);
            return document(alloc,
                \\{"access_token":"test","refresh_token":"next","expires_in":10,"token_type":"Bearer"}
            );
        }
    };
    const endpoints = try discover(a, Fake{}, target);
    const grant: Grant = .{ .target = target, .endpoints = endpoints, .redirect = "http://127.0.0.1:4321/oauth/callback", .state = @splat('x'), .verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".* };
    const url = try grant.url(a);
    try t.expect(std.mem.find(u8, url, "code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM&code_challenge_method=S256&scope=read%20docs&resource=https%3A%2F%2Fdocs.test%2Fmcp") != null);
    const state = "state=xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
    const query = state ++ "&iss=https%3A%2F%2Fid.test%2Fteam";
    const code = try grant.callback(a, query ++ "&code=a%2Bb");
    const token = try grant.redeem(a, Fake{}, code, 123);
    try t.expectEqual(10123, token.expires);
    try t.expectEqual(8123, token.due());
    for ([_]Text{ query ++ "&code=a&%63ode=b", query ++ "&code=%zz", query ++ "&code=%00", state ++ "&code=a", state ++ "&code=a&iss=other", "state=bad&code=x" }) |bad|
        try t.expectError(error.InvalidCallback, grant.callback(a, bad));
    try t.expectError(error.OAuthDenied, grant.callback(a, query ++ "&error=access_denied"));
    try t.expectError(error.EndpointMismatch, target.validateEndpoint("https://id.test.other/token"));
    try t.expectError(error.InsecureEndpoint, target.validateEndpoint("http://id.test/token"));
    try t.expectError(error.InvalidEndpoint, target.validateEndpoint("https://user@id.test/token"));
    try t.expectError(error.InvalidOAuthResponse, Token.parse(try document(a,
        \\{"access_token":"a","token_type":"Bearer"}
    ), 0, null));
}

test "fuzz OAuth callback and token decoding" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            const a = arena.allocator();
            var buf: [1024]u8 = undefined;
            const data = buf[0..smith.slice(&buf)];
            _ = decode(a, data) catch {};
            _ = Token.parse(document(a, data) catch return, 0, null) catch {};
        }
    }.check, .{});
}
