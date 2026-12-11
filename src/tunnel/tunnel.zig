//! Safe, idiomatic Zig 0.17.1 wrapper around `octoii-tunnel-ffi` (E2EE QUIC).
//!
//! All C-owned handles (`Tunnel`, `Session`, `FramedStream`) expose explicit `deinit()`
//! and copy returned byte buffers into the caller's `std.mem.Allocator` before freeing
//! the Rust-allocated FFI buffer.

const std = @import("std");
const c = @import("octoii_tunnel_c");

pub const PeerId = [32]u8;
pub const SecretSeed = [32]u8;

pub const Error = error{
    InvalidArg,
    BindFailed,
    ConnectFailed,
    SessionError,
    FrameError,
    Eof,
    Timeout,
    Closed,
    Internal,
    OutOfMemory,
};

pub const StreamPriority = enum(u32) {
    urgent = c.OCTOII_STREAM_PRIORITY_URGENT,
    interactive = c.OCTOII_STREAM_PRIORITY_INTERACTIVE,
    bulk = c.OCTOII_STREAM_PRIORITY_BULK,
};

pub const AdmitFn = *const fn (
    peer_id: [*c]const u8,
    alpn: [*c]const u8,
    alpn_len: usize,
    ctx: ?*anyopaque,
) callconv(.c) bool;

pub const BindConfig = struct {
    secret_seed: ?*const SecretSeed = null,
    alpn: ?[]const u8 = null,
    enable_ice: bool = false,
    admit_cb: ?AdmitFn = null,
    admit_ctx: ?*anyopaque = null,
};

fn mapStatus(status: c.OctoiiTunnelStatus) Error!void {
    return switch (status) {
        c.OCTOII_TUNNEL_OK => {},
        c.OCTOII_TUNNEL_INVALID_ARG => error.InvalidArg,
        c.OCTOII_TUNNEL_BIND_FAILED => error.BindFailed,
        c.OCTOII_TUNNEL_CONNECT_FAILED => error.ConnectFailed,
        c.OCTOII_TUNNEL_SESSION_ERROR => error.SessionError,
        c.OCTOII_TUNNEL_FRAME_ERROR => error.FrameError,
        c.OCTOII_TUNNEL_EOF => error.Eof,
        c.OCTOII_TUNNEL_TIMEOUT => error.Timeout,
        c.OCTOII_TUNNEL_CLOSED => error.Closed,
        else => error.Internal,
    };
}

fn takeOwnedBytes(gpa: std.mem.Allocator, ptr: ?[*]u8, len: usize) Error![]u8 {
    if (ptr == null or len == 0) {
        return try gpa.alloc(u8, 0);
    }
    defer c.octoii_tunnel_bytes_free(ptr, len);
    return try gpa.dupe(u8, ptr.?[0..len]);
}

/// Copies the thread-local last FFI error string into `gpa`. Caller owns returned slice.
pub fn lastError(gpa: std.mem.Allocator) Error![]u8 {
    var ptr: ?[*]u8 = null;
    var len: usize = 0;
    c.octoii_tunnel_last_error(&ptr, &len);
    return takeOwnedBytes(gpa, ptr, len);
}

pub const Tunnel = struct {
    raw: *c.OctoiiTunnel,

    pub fn bind(cfg: BindConfig) Error!Tunnel {
        const alpn_slice = cfg.alpn orelse &[_]u8{};
        const c_cfg: c.OctoiiTunnelConfig = .{
            .secret_seed = if (cfg.secret_seed) |s| @ptrCast(s) else null,
            .alpn = if (cfg.alpn != null and alpn_slice.len > 0) alpn_slice.ptr else null,
            .alpn_len = alpn_slice.len,
            .enable_ice = cfg.enable_ice,
            .admit_cb = cfg.admit_cb,
            .admit_ctx = cfg.admit_ctx,
        };
        var raw: ?*c.OctoiiTunnel = null;
        try mapStatus(c.octoii_tunnel_bind(&c_cfg, &raw));
        return .{ .raw = raw orelse return error.Internal };
    }

    pub fn peerId(self: *const Tunnel) Error!PeerId {
        var out: PeerId = undefined;
        try mapStatus(c.octoii_tunnel_peer_id(self.raw, &out));
        return out;
    }

    /// Returns serialized `PeerAddr` JSON owned by `gpa`.
    pub fn addrJson(self: *const Tunnel, gpa: std.mem.Allocator) Error![]u8 {
        var ptr: ?[*]u8 = null;
        var len: usize = 0;
        try mapStatus(c.octoii_tunnel_addr_json(self.raw, &ptr, &len));
        return takeOwnedBytes(gpa, ptr, len);
    }

    pub fn connect(self: *const Tunnel, peer_addr_json: []const u8, alpn: []const u8) Error!Session {
        var raw_sess: ?*c.OctoiiTunnelSession = null;
        try mapStatus(c.octoii_tunnel_connect(
            self.raw,
            peer_addr_json.ptr,
            peer_addr_json.len,
            alpn.ptr,
            alpn.len,
            &raw_sess,
        ));
        return .{ .raw = raw_sess orelse return error.Internal };
    }

    pub fn acceptSession(self: *const Tunnel, timeout_ms: u64) Error!Session {
        var raw_sess: ?*c.OctoiiTunnelSession = null;
        try mapStatus(c.octoii_tunnel_accept_session(self.raw, timeout_ms, &raw_sess));
        return .{ .raw = raw_sess orelse return error.Internal };
    }

    pub fn disconnectPeer(self: *const Tunnel, peer_id: PeerId) Error!void {
        var copy = peer_id;
        try mapStatus(c.octoii_tunnel_disconnect_peer(self.raw, &copy));
    }

    pub fn close(self: *Tunnel) void {
        c.octoii_tunnel_close(self.raw);
    }

    pub fn deinit(self: *Tunnel) void {
        c.octoii_tunnel_free(self.raw);
    }
};

