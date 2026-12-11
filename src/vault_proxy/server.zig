//! Loopback HTTP/1.1 Vault egress proxy server (`127.0.0.1:0`).
//!
//! Enables sandboxed child processes (`NetScope.proxy_only`) to call external HTTPS
//! APIs without holding raw credentials:
//! - Binds strictly to `127.0.0.1:<ephemeral_port>`
//! - Authenticates `x-octoii-proxy-token` in constant time via BLAKE3 + `std.crypto.timing_safe.eql`
//! - Enforces per-token `allowed_secrets` authorization before forwarding
//! - Strips `x-octoii-*` and hop-by-hop headers, forwards through `VaultProxy.execute`,
//!   and streams back `StreamRedactor`-scrubbed response bodies and headers
//! - Scrubs registered proxy tokens with `std.crypto.secureZero` on revocation/shutdown.

const std = @import("std");
const egress = @import("egress.zig");
const policy = @import("policy.zig");

pub const HEADER_PROXY_TOKEN = "x-octoii-proxy-token";
pub const HEADER_SECRET_REF = "x-octoii-secret-ref";
pub const HEADER_TARGET_URL = "x-octoii-target-url";
pub const MAX_HTTP_HEAD_BYTES: usize = 16 * 1024;
pub const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_ACTIVE_CONNS: usize = 64;

pub const CallerGrant = struct {
    token_len: usize,
    token_digest: [32]u8,
    allowed_secrets: [][]u8,

    fn deinit(self: *CallerGrant, gpa: std.mem.Allocator) void {
        std.crypto.secureZero(u8, &self.token_digest);
        for (self.allowed_secrets) |s| gpa.free(s);
        gpa.free(self.allowed_secrets);
        self.* = undefined;
    }
};

const ProxyConn = struct {
    srv: *VaultProxyServer,
    io: std.Io,
    gpa: std.mem.Allocator,
    stream: std.Io.net.Stream,
    closed: std.atomic.Value(bool) = .init(false),
    finished: std.atomic.Value(bool) = .init(false),
    thread: ?std.Thread = null,

    fn close(self: *ProxyConn) void {
        if (self.closed.swap(true, .acq_rel)) return;
        _ = std.c.shutdown(self.stream.socket.handle, 2);
    }

    fn deinitAndJoin(self: *ProxyConn) void {
        self.close();
        if (self.thread) |t| t.join();
        self.stream.close(self.io);
        self.gpa.destroy(self);
    }
};

