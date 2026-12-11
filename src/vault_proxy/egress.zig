//! RFC-0002 §1.1 & §4.2: Vault egress proxy combining policy authorization,
//! DNS-to-IP SSRF pinning, strict 3xx redirect blocking, pluggable HTTP transport
//! (`StdHttpTransport` over Zig 0.17.1 `std.http.Client` + `MockTransport`), and
//! chunk-boundary streaming secret redaction.

const std = @import("std");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;
const ssrf = @import("ssrf.zig");
const policy = @import("policy.zig");
const redact = @import("redact.zig");

pub const MAX_RESPONSE_BODY_BYTES: usize = 8 * 1024 * 1024;

pub const HttpMethod = enum(u8) {
    get = 0,
    post = 1,
    put = 2,
    patch = 3,
    delete = 4,
    head = 5,

    pub fn toStdMethod(self: HttpMethod) std.http.Method {
        return switch (self) {
            .get => .GET,
            .post => .POST,
            .put => .PUT,
            .patch => .PATCH,
            .delete => .DELETE,
            .head => .HEAD,
        };
    }
};

pub const TransportRequest = struct {
    method: HttpMethod,
    uri: std.Uri,
    host: []const u8,
    port: u16,
    resolved_ip: std.Io.net.IpAddress,
    headers: []const policy.HttpHeader,
    body: ?[]const u8,
    timeout_ms: u32,
};

pub const TransportResponseHead = struct {
    status_code: u16,
    headers: []policy.HttpHeader,

    pub fn deinit(self: *TransportResponseHead, gpa: std.mem.Allocator) void {
        for (self.headers) |h| {
            gpa.free(h.name);
            gpa.free(h.value);
        }
        if (self.headers.len > 0) gpa.free(self.headers);
        self.* = undefined;
    }
};

pub const TransportError = kernel_error.Error || std.mem.Allocator.Error;

pub const Transport = struct {
    ptr: *anyopaque,
    vtable: *const VTable,

    pub const VTable = struct {
        resolveHost: *const fn (
            ptr: *anyopaque,
            io: std.Io,
            host: []const u8,
            port: u16,
            allow_private: bool,
        ) TransportError!std.Io.net.IpAddress,
        send: *const fn (
            ptr: *anyopaque,
            io: std.Io,
            gpa: std.mem.Allocator,
            req: TransportRequest,
            redactor: *redact.StreamRedactor,
            out_body: *std.Io.Writer,
        ) TransportError!TransportResponseHead,
    };
};

pub const ProxyRequest = struct {
    secret_ref: []const u8,
    method: HttpMethod = .post,
    url: []const u8,
    headers: []const policy.HttpHeader = &.{},
    body: ?[]const u8 = null,
    timeout_ms: u32 = 30_000,
};

pub const ProxyResponse = struct {
    status_code: u16,
    headers: []policy.HttpHeader,
    body: []u8,

    pub fn deinit(self: *ProxyResponse, gpa: std.mem.Allocator) void {
        for (self.headers) |h| {
            gpa.free(h.name);
            gpa.free(h.value);
        }
        if (self.headers.len > 0) gpa.free(self.headers);
        gpa.free(self.body);
        self.* = undefined;
    }
};

