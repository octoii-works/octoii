//! Native transport. Credentials are paired with the exact endpoint in user storage.
const std = @import("std");
const core = @import("octoii");
const provider = core.provider;
const Allocator = std.mem.Allocator;

pub fn auth(arena: Allocator, data: []const u8, name: []const u8, endpoint: []const u8) !?[]const u8 {
    if (data.len > core.config.max_bytes) return error.InvalidCredentials;
    const root = try std.json.parseFromSliceLeaky(std.json.Value, arena, data, .{});
    if (root != .object) return error.InvalidCredentials;
    const v = root.object.get(name) orelse return null;
    const record = try std.json.parseFromValueLeaky(struct { baseUrl: []const u8, apiKey: []const u8 }, arena, v, .{});
    if (!std.mem.eql(u8, record.baseUrl, endpoint)) return error.EndpointMismatch;
    if (!std.mem.startsWith(u8, endpoint, "https://")) return error.InsecureEndpoint;
    if (record.apiKey.len == 0 or record.apiKey.len > 4096) return error.InvalidCredentials;
    for (record.apiKey) |c| if (c <= 32 or c >= 127) return error.InvalidCredentials;
    return try std.mem.concat(arena, u8, &.{ "Bearer ", record.apiKey });
}

pub const Report = struct {
    usage: core.model.Usage = .{},
    retry_after_ms: u64 = 0,
    disconnected: bool = false,

    pub fn classify(self: Report, err: anyerror) core.thread.Failure {
        return switch (err) {
            error.RateLimited => .rate_limit,
            error.TemporaryProviderFailure => .temporary,
            error.ContextOverflow => .overflow,
            error.AuthenticationFailed => .authentication,
            error.QuotaExceeded => .quota,
            error.UserCancelled => .cancelled,
            error.Interrupted => if (self.disconnected) .transport else .interrupted,
            error.ConnectionRefused, error.ConnectionResetByPeer, error.ConnectionTimedOut, error.Timeout, error.ReadFailed, error.EndOfStream, error.HttpConnectionClosing, error.BrokenPipe => .transport,
            else => .invalid,
        };
    }
};

pub fn generate(client: *std.http.Client, arena: Allocator, binding: core.config.Provider, authorization: ?[]const u8, bytes: []const u8, observer: ?core.stream.Observer, report: *Report) !core.model.Response {
    report.* = .{};
    const proto = std.meta.stringToEnum(provider.Protocol, binding.protocol) orelse return error.UnsupportedProtocol;
    const suffix = if (proto == .responses) "/responses" else "/chat/completions";
    const url = try std.mem.concat(arena, u8, &.{ std.mem.trimEnd(u8, binding.baseUrl, "/"), suffix });
    var req = try client.request(.POST, try std.Uri.parse(url), .{
        .redirect_behavior = .unhandled,
        .headers = .{ .content_type = .{ .override = "application/json" }, .accept_encoding = .{ .override = "identity" }, .authorization = if (authorization) |token| .{ .override = token } else .omit },
    });
    defer req.deinit();
    req.transfer_encoding = .{ .content_length = bytes.len };
    var body = try req.sendBodyUnflushed(&.{});
    try body.writer.writeAll(bytes);
    try body.end();
    try req.connection.?.flush();
    var response = try req.receiveHead(&.{});
    const status = response.head.status;
    var headers = response.head.iterateHeaders();
    while (headers.next()) |h| {
        if (std.ascii.eqlIgnoreCase(h.name, "retry-after")) {
            // An unrecognized server minimum cannot safely be shortened.
            const seconds = std.fmt.parseInt(u64, h.value, 10) catch std.math.maxInt(u64);
            report.retry_after_ms = @max(report.retry_after_ms, seconds *| 1000);
        }
    }
    const sse = std.ascii.startsWithIgnoreCase(response.head.content_type orelse "", "text/event-stream");
    var buf: [8192]u8 = undefined;
    const reader = response.reader(&buf);
    if (status == .ok and sse) {
        var decoder: core.stream.Decoder = .{ .arena = arena, .protocol = proto, .observer = observer };
        defer report.usage = decoder.usage;
        while (true) {
            const chunk = reader.peekGreedy(1) catch |err| switch (err) {
                error.EndOfStream => break,
                else => return err,
            };
            try decoder.push(client.allocator, chunk);
            reader.toss(chunk.len);
        }
        return decoder.finish() catch |err| {
            report.disconnected = true;
            return err;
        };
    }
    const data = try reader.allocRemaining(arena, .limited(provider.max_response));
    if (status == .ok) {
        const root = try provider.parseEnvelope(arena, data);
        report.usage = try provider.usage(root, proto);
        return provider.decodeValue(arena, proto, root);
    }
    var code: []const u8 = "";
    if (provider.parseEnvelope(arena, data)) |root| {
        report.usage = provider.usage(root, proto) catch .{};
        if (root.object.get("error")) |detail| {
            code = (provider.optionalString(detail, "code") catch null) orelse
                (provider.optionalString(detail, "type") catch null) orelse "";
        }
    } else |err| if (err == error.OutOfMemory) return err;
    switch (status) {
        .bad_request, .unprocessable_entity => {
            if (std.mem.eql(u8, code, "context_length_exceeded")) return error.ContextOverflow;
            return error.ProviderFailed;
        },
        .unauthorized, .forbidden => return error.AuthenticationFailed,
        .too_many_requests => {
            if (std.mem.eql(u8, code, "insufficient_quota") or std.mem.eql(u8, code, "billing_hard_limit_reached")) return error.QuotaExceeded;
            return error.RateLimited;
        },
        .request_timeout, .internal_server_error, .bad_gateway, .service_unavailable, .gateway_timeout => return error.TemporaryProviderFailure,
        else => return error.ProviderFailed,
    }
}

test "credentials cannot follow an endpoint change" {
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    const data =
        \\{"test":{"baseUrl":"https://example.org/v1","apiKey":"fixture"}}
    ;
    try std.testing.expectError(error.EndpointMismatch, auth(arena.allocator(), data, "test", "https://another.example.org"));
    try std.testing.expectEqualStrings("Bearer fixture", (try auth(arena.allocator(), data, "test", "https://example.org/v1")).?);
}