pub const VaultProxyServer = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    proxy: egress.VaultProxy,
    server: std.Io.net.Server,
    bound_port: u16,

    mutex: std.Io.Mutex = .init,
    grants: std.ArrayList(CallerGrant) = .empty,

    conns_mutex: std.Io.Mutex = .init,
    conns: std.ArrayList(*ProxyConn) = .empty,

    stop: std.atomic.Value(bool) = .init(false),
    accept_thread: ?std.Thread = null,

    pub fn start(
        io: std.Io,
        gpa: std.mem.Allocator,
        proxy: *const egress.VaultProxy,
    ) !*VaultProxyServer {
        var addr = std.Io.net.IpAddress.parseIp4("127.0.0.1", 0) catch unreachable;
        var tcp_srv = try addr.listen(io, .{ .reuse_address = true });
        errdefer tcp_srv.deinit(io);

        const bound_port = tcp_srv.socket.address.getPort();
        const self = try gpa.create(VaultProxyServer);
        errdefer gpa.destroy(self);

        self.* = .{
            .io = io,
            .gpa = gpa,
            .proxy = proxy.*,
            .server = tcp_srv,
            .bound_port = bound_port,
        };

        self.accept_thread = try std.Thread.spawn(.{}, acceptLoop, .{self});
        return self;
    }

    pub fn deinit(self: *VaultProxyServer) void {
        self.stop.store(true, .release);

        // Wake blocking `accept()` via self-connect on loopback.
        const wake_addr = std.Io.net.IpAddress.parseIp4("127.0.0.1", self.bound_port) catch null;
        if (wake_addr) |wa| {
            if (wa.connect(self.io, .{ .mode = .stream })) |st| {
                st.close(self.io);
            } else |_| {}
        }

        if (self.accept_thread) |t| {
            t.join();
            self.accept_thread = null;
        }

        for (self.conns.items) |conn| {
            conn.deinitAndJoin();
        }
        self.conns.deinit(self.gpa);

        self.server.deinit(self.io);

        for (self.grants.items) |*g| {
            g.deinit(self.gpa);
        }
        self.grants.deinit(self.gpa);

        self.gpa.destroy(self);
    }

    pub fn port(self: *const VaultProxyServer) u16 {
        return self.bound_port;
    }

    pub fn urlAlloc(self: *const VaultProxyServer, gpa: std.mem.Allocator) ![]u8 {
        return try std.fmt.allocPrint(gpa, "http://127.0.0.1:{d}", .{self.bound_port});
    }

    pub fn registerToken(
        self: *VaultProxyServer,
        token: []const u8,
        allowed_secrets: []const []const u8,
    ) !void {
        if (token.len == 0 or hasControlOrCrLf(token)) return error.InvalidArgument;

        var digest: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(token, &digest, .{});
        errdefer std.crypto.secureZero(u8, &digest);

        const secrets_copy = try self.gpa.alloc([]u8, allowed_secrets.len);
        var n_sec: usize = 0;
        errdefer {
            for (secrets_copy[0..n_sec]) |s| self.gpa.free(s);
            self.gpa.free(secrets_copy);
        }
        for (allowed_secrets, 0..) |s, i| {
            if (s.len == 0 or hasControlOrCrLf(s)) return error.InvalidArgument;
            secrets_copy[i] = try self.gpa.dupe(u8, s);
            n_sec += 1;
        }

        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        // Update existing slot in-place if token already registered.
        for (self.grants.items) |*g| {
            if (std.crypto.timing_safe.eql([32]u8, g.token_digest, digest) and
                g.token_len == token.len)
            {
                for (g.allowed_secrets) |s| self.gpa.free(s);
                self.gpa.free(g.allowed_secrets);
                g.* = .{
                    .token_len = token.len,
                    .token_digest = digest,
                    .allowed_secrets = secrets_copy,
                };
                return;
            }
        }

        try self.grants.append(self.gpa, .{
            .token_len = token.len,
            .token_digest = digest,
            .allowed_secrets = secrets_copy,
        });
    }

    pub fn revokeToken(self: *VaultProxyServer, token: []const u8) bool {
        if (token.len == 0) return false;
        var digest: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(token, &digest, .{});
        defer std.crypto.secureZero(u8, &digest);

        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        var match_idx: ?usize = null;
        for (self.grants.items, 0..) |g, i| {
            if (std.crypto.timing_safe.eql([32]u8, g.token_digest, digest) and g.token_len == token.len) {
                match_idx = i;
            }
        }
        if (match_idx) |idx| {
            var removed = self.grants.swapRemove(idx);
            removed.deinit(self.gpa);
            return true;
        }
        return false;
    }

    fn authenticateToken(self: *VaultProxyServer, provided_token: []const u8) bool {
        var digest: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(provided_token, &digest, .{});
        defer std.crypto.secureZero(u8, &digest);

        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        // Scan all registered grants in fixed pass to avoid slot-position timing side-channels.
        var matched = false;
        for (self.grants.items) |g| {
            const eq_hash = std.crypto.timing_safe.eql([32]u8, g.token_digest, digest);
            const eq_len = g.token_len == provided_token.len;
            if (eq_hash and eq_len) {
                matched = true;
            }
        }
        return matched;
    }

    fn authorizeToken(self: *VaultProxyServer, provided_token: []const u8, secret_ref: []const u8) enum { authorized, unauthorized, forbidden } {
        var digest: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(provided_token, &digest, .{});
        defer std.crypto.secureZero(u8, &digest);

        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        // Scan all registered grants in fixed pass to avoid slot-position timing side-channels.
        var matched_idx: ?usize = null;
        for (self.grants.items, 0..) |g, i| {
            const eq_hash = std.crypto.timing_safe.eql([32]u8, g.token_digest, digest);
            const eq_len = g.token_len == provided_token.len;
            if (eq_hash and eq_len) {
                matched_idx = i;
            }
        }

        const idx = matched_idx orelse return .unauthorized;
        const grant = self.grants.items[idx];
        for (grant.allowed_secrets) |allowed| {
            if (std.mem.eql(u8, allowed, secret_ref)) return .authorized;
        }
        return .forbidden;
    }

    fn acceptLoop(self: *VaultProxyServer) void {
        while (!self.stop.load(.acquire)) {
            const stream = self.server.accept(self.io) catch {
                if (self.stop.load(.acquire)) break;
                continue;
            };
            if (self.stop.load(.acquire)) {
                stream.close(self.io);
                break;
            }

            self.reapFinishedConns();

            const conn = self.gpa.create(ProxyConn) catch {
                stream.close(self.io);
                continue;
            };
            conn.* = .{
                .srv = self,
                .io = self.io,
                .gpa = self.gpa,
                .stream = stream,
            };

            self.conns_mutex.lockUncancelable(self.io);
            if (self.conns.items.len >= MAX_ACTIVE_CONNS) {
                self.conns_mutex.unlock(self.io);
                conn.stream.close(self.io);
                self.gpa.destroy(conn);
                continue;
            }
            self.conns.append(self.gpa, conn) catch {
                self.conns_mutex.unlock(self.io);
                conn.stream.close(self.io);
                self.gpa.destroy(conn);
                continue;
            };
            conn.thread = std.Thread.spawn(.{}, connThreadMain, .{conn}) catch {
                _ = self.conns.pop();
                self.conns_mutex.unlock(self.io);
                conn.stream.close(self.io);
                self.gpa.destroy(conn);
                continue;
            };
            self.conns_mutex.unlock(self.io);
        }
    }

    fn reapFinishedConns(self: *VaultProxyServer) void {
        self.conns_mutex.lockUncancelable(self.io);
        defer self.conns_mutex.unlock(self.io);

        var i: usize = 0;
        while (i < self.conns.items.len) {
            if (self.conns.items[i].finished.load(.acquire)) {
                const c = self.conns.swapRemove(i);
                c.deinitAndJoin();
            } else {
                i += 1;
            }
        }
    }

    fn connThreadMain(conn: *ProxyConn) void {
        defer conn.finished.store(true, .release);
        conn.srv.handleConnection(conn);
    }

    fn handleConnection(self: *VaultProxyServer, conn: *ProxyConn) void {
        defer _ = std.c.shutdown(conn.stream.socket.handle, 1); // SHUT_WR: emit TCP FIN after response flush

        var read_buf: [4096]u8 = undefined;
        var write_buf: [4096]u8 = undefined;
        var s_reader = conn.stream.reader(self.io, &read_buf);
        var s_writer = conn.stream.writer(self.io, &write_buf);
        const r = &s_reader.interface;
        const w = &s_writer.interface;

        var arena_state = std.heap.ArenaAllocator.init(self.gpa);
        defer arena_state.deinit();
        const arena = arena_state.allocator();

        const req = parseHttpRequest(arena, r) catch |err| {
            switch (err) {
                error.EndOfStream => return,
                error.HeadersTooLarge => writeErrorResponse(w, 431, "Request Header Fields Too Large", "headers too large") catch {},
                error.BodyTooLarge => writeErrorResponse(w, 413, "Content Too Large", "request body exceeds limit") catch {},
                error.MethodNotAllowed => writeErrorResponse(w, 405, "Method Not Allowed", "unsupported HTTP method") catch {},
                else => writeErrorResponse(w, 400, "Bad Request", "malformed HTTP request") catch {},
            }
            w.flush() catch {};
            return;
        };

        // 1. Constant-time token authentication BEFORE any header/forwarding work.
        const token = req.proxy_token orelse {
            writeErrorResponse(w, 401, "Unauthorized", "missing proxy token") catch {};
            w.flush() catch {};
            return;
        };
        if (!self.authenticateToken(token)) {
            writeErrorResponse(w, 401, "Unauthorized", "invalid proxy token") catch {};
            w.flush() catch {};
            return;
        }
        const secret_ref = req.secret_ref orelse {
            writeErrorResponse(w, 400, "Bad Request", "missing secret ref") catch {};
            w.flush() catch {};
            return;
        };
        const target_url = req.target_url orelse {
            writeErrorResponse(w, 400, "Bad Request", "missing target url") catch {};
            w.flush() catch {};
            return;
        };

        switch (self.authorizeToken(token, secret_ref)) {
            .unauthorized => {
                writeErrorResponse(w, 401, "Unauthorized", "invalid proxy token") catch {};
                w.flush() catch {};
                return;
            },
            .forbidden => {
                writeErrorResponse(w, 403, "Forbidden", "secret ref not authorized for token") catch {};
                w.flush() catch {};
                return;
            },
            .authorized => {},
        }

        // 2. Forward through VaultProxy (host allowlist + SSRF + secret injection + StreamRedactor).
        var resp = self.proxy.execute(self.io, self.gpa, .{
            .secret_ref = secret_ref,
            .method = req.method,
            .url = target_url,
            .headers = req.fwd_headers,
            .body = req.body,
        }) catch |err| {
            const mapped: struct { code: u16, reason: []const u8, msg: []const u8 } = switch (err) {
                error.Eperm => .{ .code = 403, .reason = "Forbidden", .msg = "egress denied by vault policy" },
                error.Enoent => .{ .code = 404, .reason = "Not Found", .msg = "secret or host not found" },
                error.Etimedout => .{ .code = 504, .reason = "Gateway Timeout", .msg = "upstream timeout" },
                else => .{ .code = 502, .reason = "Bad Gateway", .msg = "upstream proxy error" },
            };
            writeErrorResponse(w, mapped.code, mapped.reason, mapped.msg) catch {};
            w.flush() catch {};
            return;
        };
        defer resp.deinit(self.gpa);

        writeProxyResponse(w, resp) catch {};
        w.flush() catch {};
    }
};

