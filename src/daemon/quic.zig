//! RFC-0002 & RFC-0005: Remote E2EE QUIC transport server & client over `tunnel.Tunnel` (`octoii/v1`).
//!
//! Security guarantees:
//! - Handshake `admit_cb` rejects wrong ALPNs and revoked actors (`mk.isActorRevoked`)
//! - Remote peers MUST present a non-empty valid `SignedGrant` chain (`grant_chain.len > 0`)
//! - Cryptographically binds `leaf.subject == ActorId(session.peerId())` (prevents grant replay)
//! - Tracks every active peer's actor & delegation chain `GrantId`s so `grant_revoke`
//!   instantly closes & disconnects live sessions via `QuicServer.onRevoke`.
//! - Encodes/decodes raw canonical CBOR `WireFrame` directly over `FramedStream`
//!   (no redundant 4-byte prefix; write mutex prevents stream interleaving).

const std = @import("std");
const core = @import("../core/root.zig");
const protocol = @import("../protocol/root.zig");
const tunnel = @import("../tunnel/tunnel.zig");
const kernel_mod = @import("kernel.zig");
const session_loop = @import("session_loop.zig");

pub const QuicServerConfig = struct {
    secret_seed: ?tunnel.SecretSeed = null,
    enable_ice: bool = false,
};

const QuicConn = struct {
    server: *QuicServer,
    io: std.Io,
    gpa: std.mem.Allocator,
    peer_id: tunnel.PeerId,
    actor_id: core.ActorId,
    session: tunnel.Session,
    stream: ?tunnel.FramedStream = null,
    grant_ids: std.ArrayList(core.GrantId) = .empty,
    write_mutex: std.Io.Mutex = .init,
    closed: std.atomic.Value(bool) = .init(false),
    finished: std.atomic.Value(bool) = .init(false),
    thread: ?std.Thread = null,

    const frame_io_vtable: session_loop.FrameIo.VTable = .{
        .recvFrame = recvFrameCb,
        .sendFrame = sendFrameCb,
        .close = closeCb,
    };

    fn frameIo(self: *QuicConn) session_loop.FrameIo {
        return .{
            .ptr = @ptrCast(self),
            .vtable = &frame_io_vtable,
        };
    }

    fn close(self: *QuicConn) void {
        if (self.closed.swap(true, .acq_rel)) return;
        self.session.close(0, "closed");
    }

    fn deinitAndJoin(self: *QuicConn) void {
        self.close();
        if (self.thread) |t| t.join();
        // `stream` is destroyed inside `clientThreadMain` (or here if thread failed to spawn).
        // `session` is ALWAYS destroyed here strictly after `t.join()` & removal from `self.conns`
        // so concurrent `onRevoke()`/`disconnectPeer()`/`deinit()` can never UAF `session.close()`.
        if (self.stream) |*st| {
            st.deinit();
            self.stream = null;
        }
        self.session.deinit();
        self.grant_ids.deinit(self.gpa);
        self.gpa.destroy(self);
    }

    fn recvFrameCb(ptr: *anyopaque, gpa: std.mem.Allocator) anyerror!?protocol.ParsedFrame {
        const self: *QuicConn = @ptrCast(@alignCast(ptr));
        if (self.closed.load(.acquire)) return null;
        const st = &(self.stream orelse return null);
        const bytes_opt = st.recv(gpa) catch |err| switch (err) {
            tunnel.Error.Closed, tunnel.Error.SessionError, tunnel.Error.FrameError => return null,
            else => return err,
        };
        const bytes = bytes_opt orelse return null;
        defer gpa.free(bytes);
        if (bytes.len > protocol.MAX_WIRE_FRAME_BYTES) return error.FrameTooLarge;
        return try protocol.decodeFrame(gpa, bytes);
    }

    fn sendFrameCb(ptr: *anyopaque, gpa: std.mem.Allocator, frame: protocol.WireFrame) anyerror!void {
        const self: *QuicConn = @ptrCast(@alignCast(ptr));
        if (self.closed.load(.acquire)) return error.Closed;
        const st = &(self.stream orelse return error.Closed);

        const payload = try protocol.encodeFrame(gpa, frame);
        defer gpa.free(payload);

        self.write_mutex.lockUncancelable(self.io);
        defer self.write_mutex.unlock(self.io);
        if (self.closed.load(.acquire)) return error.Closed;
        try st.send(payload);
    }

    fn closeCb(ptr: *anyopaque) void {
        const self: *QuicConn = @ptrCast(@alignCast(ptr));
        self.close();
    }

    fn onGrantChainCb(ctx: ?*anyopaque, chain: []const core.SignedGrant) bool {
        const self: *QuicConn = @ptrCast(@alignCast(ctx orelse return false));
        if (self.closed.load(.acquire) or self.server.shutdown.load(.acquire)) return false;

        self.server.peers_mutex.lockUncancelable(self.server.io);
        defer self.server.peers_mutex.unlock(self.server.io);
        if (self.closed.load(.acquire) or self.server.shutdown.load(.acquire)) return false;

        self.grant_ids.ensureTotalCapacity(self.server.gpa, chain.len) catch return false;
        for (chain) |g| {
            self.grant_ids.appendAssumeCapacity(g.claims.id);
        }
        return true;
    }
};