pub const VaultProxy = struct {
    store: *const policy.VaultStore,
    transport: Transport,

    pub fn init(store: *const policy.VaultStore, transport: Transport) VaultProxy {
        return .{ .store = store, .transport = transport };
    }

    pub fn execute(
        self: VaultProxy,
        io: std.Io,
        gpa: std.mem.Allocator,
        req: ProxyRequest,
    ) TransportError!ProxyResponse {
        var auth = try self.store.authorizeAndInject(gpa, req.secret_ref, req.url, req.headers);
        defer auth.deinit();

        const resolved_ip = if (auth.literal_ip) |lit| blk: {
            var with_port = lit;
            with_port.setPort(auth.port);
            break :blk with_port;
        } else try self.transport.vtable.resolveHost(
            self.transport.ptr,
            io,
            auth.host,
            auth.port,
            auth.allow_private,
        );

        // Always re-check resolved IP regardless of transport implementation (fail-closed SSRF guard).
        try ssrf.validateIpAddress(resolved_ip, auth.allow_private);

        var redactor = redact.StreamRedactor.init(auth.redact_secrets);
        defer redactor.deinit(gpa);

        var body_aw: std.Io.Writer.Allocating = .init(gpa);
        errdefer body_aw.deinit();

        var resp_head = try self.transport.vtable.send(
            self.transport.ptr,
            io,
            gpa,
            .{
                .method = req.method,
                .uri = auth.uri,
                .host = auth.host,
                .port = auth.port,
                .resolved_ip = resolved_ip,
                .headers = auth.headers,
                .body = req.body,
                .timeout_ms = req.timeout_ms,
            },
            &redactor,
            &body_aw.writer,
        );
        errdefer resp_head.deinit(gpa);

        redactor.flush(&body_aw.writer) catch return error.Einternal;

        // Explicitly reject cross-origin 3xx redirects so credentials can never leak across hops.
        if (resp_head.status_code >= 300 and resp_head.status_code < 400) {
            return error.Eperm;
        }

        // Redact echoed secrets from response headers too.
        for (resp_head.headers) |*h| {
            const cleaned = try redact.StreamRedactor.redactAlloc(gpa, auth.redact_secrets, h.value);
            gpa.free(h.value);
            h.value = cleaned;
        }

        const owned_body = try body_aw.toOwnedSlice();
        return .{
            .status_code = resp_head.status_code,
            .headers = resp_head.headers,
            .body = owned_body,
        };
    }
};