const ParsedHttpRequest = struct {
    method: egress.HttpMethod,
    proxy_token: ?[]const u8,
    secret_ref: ?[]const u8,
    target_url: ?[]const u8,
    fwd_headers: []const policy.HttpHeader,
    body: ?[]const u8,
};

const ParseError = error{
    EndOfStream,
    Malformed,
    HeadersTooLarge,
    BodyTooLarge,
    MethodNotAllowed,
    OutOfMemory,
};

fn readBoundedLine(
    arena: std.mem.Allocator,
    r: *std.Io.Reader,
    remaining_head: *usize,
) ParseError![]const u8 {
    if (remaining_head.* == 0) return error.HeadersTooLarge;
    var line_buf: std.ArrayList(u8) = .empty;
    while (true) {
        const b = r.takeByte() catch |err| switch (err) {
            error.EndOfStream => return if (line_buf.items.len == 0) error.EndOfStream else error.Malformed,
            else => return error.Malformed,
        };
        if (remaining_head.* == 0) return error.HeadersTooLarge;
        remaining_head.* -= 1;

        if (b == '\n') break;
        try line_buf.append(arena, b);
    }

    var slice = line_buf.items;
    if (slice.len > 0 and slice[slice.len - 1] == '\r') {
        slice = slice[0 .. slice.len - 1];
    }
    return slice;
}

