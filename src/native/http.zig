//! One HTTP exchange per model attempt. Secrets are injected only here.
const std = @import("std");
const model = @import("../model.zig");
const wire = @import("../model/provider.zig");
const stream = @import("../model/stream.zig");
const sse = @import("../model/sse.zig");
const Allocator = std.mem.Allocator;

pub const Credentials = struct {
    base_url: []const u8,
    api_key: []const u8,
    bearer: bool = false,

    pub fn fromJson(a: Allocator, bytes: []const u8, name: []const u8) !Credentials {
        try @import("../message/wire.zig").checkJsonBounds(a, bytes, 256 * 1024, 8192);
        const v = try std.json.parseFromSliceLeaky(std.json.Value, a, bytes, .{ .allocate = .alloc_always });
        const item = try wire.field(v, name);
        return .{ .base_url = try wire.string(item, "baseUrl"), .api_key = try wire.string(item, "apiKey") };
    }
    pub fn validate(self: Credentials, base: []const u8) !void {
        if (!std.mem.eql(u8, base, self.base_url)) return error.EndpointMismatch;
        if (!std.mem.startsWith(u8, base, "https://")) return error.InsecureEndpoint;
        if (self.api_key.len == 0 or self.api_key.len > 4096) return error.InvalidCredentials;
        for (self.api_key) |c| if (c <= 32 or c >= 127) return error.InvalidCredentials;
    }
};