pub const QuicServer = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    mk: *kernel_mod.Microkernel,
    tun: tunnel.Tunnel,
    shutdown: std.atomic.Value(bool) = .init(false),
    accept_thread: ?std.Thread = null,
    peers_mutex: std.Io.Mutex = .init,
    conns: std.ArrayList(*QuicConn) = .empty,

    pub fn init(
        io: std.Io,
        gpa: std.mem.Allocator,
        mk: *kernel_mod.Microkernel,
        cfg: QuicServerConfig,
    ) !*QuicServer {
        const srv = try gpa.create(QuicServer);
        errdefer gpa.destroy(srv);

        srv.* = .{
            .io = io,
            .gpa = gpa,
            .mk = mk,
            .tun = undefined,
        };

        const seed_ptr: ?*const tunnel.SecretSeed = if (cfg.secret_seed) |*s| s else null;
        var tun = try tunnel.Tunnel.bind(.{
            .secret_seed = seed_ptr,
            .alpn = protocol.PROTOCOL_ALPN,
            .enable_ice = cfg.enable_ice,
            .admit_cb = admitCb,
            .admit_ctx = @ptrCast(srv),
        });
        errdefer {
            tun.close();
            tun.deinit();
        }
        srv.tun = tun;

        srv.accept_thread = try std.Thread.spawn(.{}, acceptLoop, .{srv});
        return srv;
    }

    pub fn deinit(self: *QuicServer) void {
        self.shutdown.store(true, .release);
        self.mk.setRevokeHook(.{});

        // Close all active QUIC sessions before closing tunnel endpoint so blocked
        // acceptStream()/stream.recv() calls unwind quickly.
        self.peers_mutex.lockUncancelable(self.io);
        for (self.conns.items) |conn| conn.close();
        self.peers_mutex.unlock(self.io);

        self.tun.close();
        if (self.accept_thread) |t| {
            t.join();
            self.accept_thread = null;
        }

        // `accept_thread` is joined so no new connections can be added; join & destroy without allocating.
        for (self.conns.items) |conn| conn.deinitAndJoin();
        self.conns.deinit(self.gpa);
        self.tun.deinit();
        self.gpa.destroy(self);
    }

    pub fn peerId(self: *const QuicServer) !tunnel.PeerId {
        return try self.tun.peerId();
    }

    pub fn addrJson(self: *const QuicServer, gpa: std.mem.Allocator) ![]u8 {
        return try self.tun.addrJson(gpa);
    }

    pub fn disconnectPeer(self: *QuicServer, peer_id: tunnel.PeerId) !void {
        self.peers_mutex.lockUncancelable(self.io);
        for (self.conns.items) |conn| {
            if (std.mem.eql(u8, &conn.peer_id, &peer_id)) {
                conn.close();
            }
        }
        self.peers_mutex.unlock(self.io);
        try self.tun.disconnectPeer(peer_id);
    }

    pub fn revokeHook(self: *QuicServer) kernel_mod.RevokeHook {
        return .{
            .ctx = @ptrCast(self),
            .on_revoke = onRevokeHook,
        };
    }

    /// Immediately kicks any connected QUIC session whose peer actor or grant chain
    /// references `target`. Safe to invoke from `Microkernel.grant_revoke` hook.
    pub fn onRevoke(self: *QuicServer, target: protocol.RevokeTarget) void {
        if (self.shutdown.load(.acquire)) return;

        var to_disconnect: std.ArrayList(tunnel.PeerId) = .empty;
        defer to_disconnect.deinit(self.gpa);

        self.peers_mutex.lockUncancelable(self.io);
        for (self.conns.items) |conn| {
            const matched = switch (target) {
                .actor_id => |aid| conn.actor_id.eql(aid),
                .grant_id => |gid| blk: {
                    for (conn.grant_ids.items) |id| {
                        if (id.eql(gid)) break :blk true;
                    }
                    break :blk false;
                },
            };
            if (matched) {
                conn.session.close(403, "revoked");
                conn.closed.store(true, .release);
                to_disconnect.append(self.gpa, conn.peer_id) catch {};
            }
        }
        self.peers_mutex.unlock(self.io);

        for (to_disconnect.items) |pid| {
            self.tun.disconnectPeer(pid) catch {};
        }
    }

    fn onRevokeHook(ctx: ?*anyopaque, target: protocol.RevokeTarget) void {
        const self: *QuicServer = @ptrCast(@alignCast(ctx orelse return));
        self.onRevoke(target);
    }

    fn admitCb(
        peer_id_ptr: [*c]const u8,
        alpn_ptr: [*c]const u8,
        alpn_len: usize,
        ctx: ?*anyopaque,
    ) callconv(.c) bool {
        const self: *QuicServer = @ptrCast(@alignCast(ctx orelse return false));
        if (self.shutdown.load(.acquire)) return false;
        if (peer_id_ptr == null or alpn_ptr == null) return false;
        if (!std.mem.eql(u8, alpn_ptr[0..alpn_len], protocol.PROTOCOL_ALPN)) return false;

        var pid: tunnel.PeerId = undefined;
        @memcpy(&pid, peer_id_ptr[0..32]);
        return !self.mk.isActorRevoked(core.ActorId.fromBytes(pid));
    }

    fn reapFinishedConns(self: *QuicServer) void {
        var finished: std.ArrayList(*QuicConn) = .empty;
        defer finished.deinit(self.gpa);

        self.peers_mutex.lockUncancelable(self.io);
        var i: usize = 0;
        while (i < self.conns.items.len) {
            if (self.conns.items[i].finished.load(.acquire)) {
                const c = self.conns.swapRemove(i);
                finished.append(self.gpa, c) catch {
                    self.conns.append(self.gpa, c) catch {};
                    i += 1;
                };
            } else {
                i += 1;
            }
        }
        self.peers_mutex.unlock(self.io);

        for (finished.items) |c| c.deinitAndJoin();
    }

    fn acceptLoop(self: *QuicServer) void {
        while (!self.shutdown.load(.acquire)) {
            self.reapFinishedConns();

            var sess = self.tun.acceptSession(150) catch |err| switch (err) {
                tunnel.Error.Timeout => continue,
                tunnel.Error.Closed => break,
                else => {
                    if (self.shutdown.load(.acquire)) break;
                    continue;
                },
            };

            const peer_id = sess.peerId() catch {
                sess.deinit();
                continue;
            };
            const actor_id = core.ActorId.fromBytes(peer_id);

            if (self.shutdown.load(.acquire) or self.mk.isActorRevoked(actor_id)) {
                sess.close(403, "revoked");
                sess.deinit();
                continue;
            }

            const conn = self.gpa.create(QuicConn) catch {
                sess.close(500, "oom");
                sess.deinit();
                continue;
            };
            conn.* = .{
                .server = self,
                .io = self.io,
                .gpa = self.gpa,
                .peer_id = peer_id,
                .actor_id = actor_id,
                .session = sess,
            };

            self.peers_mutex.lockUncancelable(self.io);
            self.conns.append(self.gpa, conn) catch {
                self.peers_mutex.unlock(self.io);
                conn.session.close(500, "oom");
                conn.session.deinit();
                self.gpa.destroy(conn);
                continue;
            };
            const t = std.Thread.spawn(.{}, clientThreadMain, .{conn}) catch {
                if (self.conns.items.len > 0 and self.conns.items[self.conns.items.len - 1] == conn) {
                    _ = self.conns.pop();
                }
                self.peers_mutex.unlock(self.io);
                conn.session.close(500, "spawn failed");
                conn.session.deinit();
                self.gpa.destroy(conn);
                continue;
            };
            conn.thread = t;
            self.peers_mutex.unlock(self.io);
        }
    }

    fn clientThreadMain(conn: *QuicConn) void {
        defer conn.finished.store(true, .release);

        const st = conn.session.acceptStream(protocol.MAX_WIRE_FRAME_BYTES) catch {
            conn.session.close(0, "no stream");
            return;
        };
        conn.stream = st;
        defer {
            if (conn.stream) |*s| {
                s.deinit();
                conn.stream = null;
            }
        }

        session_loop.runSession(
            conn.io,
            conn.gpa,
            conn.server.mk,
            .{ .quic_peer = conn.actor_id },
            conn.frameIo(),
            .{
                .ctx = @ptrCast(conn),
                .on_grant_chain = QuicConn.onGrantChainCb,
            },
        );
    }
};