fn parseHttpRequest(arena: std.mem.Allocator, r: *std.Io.Reader) ParseError!ParsedHttpRequest {
    var rem_head: usize = MAX_HTTP_HEAD_BYTES;
    const req_line = try readBoundedLine(arena, r, &rem_head);
    if (req_line.len == 0 or hasControlOrCrLf(req_line)) return error.Malformed;

    var parts = std.mem.tokenizeScalar(u8, req_line, ' ');
    const method_str = parts.next() orelse return error.Malformed;
    const target_path = parts.next() orelse return error.Malformed;
    const http_ver = parts.next() orelse return error.Malformed;
    if (parts.next() != null) return error.Malformed;
    _ = target_path;

    if (!std.mem.eql(u8, http_ver, "HTTP/1.1") and !std.mem.eql(u8, http_ver, "HTTP/1.0")) {
        return error.Malformed;
    }

    const method: egress.HttpMethod = if (std.mem.eql(u8, method_str, "GET"))
        .get
    else if (std.mem.eql(u8, method_str, "POST"))
        .post
    else if (std.mem.eql(u8, method_str, "PUT"))
        .put
    else if (std.mem.eql(u8, method_str, "PATCH"))
        .patch
    else if (std.mem.eql(u8, method_str, "DELETE"))
        .delete
    else if (std.mem.eql(u8, method_str, "HEAD"))
        .head
    else
        return error.MethodNotAllowed;

    var proxy_token: ?[]const u8 = null;
    var secret_ref: ?[]const u8 = null;
    var target_url: ?[]const u8 = null;
    var content_length: ?usize = null;
    var fwd_headers: std.ArrayList(policy.HttpHeader) = .empty;

    while (true) {
        const line = readBoundedLine(arena, r, &rem_head) catch |err| switch (err) {
            error.EndOfStream => return error.Malformed,
            else => return err,
        };
        if (line.len == 0) break;

        // Reject obs-fold leading whitespace & invalid header syntax.
        if (line[0] == ' ' or line[0] == '\t') return error.Malformed;
        const colon = std.mem.indexOfScalar(u8, line, ':') orelse return error.Malformed;
        const raw_name = line[0..colon];
        if (raw_name.len == 0 or hasInvalidHeaderName(raw_name)) return error.Malformed;
        const raw_val = std.mem.trim(u8, line[colon + 1 ..], " \t");
        if (hasControlOrCrLf(raw_val)) return error.Malformed;

        if (std.ascii.eqlIgnoreCase(raw_name, "transfer-encoding")) {
            return error.Malformed;
        } else if (std.ascii.eqlIgnoreCase(raw_name, "content-length")) {
            const parsed_len = std.fmt.parseInt(usize, raw_val, 10) catch return error.Malformed;
            if (content_length) |prev| {
                if (prev != parsed_len) return error.Malformed;
            }
            content_length = parsed_len;
        } else if (std.ascii.eqlIgnoreCase(raw_name, HEADER_PROXY_TOKEN)) {
            if (proxy_token != null) return error.Malformed;
            proxy_token = if (raw_val.len > 0) raw_val else null;
        } else if (std.ascii.eqlIgnoreCase(raw_name, HEADER_SECRET_REF)) {
            if (secret_ref != null) return error.Malformed;
            secret_ref = if (raw_val.len > 0) raw_val else null;
        } else if (std.ascii.eqlIgnoreCase(raw_name, HEADER_TARGET_URL)) {
            if (target_url != null) return error.Malformed;
            target_url = if (raw_val.len > 0) raw_val else null;
        } else if (!shouldStripForwardHeader(raw_name)) {
            try fwd_headers.append(arena, .{
                .name = raw_name,
                .value = raw_val,
            });
        }
    }

    const cl = content_length orelse 0;
    if (cl > MAX_HTTP_BODY_BYTES) return error.BodyTooLarge;

    const body_opt: ?[]const u8 = if (cl > 0) blk: {
        const body_buf = try arena.alloc(u8, cl);
        r.readSliceAll(body_buf) catch return error.Malformed;
        break :blk body_buf;
    } else null;

    return .{
        .method = method,
        .proxy_token = proxy_token,
        .secret_ref = secret_ref,
        .target_url = target_url,
        .fwd_headers = try fwd_headers.toOwnedSlice(arena),
        .body = body_opt,
    };
}