/// Production HTTP/HTTPS transport built on Zig 0.17.1 `std.http.Client`:
/// - Pins TCP connection to the SSRF-validated `resolved_ip` while preserving TLS SNI &
///   certificate hostname verification against `req.host`.
/// - Disables HTTP redirects (`.not_allowed`) and passes headers via `.privileged_headers`.
pub const StdHttpTransport = struct {
    client: *std.http.Client,

    pub fn init(client: *std.http.Client) StdHttpTransport {
        return .{ .client = client };
    }

    pub fn transport(self: *StdHttpTransport) Transport {
        return .{
            .ptr = @ptrCast(self),
            .vtable = &vtable_impl,
        };
    }

    const vtable_impl: Transport.VTable = .{
        .resolveHost = resolveHostImpl,
        .send = sendImpl,
    };

    fn resolveHostImpl(
        _: *anyopaque,
        io: std.Io,
        host: []const u8,
        port: u16,
        allow_private: bool,
    ) TransportError!std.Io.net.IpAddress {
        return try ssrf.resolveAndValidateHost(io, host, port, allow_private);
    }

    fn sendImpl(
        ptr: *anyopaque,
        io: std.Io,
        gpa: std.mem.Allocator,
        req: TransportRequest,
        redactor: *redact.StreamRedactor,
        out_body: *std.Io.Writer,
    ) TransportError!TransportResponseHead {
        const self: *StdHttpTransport = @ptrCast(@alignCast(ptr));

        const protocol = std.http.Client.Protocol.fromUri(req.uri) orelse return error.Eperm;
        var orig_host_buf: [std.Io.net.HostName.max_len]u8 = undefined;
        const orig_host = std.Io.net.HostName.fromUri(req.uri, &orig_host_buf) catch return error.Eperm;

        const http_headers = try gpa.alloc(std.http.Header, req.headers.len);
        defer gpa.free(http_headers);
        for (req.headers, 0..) |h, i| {
            http_headers[i] = .{ .name = h.name, .value = h.value };
        }

        // Pre-populate system CA bundle & `client.now` before `connectTcpOptions(.tls)` so
        // `Connection.Tls.create` never hits an uninitialized `client.now.?` assertion.
        if (protocol == .tls) tls_ca: {
            if (std.http.Client.disable_tls) return error.Eperm;
            {
                self.client.ca_bundle_lock.lockShared(io) catch return error.Einternal;
                defer self.client.ca_bundle_lock.unlockShared(io);
                if (self.client.now != null) break :tls_ca;
            }
            var bundle: std.crypto.Certificate.Bundle = .empty;
            defer bundle.deinit(self.client.allocator);
            const now = std.Io.Clock.real.now(io);
            bundle.rescan(self.client.allocator, io, now) catch return error.Einternal;
            self.client.ca_bundle_lock.lock(io) catch return error.Einternal;
            defer self.client.ca_bundle_lock.unlock(io);
            self.client.now = now;
            std.mem.swap(std.crypto.Certificate.Bundle, &self.client.ca_bundle, &bundle);
        }

        var conn: ?*std.http.Client.Connection = null;
        const using_proxy = switch (protocol) {
            .plain => self.client.http_proxy != null,
            .tls => self.client.https_proxy != null,
        };
        if (!using_proxy) {
            var ip_buf: [64]u8 = undefined;
            const ip_str = switch (req.resolved_ip) {
                .ip4 => |v4| std.fmt.bufPrint(&ip_buf, "{d}.{d}.{d}.{d}", .{ v4.bytes[0], v4.bytes[1], v4.bytes[2], v4.bytes[3] }) catch return error.Einternal,
                .ip6 => |v6| blk: {
                    const hex = std.fmt.bytesToHex(v6.bytes, .lower);
                    break :blk std.fmt.bufPrint(&ip_buf, "{s}:{s}:{s}:{s}:{s}:{s}:{s}:{s}", .{
                        hex[0..4], hex[4..8], hex[8..12], hex[12..16], hex[16..20], hex[20..24], hex[24..28], hex[28..32],
                    }) catch return error.Einternal;
                },
            };
            const ip_hn = std.Io.net.HostName.init(ip_str) catch return error.Einternal;
            conn = self.client.connectTcpOptions(.{
                .host = ip_hn,
                .port = req.port,
                .protocol = protocol,
                .proxied_host = orig_host,
                .proxied_port = req.port,
            }) catch return error.Einternal;
        }
        var conn_handed_off = false;
        errdefer if (!conn_handed_off) {
            if (conn) |c| {
                c.closing = true;
                self.client.connection_pool.release(c, self.client.io);
            }
        };

        var http_req = self.client.request(req.method.toStdMethod(), req.uri, .{
            .connection = conn,
            .redirect_behavior = .not_allowed,
            .privileged_headers = http_headers,
            .keep_alive = false,
        }) catch return error.Einternal;
        conn_handed_off = true;
        defer http_req.deinit();

        if (req.body) |body| {
            http_req.sendBodyComplete(@constCast(body)) catch return error.Einternal;
        } else {
            http_req.sendBodiless() catch return error.Einternal;
        }

        var response = http_req.receiveHead(&.{}) catch return error.Einternal;

        var resp_headers: std.ArrayList(policy.HttpHeader) = .empty;
        errdefer {
            for (resp_headers.items) |h| {
                gpa.free(h.name);
                gpa.free(h.value);
            }
            resp_headers.deinit(gpa);
        }
        var hit = response.head.iterateHeaders();
        while (hit.next()) |h| {
            try resp_headers.append(gpa, .{
                .name = try gpa.dupe(u8, h.name),
                .value = try gpa.dupe(u8, h.value),
            });
        }

        var transfer_buf: [4096]u8 = undefined;
        var reader = response.reader(&transfer_buf);
        var chunk_buf: [4096]u8 = undefined;
        var total: usize = 0;
        while (true) {
            var vecs = [_][]u8{&chunk_buf};
            const n = reader.readVec(&vecs) catch |err| switch (err) {
                error.EndOfStream => break,
                error.ReadFailed => return error.Einternal,
            };
            if (n == 0) break;
            total += n;
            if (total > MAX_RESPONSE_BODY_BYTES) return error.Enospc;
            redactor.feed(gpa, chunk_buf[0..n], out_body) catch return error.Einternal;
        }

        return .{
            .status_code = @backingInt(response.head.status),
            .headers = try resp_headers.toOwnedSlice(gpa),
        };
    }
};