/// Lightweight QUIC `octoii/v1` client (reused by Phase 3B E2E tests and Phase 4 client).
pub const QuicClient = struct {
    gpa: std.mem.Allocator,
    session: tunnel.Session,
    stream: tunnel.FramedStream,

    pub fn connect(
        gpa: std.mem.Allocator,
        tun: *const tunnel.Tunnel,
        server_addr_json: []const u8,
    ) !QuicClient {
        var sess = try tun.connect(server_addr_json, protocol.PROTOCOL_ALPN);
        errdefer sess.deinit();
        const st = try sess.openStream(.urgent, protocol.MAX_WIRE_FRAME_BYTES);
        return .{
            .gpa = gpa,
            .session = sess,
            .stream = st,
        };
    }

    pub fn deinit(self: *QuicClient) void {
        self.stream.deinit();
        self.session.close(0, "client close");
        self.session.deinit();
        self.* = undefined;
    }

    pub fn sendFrame(self: *QuicClient, frame: protocol.WireFrame) !void {
        const bytes = try protocol.encodeFrame(self.gpa, frame);
        defer self.gpa.free(bytes);
        try self.stream.send(bytes);
    }

    pub fn recvFrame(self: *QuicClient) !?protocol.ParsedFrame {
        const bytes = (try self.stream.recv(self.gpa)) orelse return null;
        defer self.gpa.free(bytes);
        if (bytes.len > protocol.MAX_WIRE_FRAME_BYTES) return error.FrameTooLarge;
        return try protocol.decodeFrame(self.gpa, bytes);
    }
};

test "QuicServer config compiles and validates types" {
    try std.testing.expectEqualStrings("octoii/v1", protocol.PROTOCOL_ALPN);
}