fn shouldStripForwardHeader(name: []const u8) bool {
    if (startsWithIgnoreCase(name, "x-octoii-")) return true;
    if (startsWithIgnoreCase(name, "proxy-")) return true;
    return std.ascii.eqlIgnoreCase(name, "host") or
        std.ascii.eqlIgnoreCase(name, "connection") or
        std.ascii.eqlIgnoreCase(name, "keep-alive") or
        std.ascii.eqlIgnoreCase(name, "transfer-encoding") or
        std.ascii.eqlIgnoreCase(name, "te") or
        std.ascii.eqlIgnoreCase(name, "trailer") or
        std.ascii.eqlIgnoreCase(name, "upgrade") or
        std.ascii.eqlIgnoreCase(name, "content-length");
}

fn startsWithIgnoreCase(haystack: []const u8, prefix: []const u8) bool {
    if (haystack.len < prefix.len) return false;
    return std.ascii.eqlIgnoreCase(haystack[0..prefix.len], prefix);
}

fn hasControlOrCrLf(s: []const u8) bool {
    for (s) |ch| {
        if (ch == '\r' or ch == '\n' or ch == 0 or (ch < 0x20 and ch != '\t') or ch == 0x7f) {
            return true;
        }
    }
    return false;
}

fn hasInvalidHeaderName(name: []const u8) bool {
    for (name) |ch| {
        if (ch <= 0x20 or ch >= 0x7f or ch == ':') return true;
    }
    return false;
}