pub const HttpProvider = struct {
    client: *std.http.Client,
    definition: model.ProviderDefinition,
    credentials: ?Credentials = null,
    streaming: bool = true,
    images: ?@import("../model/images.zig").Resolver = null,

    pub fn interface(self: *HttpProvider) wire.Provider {
        return .{ .id = self.definition.id, .context = self, .generate_fn = generate };
    }

    pub fn source(self: *const HttpProvider, a: Allocator, ref: model.ModelRef) ![]const u8 {
        const def = try self.definition.resolve(ref);
        const proto = def.protocol orelse self.definition.protocol;
        const url = try wire.endpoint(a, self.definition.base_url, proto);
        const descriptor = try std.json.Stringify.valueAlloc(a, .{ url, proto, ref, def, self.streaming }, .{});
        var hash: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(descriptor, &hash, .{});
        return a.dupe(u8, &std.fmt.bytesToHex(hash, .lower));
    }

    fn generate(ctx: *anyopaque, a: Allocator, request: stream.Request, observer: ?wire.Observer) !stream.Finished {
        const self: *HttpProvider = @ptrCast(@alignCast(ctx));
        const binding = request.source orelse return error.MissingProviderBinding;
        if (!std.mem.eql(u8, binding, try self.source(a, request.model))) return error.ProviderBindingMismatch;
        const def = try self.definition.resolve(request.model);
        const proto = def.protocol orelse self.definition.protocol;
        if (self.credentials) |c| try c.validate(self.definition.base_url);
        const url = try wire.endpoint(a, self.definition.base_url, proto);
        const body = wire.encodeWithImages(a, def, proto, request, self.streaming, self.images) catch |err| switch (err) {
            error.OutOfMemory => return err,
            error.ContextOverflow => return failed(.{ .kind = .context_overflow, .message = "Model input exceeds the context window." }, null),
            else => return failed(.{ .kind = .invalid_request, .message = @errorName(err) }, null),
        };
        var seen: model.Usage = .{};
        var result = self.exchange(a, proto, url, body, observer, &seen) catch |err| switch (err) {
            error.OutOfMemory, error.Canceled => return err,
            error.Truncated => stream.Finished{ .status = .incomplete, .usage = seen },
            error.Interrupted, error.ConnectionRefused, error.ConnectionResetByPeer, error.ReadFailed, error.EndOfStream, error.HttpConnectionClosing, error.BrokenPipe, error.UnknownHostName => failed(.{ .kind = .network, .message = "Model connection interrupted." }, seen),
            error.Timeout, error.ConnectionTimedOut => failed(.{ .kind = .timeout, .message = "Model transport timed out." }, seen),
            else => failed(.{ .kind = .protocol, .message = @errorName(err) }, seen),
        };
        if (result.usage) |*u| {
            if (u.total == null and u.input != null and u.output != null and u.cache_read != null and u.cache_write != null) {
                const sum = @as(u128, u.input.?) + u.output.? + u.cache_read.? + u.cache_write.?;
                u.total = std.math.cast(u64, sum);
            }
            if (def.pricing) |prices| if (prices.estimate(u.*)) |cost| {
                u.cost = cost;
            };
        }
        return result;
    }

    fn exchange(self: *HttpProvider, a: Allocator, proto: model.Protocol, url: []const u8, bytes: []const u8, observer: ?wire.Observer, seen: *model.Usage) !stream.Finished {
        const key = if (self.credentials) |c| c.api_key else "";
        const headers = [_]std.http.Header{
            .{ .name = "anthropic-version", .value = "2023-06-01" },
            .{ .name = "x-api-key", .value = key },
        };
        const use_key_header = proto == .messages and !(self.credentials != null and self.credentials.?.bearer);
        const bearer = if (key.len != 0 and !use_key_header) try std.mem.concat(a, u8, &.{ "Bearer ", key }) else null;
        var req = try self.client.request(.POST, try std.Uri.parse(url), .{
            .redirect_behavior = .unhandled,
            .keep_alive = false,
            .headers = .{ .content_type = .{ .override = "application/json" }, .accept_encoding = .{ .override = "identity" }, .authorization = if (bearer) |token| .{ .override = token } else .omit },
            .extra_headers = if (proto == .messages) headers[0..if (key.len != 0 and use_key_header) @as(usize, 2) else 1] else &.{},
        });
        defer req.deinit();
        req.transfer_encoding = .{ .content_length = bytes.len };
        var body = try req.sendBodyUnflushed(&.{});
        try body.writer.writeAll(bytes);
        try body.end();
        try req.connection.?.flush();
        var response = try req.receiveHead(&.{});
        const status = @backingInt(response.head.status);
        var retry_after: ?u64 = null;
        var it = response.head.iterateHeaders();
        while (it.next()) |header| {
            if (std.ascii.eqlIgnoreCase(header.name, "retry-after")) {
                const seconds = std.fmt.parseInt(u64, header.value, 10) catch std.math.maxInt(u64);
                retry_after = @max(retry_after orelse 0, seconds *| 1000);
            }
        }
        const streaming = std.ascii.startsWithIgnoreCase(response.head.content_type orelse "", "text/event-stream");
        var buffer: [8192]u8 = undefined;
        const reader = response.reader(&buffer);
        if (status == 200 and streaming) {
            var decoder: sse.Decoder = .{ .arena = a, .protocol = proto, .observer = observer };
            defer seen.* = decoder.usage;
            while (true) {
                const chunk = reader.peekGreedy(1) catch |err| switch (err) {
                    error.EndOfStream => break,
                    else => return err,
                };
                try decoder.push(self.client.allocator, chunk);
                reader.toss(chunk.len);
                // A complete protocol terminal is sufficient on a non-reused
                // connection. Some gateways keep the SSE socket open.
                if (decoder.result != null and decoder.line.items.len == 0 and decoder.data.items.len == 0) break;
            }
            return decoder.finish();
        }
        const data = try reader.allocRemaining(a, .limited(wire.max_response));
        if (status == 200) {
            const root = try wire.parseEnvelope(a, data);
            seen.* = try wire.usage(root, proto);
            return wire.decodeValue(a, proto, root);
        }
        var code: []const u8 = "";
        if (wire.parseEnvelope(a, data)) |root| {
            seen.* = wire.usage(root, proto) catch .{};
            if (root.object.get("error")) |detail| {
                code = (wire.optionalString(detail, "code") catch null) orelse (wire.optionalString(detail, "type") catch null) orelse "";
            }
        } else |err| if (err == error.OutOfMemory) return err;
        return failed(classify(status, code, retry_after), seen.*);
    }
};

fn failed(failure: model.ModelError, usage: ?model.Usage) stream.Finished {
    return .{ .status = .failed, .failure = failure, .usage = usage };
}

pub fn classify(status: u16, code: []const u8, retry_after: ?u64) model.ModelError {
    const Kind = @FieldType(model.ModelError, "kind");
    const kind: Kind = if (std.mem.eql(u8, code, "insufficient_quota") or std.mem.eql(u8, code, "billing_hard_limit_reached") or status == 402) .quota else if (std.mem.eql(u8, code, "context_length_exceeded")) .context_overflow else switch (status) {
        401, 403 => .authentication,
        408 => .timeout,
        429 => .rate_limit,
        500, 502, 503, 504, 529 => .overloaded,
        400, 404, 422 => .invalid_request,
        else => .unknown,
    };
    return .{ .kind = kind, .message = @tagName(kind), .status = status, .retry_after_ms = retry_after };
}