/// Deterministic offline transport for testing policy, DNS SSRF pinning, redirects, and chunked redaction.
pub const MockTransport = struct {
    pub const DnsEntry = struct {
        host: []const u8,
        ips: []const std.Io.net.IpAddress,
    };

    gpa: std.mem.Allocator,
    dns_entries: []const DnsEntry = &.{},
    status_code: u16 = 200,
    response_headers: []const policy.HttpHeader = &.{},
    response_chunks: []const []const u8 = &.{},
    calls: usize = 0,
    last_headers: []policy.HttpHeader = &.{},
    last_resolved_ip: ?std.Io.net.IpAddress = null,

    pub fn init(gpa: std.mem.Allocator) MockTransport {
        return .{ .gpa = gpa };
    }

    pub fn deinit(self: *MockTransport) void {
        self.clearRecordedHeaders();
        self.* = undefined;
    }

    fn clearRecordedHeaders(self: *MockTransport) void {
        for (self.last_headers) |h| {
            self.gpa.free(h.name);
            self.gpa.free(h.value);
        }
        if (self.last_headers.len > 0) self.gpa.free(self.last_headers);
        self.last_headers = &.{};
    }

    pub fn lastHeader(self: *const MockTransport, name: []const u8) ?[]const u8 {
        for (self.last_headers) |h| {
            if (std.ascii.eqlIgnoreCase(h.name, name)) return h.value;
        }
        return null;
    }

    pub fn transport(self: *MockTransport) Transport {
        return .{
            .ptr = @ptrCast(self),
            .vtable = &vtable_impl,
        };
    }

    const vtable_impl: Transport.VTable = .{
        .resolveHost = resolveHostImpl,
        .send = sendImpl,
    };

    fn resolveHostImpl(
        ptr: *anyopaque,
        _: std.Io,
        host: []const u8,
        port: u16,
        allow_private: bool,
    ) TransportError!std.Io.net.IpAddress {
        const self: *MockTransport = @ptrCast(@alignCast(ptr));
        for (self.dns_entries) |entry| {
            if (std.ascii.eqlIgnoreCase(entry.host, host)) {
                var chosen: ?std.Io.net.IpAddress = null;
                for (entry.ips) |ip| {
                    try ssrf.validateIpAddress(ip, allow_private);
                    if (chosen == null) {
                        var copy = ip;
                        copy.setPort(port);
                        chosen = copy;
                    }
                }
                return chosen orelse error.Enoent;
            }
        }
        return .{ .ip4 = .{ .bytes = .{ 93, 184, 216, 34 }, .port = port } };
    }

    fn sendImpl(
        ptr: *anyopaque,
        _: std.Io,
        gpa: std.mem.Allocator,
        req: TransportRequest,
        redactor: *redact.StreamRedactor,
        out_body: *std.Io.Writer,
    ) TransportError!TransportResponseHead {
        const self: *MockTransport = @ptrCast(@alignCast(ptr));
        self.calls += 1;
        self.last_resolved_ip = req.resolved_ip;

        self.clearRecordedHeaders();
        const rec = try self.gpa.alloc(policy.HttpHeader, req.headers.len);
        var rec_n: usize = 0;
        errdefer {
            for (rec[0..rec_n]) |h| {
                self.gpa.free(h.name);
                self.gpa.free(h.value);
            }
            self.gpa.free(rec);
        }
        for (req.headers, 0..) |h, i| {
            rec[i] = .{
                .name = try self.gpa.dupe(u8, h.name),
                .value = try self.gpa.dupe(u8, h.value),
            };
            rec_n += 1;
        }
        self.last_headers = rec;

        for (self.response_chunks) |ch| {
            redactor.feed(gpa, ch, out_body) catch return error.Einternal;
        }

        const out_hdrs = try gpa.alloc(policy.HttpHeader, self.response_headers.len);
        var hdr_n: usize = 0;
        errdefer {
            for (out_hdrs[0..hdr_n]) |h| {
                gpa.free(h.name);
                gpa.free(h.value);
            }
            gpa.free(out_hdrs);
        }
        for (self.response_headers, 0..) |h, i| {
            out_hdrs[i] = .{
                .name = try gpa.dupe(u8, h.name),
                .value = try gpa.dupe(u8, h.value),
            };
            hdr_n += 1;
        }

        return .{
            .status_code = self.status_code,
            .headers = out_hdrs,
        };
    }
};