fn writeErrorResponse(w: *std.Io.Writer, code: u16, reason: []const u8, body: []const u8) !void {
    try w.print(
        "HTTP/1.1 {d} {s}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {d}\r\nConnection: close\r\n\r\n{s}",
        .{ code, reason, body.len, body },
    );
}

fn writeProxyResponse(w: *std.Io.Writer, resp: egress.ProxyResponse) !void {
    const reason = reasonPhrase(resp.status_code);
    try w.print("HTTP/1.1 {d} {s}\r\n", .{ resp.status_code, reason });
    for (resp.headers) |h| {
        if (hasInvalidHeaderName(h.name) or hasControlOrCrLf(h.value)) continue;
        if (shouldStripForwardHeader(h.name)) continue;
        try w.print("{s}: {s}\r\n", .{ h.name, h.value });
    }
    try w.print("Content-Length: {d}\r\nConnection: close\r\n\r\n", .{resp.body.len});
    if (resp.body.len > 0) {
        try w.writeAll(resp.body);
    }
}

fn reasonPhrase(code: u16) []const u8 {
    return switch (code) {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        504 => "Gateway Timeout",
        else => "OK",
    };
}

// -------------------------------------------------------------------------
// Tests: Real Loopback TCP End-to-End Proxy Server
// -------------------------------------------------------------------------

fn sendLoopbackHttpRequest(
    io: std.Io,
    gpa: std.mem.Allocator,
    port_num: u16,
    raw_request: []const u8,
) ![]u8 {
    const addr = try std.Io.net.IpAddress.parseIp4("127.0.0.1", port_num);
    var st = try addr.connect(io, .{ .mode = .stream });
    defer st.close(io);

    var w_buf: [2048]u8 = undefined;
    var r_buf: [2048]u8 = undefined;
    var sw = st.writer(io, &w_buf);
    var sr = st.reader(io, &r_buf);

    try sw.interface.writeAll(raw_request);
    try sw.interface.flush();

    return try sr.interface.allocRemaining(gpa, .limited(4 * 1024 * 1024));
}