pub const Session = struct {
    raw: *c.OctoiiTunnelSession,

    pub fn peerId(self: *const Session) Error!PeerId {
        var out: PeerId = undefined;
        try mapStatus(c.octoii_tunnel_session_peer_id(self.raw, &out));
        return out;
    }

    pub fn openStream(self: *const Session, priority: StreamPriority, max_frame_len: usize) Error!FramedStream {
        var raw_stream: ?*c.OctoiiFramedStream = null;
        try mapStatus(c.octoii_tunnel_session_open_stream(
            self.raw,
            @backingInt(priority),
            max_frame_len,
            &raw_stream,
        ));
        return .{ .raw = raw_stream orelse return error.Internal };
    }

    pub fn acceptStream(self: *const Session, max_frame_len: usize) Error!FramedStream {
        var raw_stream: ?*c.OctoiiFramedStream = null;
        try mapStatus(c.octoii_tunnel_session_accept_stream(
            self.raw,
            max_frame_len,
            &raw_stream,
        ));
        return .{ .raw = raw_stream orelse return error.Internal };
    }

    pub fn close(self: *const Session, code: u32, reason: []const u8) void {
        c.octoii_tunnel_session_close(
            self.raw,
            code,
            if (reason.len > 0) reason.ptr else null,
            reason.len,
        );
    }

    pub fn deinit(self: *Session) void {
        c.octoii_tunnel_session_free(self.raw);
    }
};

pub const FramedStream = struct {
    raw: *c.OctoiiFramedStream,

    pub fn send(self: *FramedStream, payload: []const u8) Error!void {
        try mapStatus(c.octoii_tunnel_stream_send(
            self.raw,
            if (payload.len > 0) payload.ptr else null,
            payload.len,
        ));
    }

    /// Receives one length-prefixed frame, returning `null` on clean EOF.
    /// Caller owns the returned slice and must free it with `gpa`.
    pub fn recv(self: *FramedStream, gpa: std.mem.Allocator) Error!?[]u8 {
        var ptr: ?[*]u8 = null;
        var len: usize = 0;
        const status = c.octoii_tunnel_stream_recv(self.raw, &ptr, &len);
        if (status == c.OCTOII_TUNNEL_EOF) {
            return null;
        }
        try mapStatus(status);
        return try takeOwnedBytes(gpa, ptr, len);
    }

    pub fn finish(self: *FramedStream) Error!void {
        try mapStatus(c.octoii_tunnel_stream_finish(self.raw));
    }

    pub fn deinit(self: *FramedStream) void {
        c.octoii_tunnel_stream_free(self.raw);
    }
};

test "zig-to-zig E2EE QUIC handshake, admission, framed stream, and revocation" {
    const gpa = std.testing.allocator;
    const alpn = "octoii/v1";

    const Gate = struct {
        allow: std.atomic.Value(bool) = .init(true),

        fn admit(
            _: [*c]const u8,
            _: [*c]const u8,
            _: usize,
            ctx: ?*anyopaque,
        ) callconv(.c) bool {
            const self: *@This() = @ptrCast(@alignCast(ctx.?));
            return self.allow.load(.seq_cst);
        }
    };

    var gate: Gate = .{};

    var server = try Tunnel.bind(.{
        .alpn = alpn,
        .enable_ice = false,
        .admit_cb = Gate.admit,
        .admit_ctx = &gate,
    });
    defer server.deinit();

    const server_addr = try server.addrJson(gpa);
    defer gpa.free(server_addr);

    var client = try Tunnel.bind(.{
        .enable_ice = false,
    });
    defer client.deinit();

    const client_peer = try client.peerId();

    var client_sess = try client.connect(server_addr, alpn);
    defer client_sess.deinit();

    var server_sess = try server.acceptSession(5_000);
    defer server_sess.deinit();

    const accepted_peer = try server_sess.peerId();
    try std.testing.expectEqualSlices(u8, &client_peer, &accepted_peer);

    var c_stream = try client_sess.openStream(.urgent, 1024 * 1024);
    defer c_stream.deinit();
    try c_stream.send("zig-0.17.1-quic-frame");

    var s_stream = try server_sess.acceptStream(1024 * 1024);
    defer s_stream.deinit();
    const rx = (try s_stream.recv(gpa)) orelse return error.Eof;
    defer gpa.free(rx);
    try std.testing.expectEqualStrings("zig-0.17.1-quic-frame", rx);

    try s_stream.send("pong-from-server");
    const reply = (try c_stream.recv(gpa)) orelse return error.Eof;
    defer gpa.free(reply);
    try std.testing.expectEqualStrings("pong-from-server", reply);

    // Live peer revocation via disconnectPeer.
    try server.disconnectPeer(client_peer);

    // Deny future connections via admission policy.
    gate.allow.store(false, .seq_cst);
    var client2 = try Tunnel.bind(.{ .enable_ice = false });
    defer client2.deinit();
    if (client2.connect(server_addr, alpn)) |sess| {
        var unexpected = sess;
        unexpected.deinit();
        // Server closes denied connections right after handshake; ensure no session is accepted.
        try std.testing.expectError(error.Timeout, server.acceptSession(200));
    } else |_| {}
}