test "VaultProxy end-to-end injects credentials, redacts chunked secrets, and blocks SSRF and redirects pre-egress" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var store = policy.VaultStore.init(gpa);
    defer store.deinit();

    try store.putSecret(.{
        .secret_ref = "openai",
        .hosts = &.{ "api.openai.com", "rebind.example", "169.254.169.254" },
        .injection = .bearer,
        .allow_private = false,
    }, "sk-super-secret-xyz");

    try store.putSecret(.{
        .secret_ref = "local_ollama",
        .hosts = &.{"127.0.0.1"},
        .allowed_schemes = &.{"http"},
        .injection = .{ .header = "X-Local-Key" },
        .allow_private = true,
    }, "local-tok-999");

    var mock = MockTransport.init(gpa);
    defer mock.deinit();
    mock.dns_entries = &.{
        .{
            .host = "api.openai.com",
            .ips = &.{.{ .ip4 = .{ .bytes = .{ 93, 184, 216, 34 }, .port = 443 } }},
        },
        .{
            .host = "rebind.example",
            .ips = &.{
                .{ .ip4 = .{ .bytes = .{ 93, 184, 216, 34 }, .port = 443 } },
                .{ .ip4 = .{ .bytes = .{ 169, 254, 169, 254 }, .port = 443 } },
            },
        },
    };
    mock.response_headers = &.{
        .{ .name = "X-Debug-Echo", .value = "leak sk-super-secret-xyz end" },
    };
    // Upstream echoes secret split across two chunk boundaries
    mock.response_chunks = &.{ "data: echo ", "sk-super-", "secret-xyz", " ok" };

    const proxy = VaultProxy.init(&store, mock.transport());

    // 1. Authorized request -> injects Bearer header, redacts chunked body AND header echo
    var resp = try proxy.execute(io, gpa, .{
        .secret_ref = "openai",
        .method = .post,
        .url = "https://api.openai.com/v1/responses",
        .body = "{\"input\":\"hi\"}",
    });
    defer resp.deinit(gpa);
    try std.testing.expectEqual(@as(u16, 200), resp.status_code);
    try std.testing.expectEqualStrings("Bearer sk-super-secret-xyz", mock.lastHeader("Authorization").?);
    try std.testing.expectEqualStrings("data: echo [REDACTED] ok", resp.body);
    try std.testing.expectEqualStrings("leak [REDACTED] end", resp.headers[0].value);
    try std.testing.expectEqual(@as(usize, 1), mock.calls);

    // 2. Unauthorized domain -> rejected BEFORE calling transport (`mock.calls` stays 1)
    try std.testing.expectError(error.Eperm, proxy.execute(io, gpa, .{
        .secret_ref = "openai",
        .url = "https://attacker.com/exfil",
    }));
    try std.testing.expectEqual(@as(usize, 1), mock.calls);

    // 3. SSRF literal metadata IP rejected even though host is in hosts list when `allow_private == false`
    try std.testing.expectError(error.Eperm, proxy.execute(io, gpa, .{
        .secret_ref = "openai",
        .url = "https://169.254.169.254/latest/meta-data",
    }));
    try std.testing.expectEqual(@as(usize, 1), mock.calls);

    // 4. DNS returning mixed public + metadata IP fails closed BEFORE send
    try std.testing.expectError(error.Eperm, proxy.execute(io, gpa, .{
        .secret_ref = "openai",
        .url = "https://rebind.example/v1/test",
    }));
    try std.testing.expectEqual(@as(usize, 1), mock.calls);

    // 5. Redirect 302 from upstream is rejected
    mock.status_code = 302;
    try std.testing.expectError(error.Eperm, proxy.execute(io, gpa, .{
        .secret_ref = "openai",
        .url = "https://api.openai.com/v1/responses",
    }));

    // 6. Explicit `allow_private = true` allows local loopback HTTP with custom header injection
    mock.status_code = 200;
    mock.response_chunks = &.{"{\"model\":\"qwen\"}"};
    mock.response_headers = &.{};
    var local_resp = try proxy.execute(io, gpa, .{
        .secret_ref = "local_ollama",
        .method = .get,
        .url = "http://127.0.0.1:11434/api/tags",
    });
    defer local_resp.deinit(gpa);
    try std.testing.expectEqualStrings("local-tok-999", mock.lastHeader("X-Local-Key").?);
    try std.testing.expectEqualStrings("{\"model\":\"qwen\"}", local_resp.body);
}