test "VaultProxyServer loopback TCP injects authorized secrets, redacts response, blocks 401/403 and SSRF" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    const secret_val = "sk-loopback-super-secret-xyz987654321";

    var store = policy.VaultStore.init(gpa);
    defer store.deinit();
    try store.putSecret(.{
        .secret_ref = "openai_api_key",
        .hosts = &.{"api.openai.com"},
        .injection = .bearer,
    }, secret_val);
    try store.putSecret(.{
        .secret_ref = "anthropic_api_key",
        .hosts = &.{"api.anthropic.com"},
        .injection = .bearer,
    }, "sk-ant-other-secret-123456");

    var mock = egress.MockTransport.init(gpa);
    defer mock.deinit();
    mock.status_code = 200;
    mock.response_chunks = &.{
        "{\"reply\":\"leaked ",
        secret_val[0..14],
        secret_val[14..],
        " done\"}",
    };

    const proxy = egress.VaultProxy.init(&store, mock.transport());
    var srv = try VaultProxyServer.start(io, gpa, &proxy);
    defer srv.deinit();

    const url = try srv.urlAlloc(gpa);
    defer gpa.free(url);
    try std.testing.expect(std.mem.startsWith(u8, url, "http://127.0.0.1:"));

    const tok = "proxy-tok-000111222333";
    try srv.registerToken(tok, &.{"openai_api_key"});

    // 1. Authorized token + allowed secret_ref -> 200 OK, upstream gets Authorization, response is redacted
    {
        const body = "{\"ping\":true}";
        const raw_req = try std.fmt.allocPrint(
            gpa,
            "POST /proxy HTTP/1.1\r\n" ++
                "Host: 127.0.0.1\r\n" ++
                "x-octoii-proxy-token: {s}\r\n" ++
                "x-octoii-secret-ref: openai_api_key\r\n" ++
                "x-octoii-target-url: https://api.openai.com/v1/chat\r\n" ++
                "X-Custom-Forward: yes\r\n" ++
                "Content-Length: {d}\r\n\r\n{s}",
            .{ tok, body.len, body },
        );
        defer gpa.free(raw_req);

        const raw_resp = try sendLoopbackHttpRequest(io, gpa, srv.port(), raw_req);
        defer gpa.free(raw_resp);

        try std.testing.expect(std.mem.startsWith(u8, raw_resp, "HTTP/1.1 200 OK\r\n"));
        try std.testing.expect(std.mem.indexOf(u8, raw_resp, secret_val) == null);
        try std.testing.expect(std.mem.indexOf(u8, raw_resp, "[REDACTED]") != null);
        try std.testing.expectEqualStrings("Bearer " ++ secret_val, mock.lastHeader("Authorization").?);
        try std.testing.expectEqualStrings("yes", mock.lastHeader("X-Custom-Forward").?);
        // x-octoii-* must be stripped before reaching upstream
        try std.testing.expectEqual(@as(?[]const u8, null), mock.lastHeader(HEADER_PROXY_TOKEN));
        try std.testing.expectEqual(@as(?[]const u8, null), mock.lastHeader(HEADER_SECRET_REF));
    }

    // 2. Missing or wrong token -> 401 Unauthorized
    {
        const no_tok_req =
            "GET /proxy HTTP/1.1\r\n" ++
            "x-octoii-secret-ref: openai_api_key\r\n" ++
            "x-octoii-target-url: https://api.openai.com/v1/models\r\n\r\n";
        const resp1 = try sendLoopbackHttpRequest(io, gpa, srv.port(), no_tok_req);
        defer gpa.free(resp1);
        try std.testing.expect(std.mem.startsWith(u8, resp1, "HTTP/1.1 401 Unauthorized\r\n"));

        const bad_tok_req =
            "GET /proxy HTTP/1.1\r\n" ++
            "x-octoii-proxy-token: wrong-token\r\n" ++
            "x-octoii-secret-ref: openai_api_key\r\n" ++
            "x-octoii-target-url: https://api.openai.com/v1/models\r\n\r\n";
        const resp2 = try sendLoopbackHttpRequest(io, gpa, srv.port(), bad_tok_req);
        defer gpa.free(resp2);
        try std.testing.expect(std.mem.startsWith(u8, resp2, "HTTP/1.1 401 Unauthorized\r\n"));
    }

    // 3. Unauthorized secret_ref for valid token -> 403 Forbidden
    {
        const unauth_sec_req = try std.fmt.allocPrint(
            gpa,
            "GET /proxy HTTP/1.1\r\n" ++
                "x-octoii-proxy-token: {s}\r\n" ++
                "x-octoii-secret-ref: anthropic_api_key\r\n" ++
                "x-octoii-target-url: https://api.anthropic.com/v1/messages\r\n\r\n",
            .{tok},
        );
        defer gpa.free(unauth_sec_req);

        const resp = try sendLoopbackHttpRequest(io, gpa, srv.port(), unauth_sec_req);
        defer gpa.free(resp);
        try std.testing.expect(std.mem.startsWith(u8, resp, "HTTP/1.1 403 Forbidden\r\n"));
    }

    // 4. SSRF target http://127.0.0.1:9999/... -> 403 Forbidden
    {
        const ssrf_req = try std.fmt.allocPrint(
            gpa,
            "GET /proxy HTTP/1.1\r\n" ++
                "x-octoii-proxy-token: {s}\r\n" ++
                "x-octoii-secret-ref: openai_api_key\r\n" ++
                "x-octoii-target-url: http://127.0.0.1:9999/latest/meta-data\r\n\r\n",
            .{tok},
        );
        defer gpa.free(ssrf_req);

        const resp = try sendLoopbackHttpRequest(io, gpa, srv.port(), ssrf_req);
        defer gpa.free(resp);
        try std.testing.expect(std.mem.startsWith(u8, resp, "HTTP/1.1 403 Forbidden\r\n"));
    }

    // 5. Token revocation immediately rejects subsequent use
    try std.testing.expect(srv.revokeToken(tok));
    const after_revoke = try std.fmt.allocPrint(
        gpa,
        "GET /proxy HTTP/1.1\r\n" ++
            "x-octoii-proxy-token: {s}\r\n" ++
            "x-octoii-secret-ref: openai_api_key\r\n" ++
            "x-octoii-target-url: https://api.openai.com/v1/models\r\n\r\n",
        .{tok},
    );
    defer gpa.free(after_revoke);
    const resp_rev = try sendLoopbackHttpRequest(io, gpa, srv.port(), after_revoke);
    defer gpa.free(resp_rev);
    try std.testing.expect(std.mem.startsWith(u8, resp_rev, "HTTP/1.1 401 Unauthorized\r\n"));
}
