//! Unified Octoii Daemon orchestrator:
//! - Starts `Microkernel` (Ring 0 state + local storage)
//! - Starts local UDS (`AF_UNIX`) server (when `uds_path != null`)
//! - Starts E2EE QUIC `QuicServer` & registers live `revoke_hook` (when `enable_quic`)
//! - Runs deterministic or background Pressure Guard Loop (`tickPressureGuard()`)

const std = @import("std");
const core = @import("../core/root.zig");
const protocol = @import("../protocol/root.zig");
const sandbox = @import("../sandbox/root.zig");
const tunnel = @import("../tunnel/tunnel.zig");
const vault_proxy = @import("../vault_proxy/root.zig");
const kernel_mod = @import("kernel.zig");
const pressure = @import("pressure.zig");
const uds_mod = @import("uds.zig");
const quic_mod = @import("quic.zig");

pub const DaemonConfig = struct {
    kernel: kernel_mod.MicrokernelConfig,
    uds_path: ?[]const u8 = null,
    quic_seed: ?tunnel.SecretSeed = null,
    enable_quic: bool = false,
    enable_ice: bool = false,
    /// Background pressure guard poll interval (`0` disables background thread; manual `tickPressureGuard()` still works).
    guard_interval_ms: u64 = 500,
    guard_notify_only: bool = false,
    enable_vault_proxy_server: bool = false,
};

pub const Daemon = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    mk: *kernel_mod.Microkernel,
    uds: ?*uds_mod.UdsServer = null,
    quic: ?*quic_mod.QuicServer = null,
    vault_proxy_srv: ?*vault_proxy.VaultProxyServer = null,

    guard_interval_ms: u64,
    guard_notify_only: bool,
    guard_mutex: std.Io.Mutex = .init,
    guard_cond: std.Io.Condition = .init,
    guard_stop: std.atomic.Value(bool) = .init(false),
    guard_thread: ?std.Thread = null,

    pub fn start(io: std.Io, gpa: std.mem.Allocator, cfg: DaemonConfig) !*Daemon {
        const self = try gpa.create(Daemon);
        errdefer gpa.destroy(self);

        var mk = try kernel_mod.Microkernel.init(io, gpa, cfg.kernel);
        errdefer mk.deinit();

        var vps: ?*vault_proxy.VaultProxyServer = null;
        if (cfg.enable_vault_proxy_server) {
            vps = try vault_proxy.VaultProxyServer.start(io, gpa, &mk.vault);
        }
        errdefer if (vps) |v| v.deinit();

        var uds: ?*uds_mod.UdsServer = null;
        if (cfg.uds_path) |path| {
            uds = try uds_mod.UdsServer.init(io, gpa, mk, path);
        }
        errdefer if (uds) |u| u.deinit();

        var quic: ?*quic_mod.QuicServer = null;
        if (cfg.enable_quic) {
            quic = try quic_mod.QuicServer.init(io, gpa, mk, .{
                .secret_seed = cfg.quic_seed,
                .enable_ice = cfg.enable_ice,
            });
            mk.setRevokeHook(quic.?.revokeHook());
        }
        errdefer if (quic) |q| q.deinit();

        self.* = .{
            .io = io,
            .gpa = gpa,
            .mk = mk,
            .uds = uds,
            .quic = quic,
            .vault_proxy_srv = vps,
            .guard_interval_ms = cfg.guard_interval_ms,
            .guard_notify_only = cfg.guard_notify_only,
        };

        if (cfg.guard_interval_ms > 0) {
            self.guard_thread = try std.Thread.spawn(.{}, guardLoop, .{self});
        }

        return self;
    }

    pub fn deinit(self: *Daemon) void {
        self.guard_stop.store(true, .release);
        self.guard_mutex.lockUncancelable(self.io);
        self.guard_cond.broadcast(self.io);
        self.guard_mutex.unlock(self.io);

        if (self.guard_thread) |t| {
            t.join();
            self.guard_thread = null;
        }

        if (self.quic) |q| {
            self.mk.setRevokeHook(.{});
            q.deinit();
            self.quic = null;
        }
        if (self.uds) |u| {
            u.deinit();
            self.uds = null;
        }
        if (self.vault_proxy_srv) |v| {
            v.deinit();
            self.vault_proxy_srv = null;
        }
        self.mk.deinit();
        self.gpa.destroy(self);
    }

    pub fn kernel(self: *Daemon) *kernel_mod.Microkernel {
        return self.mk;
    }

    pub fn udsPath(self: *const Daemon) ?[]const u8 {
        return if (self.uds) |u| u.socketPath() else null;
    }

    pub fn quicAddrJson(self: *const Daemon, gpa: std.mem.Allocator) !?[]u8 {
        return if (self.quic) |q| try q.addrJson(gpa) else null;
    }

    pub fn quicPeerId(self: *const Daemon) !?tunnel.PeerId {
        return if (self.quic) |q| try q.peerId() else null;
    }

    pub fn vaultProxyServer(self: *const Daemon) ?*vault_proxy.VaultProxyServer {
        return self.vault_proxy_srv;
    }

    pub fn vaultProxyUrlAlloc(self: *const Daemon, gpa: std.mem.Allocator) !?[]u8 {
        return if (self.vault_proxy_srv) |v| try v.urlAlloc(gpa) else null;
    }

    /// Runs a single deterministic pressure guard evaluation & enforcement tick.
    pub fn tickPressureGuard(self: *Daemon) !void {
        try self.mk.tickPressureGuard(nowRealMs(self.io), self.guard_notify_only);
    }

    fn guardLoop(self: *Daemon) void {
        self.guard_mutex.lockUncancelable(self.io);
        defer self.guard_mutex.unlock(self.io);

        while (!self.guard_stop.load(.acquire)) {
            const wait_ns: i96 = @as(i96, self.guard_interval_ms) * std.time.ns_per_ms;
            self.guard_cond.waitTimeout(self.io, &self.guard_mutex, .{
                .duration = .{ .raw = .{ .nanoseconds = wait_ns }, .clock = .awake },
            }) catch {};
            if (self.guard_stop.load(.acquire)) break;

            self.guard_mutex.unlock(self.io);
            self.tickPressureGuard() catch {};
            self.guard_mutex.lockUncancelable(self.io);
        }
    }
};

fn nowRealMs(io: std.Io) u64 {
    const ns = std.Io.Clock.real.now(io).nanoseconds;
    if (ns <= 0) return 0;
    return @intCast(@divTrunc(ns, std.time.ns_per_ms));
}

// =============================================================================
// End-to-End Integration Tests (UDS + QUIC Security/Revocation + Pressure Guard)
// =============================================================================

fn waitUdsRpcReply(
    client: *uds_mod.UdsClient,
    expected_req_id: u64,
    pushed_out: *std.ArrayList(u8),
    saw_exit: *bool,
    saw_osc: *bool,
    saw_size_owner: *bool,
    saw_kernel_started: *bool,
    saw_kernel_exited: *bool,
    gpa: std.mem.Allocator,
) !protocol.ParsedFrame {
    var attempts: usize = 0;
    while (attempts < 128) : (attempts += 1) {
        var pf = (try client.recvFrame(4_000)) orelse return error.UnexpectedEof;
        switch (pf.frame) {
            .rpc_reply => |rep| {
                if (rep.req_id == expected_req_id) return pf;
                pf.deinit();
            },
            .terminal_output => |to| {
                defer pf.deinit();
                const dec = try @import("../stream/root.zig").decodePayload(gpa, to.encoding, to.payload.data);
                defer gpa.free(dec);
                try pushed_out.appendSlice(gpa, dec);
            },
            .terminal_osc => |to| {
                defer pf.deinit();
                if (std.mem.eql(u8, to.kind, "osc7900")) saw_osc.* = true;
            },
            .terminal_size_owner => {
                pf.deinit();
                saw_size_owner.* = true;
            },
            .terminal_exited => {
                pf.deinit();
                saw_exit.* = true;
            },
            .kernel_event => |ke| {
                defer pf.deinit();
                switch (ke.event.kind) {
                    .proc_started => saw_kernel_started.* = true,
                    .proc_exited => saw_kernel_exited.* = true,
                    else => {},
                }
            },
            else => pf.deinit(),
        }
    }
    return error.Timeout;
}

test "Daemon E2E: UDS auth, ping, real PTY streaming push, events.watch, and disconnect cleanup" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();

    try tmp.dir.createDirPath(io, "store");
    try tmp.dir.createDirPath(io, "work");
    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);

    const work_abs = try tmp.dir.realPathFileAlloc(io, "work", gpa);
    defer gpa.free(work_abs);
    var work_mount = try sandbox.verifyMountDir(io, gpa, work_abs, .read_write);
    defer work_mount.deinit(gpa);

    const tmp_abs = try tmp.dir.realPathFileAlloc(io, ".", gpa);
    defer gpa.free(tmp_abs);
    const sock_path = try std.fmt.allocPrint(gpa, "{s}/d.sock", .{tmp_abs});
    defer gpa.free(sock_path);
    if (sock_path.len > uds_mod.MAX_SUN_PATH_BYTES) return error.SkipZigTest;

    const owner_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core.NodeId.fromPublicKey(owner_kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);

    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: pressure.MockPressureProbe = .{};

    var daemon = try Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "uds-daemon-node",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .uds_path = sock_path,
        .guard_interval_ms = 0,
    });
    defer daemon.deinit();

    var pushed_out: std.ArrayList(u8) = .empty;
    defer pushed_out.deinit(gpa);
    var saw_exit = false;
    var saw_osc = false;
    var saw_size_owner = false;
    var saw_k_start = false;
    var saw_k_exit = false;

    {
        var client = try uds_mod.UdsClient.connect(io, gpa, sock_path);
        defer client.deinit();

        try client.sendFrame(.{ .hello = .{
            .client_name = "uds-e2e",
            .client_version = "0.1.0",
            .grant_chain = &.{},
        } });
        var ack = (try client.recvFrame(3_000)) orelse return error.UnexpectedEof;
        defer ack.deinit();
        try std.testing.expectEqual(core.Caps.ALL, ack.frame.hello_ack.effective_caps);

        try client.sendFrame(.{ .ping = .{ .nonce = 0x123456 } });
        var pong = (try client.recvFrame(3_000)) orelse return error.UnexpectedEof;
        defer pong.deinit();
        try std.testing.expectEqual(@as(u64, 0x123456), pong.frame.pong.nonce);

        var scope = try core.FsScope.init(gpa, work_abs, (&work_mount)[0..1]);
        defer scope.deinit(gpa);

        // session.create
        try client.sendFrame(.{ .rpc_call = .{
            .req_id = 1,
            .call = .{ .session_create = .{
                .title = "uds-sess",
                .fs_scope = scope,
            } },
        } });
        var r1 = try waitUdsRpcReply(&client, 1, &pushed_out, &saw_exit, &saw_osc, &saw_size_owner, &saw_k_start, &saw_k_exit, gpa);
        defer r1.deinit();
        const sid = r1.frame.rpc_reply.result.ok.session.id;

        // events.watch
        try client.sendFrame(.{ .rpc_call = .{
            .req_id = 2,
            .call = .{ .events_watch = .{ .after_seq = 0, .session_id = sid } },
        } });
        var r2 = try waitUdsRpcReply(&client, 2, &pushed_out, &saw_exit, &saw_osc, &saw_size_owner, &saw_k_start, &saw_k_exit, gpa);
        defer r2.deinit();

        // proc.spawn real /bin/sh PTY
        try client.sendFrame(.{ .rpc_call = .{
            .req_id = 3,
            .call = .{ .proc_spawn = .{
                .session_id = sid,
                .io = .pty,
                .program = "/bin/sh",
                .args = &.{ "-c", "read line; printf '\\033]7900;t=badge:k=ok:v=b2s\\007ECHO:%s\\n' \"$line\"; exit 0" },
                .fs_scope = scope,
            } },
        } });
        var r3 = try waitUdsRpcReply(&client, 3, &pushed_out, &saw_exit, &saw_osc, &saw_size_owner, &saw_k_start, &saw_k_exit, gpa);
        defer r3.deinit();
        const inst = r3.frame.rpc_reply.result.ok.proc_spawned;

        // terminal.attach
        try client.sendFrame(.{ .rpc_call = .{
            .req_id = 4,
            .call = .{ .terminal_attach = .{
                .target = inst,
                .role = .controller,
                .initial_size = .{ .cols = 80, .rows = 24 },
            } },
        } });
        var r4 = try waitUdsRpcReply(&client, 4, &pushed_out, &saw_exit, &saw_osc, &saw_size_owner, &saw_k_start, &saw_k_exit, gpa);
        defer r4.deinit();
        const att_id = r4.frame.rpc_reply.result.ok.terminal_attach.attachment_id;

        // terminal.claim_size triggers live .terminal_size_owner push
        try client.sendFrame(.{ .rpc_call = .{
            .req_id = 5,
            .call = .{ .terminal_claim_size = .{
                .attachment_id = att_id,
                .mode = .take,
                .size = .{ .cols = 100, .rows = 30 },
            } },
        } });
        var r5 = try waitUdsRpcReply(&client, 5, &pushed_out, &saw_exit, &saw_osc, &saw_size_owner, &saw_k_start, &saw_k_exit, gpa);
        defer r5.deinit();

        // terminal.send_bytes
        try client.sendFrame(.{ .rpc_call = .{
            .req_id = 6,
            .call = .{ .terminal_send_bytes = .{
                .attachment_id = att_id,
                .bytes = protocol.Bytes.init("ping_uds\n"),
            } },
        } });
        var r6 = try waitUdsRpcReply(&client, 6, &pushed_out, &saw_exit, &saw_osc, &saw_size_owner, &saw_k_start, &saw_k_exit, gpa);
        defer r6.deinit();

        // Pump live async pushed frames until output, osc, size_owner, exited, and kernel events arrive
        var spins: usize = 0;
        while (spins < 128 and (!saw_exit or !saw_osc or !saw_size_owner or !saw_k_start or !saw_k_exit or std.mem.indexOf(u8, pushed_out.items, "ECHO:ping_uds") == null)) : (spins += 1) {
            var f = (client.recvFrame(2_000) catch break) orelse break;
            defer f.deinit();
            switch (f.frame) {
                .terminal_output => |to| {
                    const dec = try @import("../stream/root.zig").decodePayload(gpa, to.encoding, to.payload.data);
                    defer gpa.free(dec);
                    try pushed_out.appendSlice(gpa, dec);
                },
                .terminal_osc => |to| {
                    if (std.mem.eql(u8, to.kind, "osc7900")) saw_osc = true;
                },
                .terminal_size_owner => {
                    saw_size_owner = true;
                },
                .terminal_exited => |te| {
                    try std.testing.expectEqual(@as(?i32, 0), te.code);
                    saw_exit = true;
                },
                .kernel_event => |ke| {
                    switch (ke.event.kind) {
                        .proc_started => saw_k_start = true,
                        .proc_exited => saw_k_exit = true,
                        else => {},
                    }
                },
                else => {},
            }
        }

        try std.testing.expect(std.mem.indexOf(u8, pushed_out.items, "ECHO:ping_uds") != null);
        try std.testing.expect(saw_osc);
        try std.testing.expect(saw_size_owner);
        try std.testing.expect(saw_exit);
        try std.testing.expect(saw_k_start);
        try std.testing.expect(saw_k_exit);
    }

    // After UDS client disconnects, verify attachment & event subscriber were automatically cleaned up
    var cleanup_polls: usize = 0;
    while (cleanup_polls < 100) : (cleanup_polls += 1) {
        daemon.mk.mutex.lockUncancelable(io);
        const remaining_att = daemon.mk.attachments.count();
        const remaining_sub = daemon.mk.subscribers.count();
        daemon.mk.mutex.unlock(io);
        if (remaining_att == 0 and remaining_sub == 0) break;
        io.sleep(.{ .nanoseconds = 10 * std.time.ns_per_ms }, .awake) catch {};
    }

    daemon.mk.mutex.lockUncancelable(io);
    const att_left = daemon.mk.attachments.count();
    const sub_left = daemon.mk.subscribers.count();
    daemon.mk.mutex.unlock(io);
    try std.testing.expectEqual(@as(usize, 0), att_left);
    try std.testing.expectEqual(@as(usize, 0), sub_left);
}

test "Daemon E2E: QUIC rejects empty grant_chain, enforces subject==peerId, and disconnects immediately on grant.revoke" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "store");
    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);

    const owner_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core.NodeId.fromPublicKey(owner_kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);

    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: pressure.MockPressureProbe = .{};

    var daemon = try Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "quic-daemon-node",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .enable_quic = true,
        .enable_ice = false,
        .guard_interval_ms = 0,
    });
    defer daemon.deinit();

    const server_addr_json = (try daemon.quicAddrJson(gpa)).?;
    defer gpa.free(server_addr_json);

    // 1. Empty grant_chain MUST be rejected on QUIC
    {
        var c_tun = try tunnel.Tunnel.bind(.{ .enable_ice = false });
        defer c_tun.deinit();
        var qc = try quic_mod.QuicClient.connect(gpa, &c_tun, server_addr_json);
        defer qc.deinit();
        qc.sendFrame(.{ .hello = .{
            .client_name = "bad-empty",
            .client_version = "0.1.0",
            .grant_chain = &.{},
        } }) catch {};
        if (qc.recvFrame()) |opt| {
            if (opt) |f| {
                var mf = f;
                mf.deinit();
                return error.TestExpectedRejected;
            }
        } else |_| {}
    }

    // 2. Grant signed for someone else (subject != client_peer_id) MUST be rejected on QUIC
    {
        var c_tun = try tunnel.Tunnel.bind(.{ .enable_ice = false });
        defer c_tun.deinit();
        const wrong_subject = core.ActorId.fromBytes(@splat(0xaa));
        var bad_grant = try core.SignedGrant.sign(gpa, .{
            .id = core.GrantId.fromBytes(@splat(0x31)),
            .parent_grant_id = null,
            .issuer = owner_actor,
            .subject = wrong_subject,
            .caps = core.Caps.READ,
            .scope = .{ .allowed_nodes = &.{node_id} },
            .budget = .{},
            .issued_ms = 0,
            .expires_ms = null,
        }, owner_kp);
        defer bad_grant.deinit(gpa);

        var qc = try quic_mod.QuicClient.connect(gpa, &c_tun, server_addr_json);
        defer qc.deinit();
        qc.sendFrame(.{ .hello = .{
            .client_name = "wrong-subject",
            .client_version = "0.1.0",
            .grant_chain = (&bad_grant)[0..1],
        } }) catch {};
        if (qc.recvFrame()) |opt| {
            if (opt) |f| {
                var mf = f;
                mf.deinit();
                return error.TestExpectedRejected;
            }
        } else |_| {}
    }

    // 3. Valid grant (subject == client PeerId, Caps.READ) succeeds, then grant.revoke
    //    immediately kicks the live QUIC peer and blocks reconnect.
    var client_tun = try tunnel.Tunnel.bind(.{ .enable_ice = false });
    defer client_tun.deinit();
    const client_peer = try client_tun.peerId();
    const client_actor = core.ActorId.fromBytes(client_peer);
    const grant_id = core.GrantId.fromBytes(@splat(0x52));

    var valid_grant = try core.SignedGrant.sign(gpa, .{
        .id = grant_id,
        .parent_grant_id = null,
        .issuer = owner_actor,
        .subject = client_actor,
        .caps = core.Caps.READ,
        .scope = .{ .allowed_nodes = &.{node_id} },
        .budget = .{},
        .issued_ms = 0,
        .expires_ms = null,
    }, owner_kp);
    defer valid_grant.deinit(gpa);

    var qc = try quic_mod.QuicClient.connect(gpa, &client_tun, server_addr_json);
    var qc_open = true;
    defer if (qc_open) qc.deinit();

    try qc.sendFrame(.{ .hello = .{
        .client_name = "valid-remote",
        .client_version = "0.1.0",
        .grant_chain = (&valid_grant)[0..1],
    } });
    var ack = (try qc.recvFrame()) orelse return error.UnexpectedEof;
    defer ack.deinit();
    try std.testing.expectEqual(core.Caps.READ, ack.frame.hello_ack.effective_caps);

    try qc.sendFrame(.{ .rpc_call = .{
        .req_id = 10,
        .call = .{ .node_info = .{} },
    } });
    var info_rep = (try qc.recvFrame()) orelse return error.UnexpectedEof;
    defer info_rep.deinit();
    try std.testing.expectEqualStrings("quic-daemon-node", info_rep.frame.rpc_reply.result.ok.node_info.name);

    // Owner revokes the grant locally while QUIC session is connected
    var rev_res = try daemon.mk.handleRpc(.{ .local_owner = owner_actor }, null, .{ .grant_revoke = .{
        .target = .{ .grant_id = grant_id },
        .reason = "live-kick",
    } });
    defer rev_res.deinit();
    try std.testing.expect(rev_res.result == .ok);

    // Live peer MUST observe disconnect / EOF / error immediately
    const kicked = if (qc.recvFrame()) |opt| opt == null else |_| true;
    try std.testing.expect(kicked);
    qc.deinit();
    qc_open = false;

    // Reconnect attempt using the revoked grant MUST fail
    if (quic_mod.QuicClient.connect(gpa, &client_tun, server_addr_json)) |rc_val| {
        var rc = rc_val;
        defer rc.deinit();
        rc.sendFrame(.{ .hello = .{
            .client_name = "revoked-retry",
            .client_version = "0.1.0",
            .grant_chain = (&valid_grant)[0..1],
        } }) catch {};
        const denied = if (rc.recvFrame()) |opt| opt == null else |_| true;
        try std.testing.expect(denied);
    } else |_| {}

    // 4. Delegated 2-hop chain (`owner -> mid -> client`) kicks live peer when intermediate `g1` is revoked
    const mid_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const mid_actor = core.ActorId.fromPublicKey(mid_kp.public_key);
    const g1_id = core.GrantId.fromBytes(@splat(0x61));
    const g2_id = core.GrantId.fromBytes(@splat(0x62));

    var g1 = try core.SignedGrant.sign(gpa, .{
        .id = g1_id,
        .parent_grant_id = null,
        .issuer = owner_actor,
        .subject = mid_actor,
        .caps = core.Caps.READ.unionWith(core.Caps.SEND),
        .scope = .{ .allowed_nodes = &.{node_id} },
        .budget = .{},
        .issued_ms = 0,
        .expires_ms = null,
    }, owner_kp);
    defer g1.deinit(gpa);

    var g2 = try core.SignedGrant.sign(gpa, .{
        .id = g2_id,
        .parent_grant_id = g1_id,
        .issuer = mid_actor,
        .subject = client_actor,
        .caps = core.Caps.READ,
        .scope = .{ .allowed_nodes = &.{node_id} },
        .budget = .{},
        .issued_ms = 0,
        .expires_ms = null,
    }, mid_kp);
    defer g2.deinit(gpa);

    const chain = [_]core.SignedGrant{ g1, g2 };
    var qc2 = try quic_mod.QuicClient.connect(gpa, &client_tun, server_addr_json);
    defer qc2.deinit();
    try qc2.sendFrame(.{ .hello = .{
        .client_name = "chain-remote",
        .client_version = "0.1.0",
        .grant_chain = &chain,
    } });
    var ack2 = (try qc2.recvFrame()) orelse return error.UnexpectedEof;
    defer ack2.deinit();
    try std.testing.expectEqual(core.Caps.READ, ack2.frame.hello_ack.effective_caps);

    var rev_g1 = try daemon.mk.handleRpc(.{ .local_owner = owner_actor }, null, .{ .grant_revoke = .{
        .target = .{ .grant_id = g1_id },
        .reason = "parent-revoked",
    } });
    defer rev_g1.deinit();
    try std.testing.expect(rev_g1.result == .ok);

    const chain_kicked = if (qc2.recvFrame()) |opt| opt == null else |_| true;
    try std.testing.expect(chain_kicked);
}

test "Daemon E2E: Pressure Guard kills background proc on critical memory pressure & emits single node_pressure event" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "store");
    try tmp.dir.createDirPath(io, "work");
    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);

    const work_abs = try tmp.dir.realPathFileAlloc(io, "work", gpa);
    defer gpa.free(work_abs);
    var work_mount = try sandbox.verifyMountDir(io, gpa, work_abs, .read_write);
    defer work_mount.deinit(gpa);

    const owner_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core.NodeId.fromPublicKey(owner_kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);

    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: pressure.MockPressureProbe = .{};

    var daemon = try Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "pressure-daemon",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .guard_interval_ms = 0,
    });
    defer daemon.deinit();

    const owner: kernel_mod.CallerContext = .{ .local_owner = owner_actor };
    var scope = try core.FsScope.init(gpa, work_abs, (&work_mount)[0..1]);
    defer scope.deinit(gpa);

    var s_res = try daemon.mk.handleRpc(owner, null, .{ .session_create = .{
        .title = "guard",
        .fs_scope = scope,
    } });
    defer s_res.deinit();
    const sid = s_res.result.ok.session.id;

    var p_res = try daemon.mk.handleRpc(owner, null, .{ .proc_spawn = .{
        .session_id = sid,
        .io = .pipe,
        .program = "/bin/sh",
        .args = &.{ "-c", "sleep 30" },
        .fs_scope = scope,
    } });
    defer p_res.deinit();
    const inst = p_res.result.ok.proc_spawned;

    // Normal pressure ticks emit zero node_pressure events and do not disturb proc
    try daemon.tickPressureGuard();
    try daemon.tickPressureGuard();
    {
        var evs = try daemon.mk.local_store.replayEvents(io, 0, null);
        defer evs.deinit();
        for (evs.items) |ev| {
            try std.testing.expect(ev.kind != .node_pressure);
        }
    }

    // Trigger critical memory pressure
    mock_probe.snapshot.pressure_memory = .critical;
    try daemon.tickPressureGuard();

    // Confirm background /bin/sh proc was killed promptly by pressure guard
    var w_res = try daemon.mk.handleRpc(owner, null, .{ .proc_wait = .{
        .target = inst,
        .timeout_ms = 3_000,
    } });
    defer w_res.deinit();
    try std.testing.expect(!w_res.result.ok.proc_wait.timed_out);

    // Repeating tick under same critical pressure with no unfocused running procs does not spam
    try daemon.tickPressureGuard();

    var np_count: usize = 0;
    var saw_critical = false;
    var evs2 = try daemon.mk.local_store.replayEvents(io, 0, null);
    defer evs2.deinit();
    for (evs2.items) |ev| {
        if (ev.kind == .node_pressure) {
            np_count += 1;
            if (ev.kind.node_pressure.memory == .critical) saw_critical = true;
        }
    }
    try std.testing.expectEqual(@as(usize, 1), np_count);
    try std.testing.expect(saw_critical);
}

test "Daemon background pressure guard thread starts and shuts down cleanly" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "store");
    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);

    const owner_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core.NodeId.fromPublicKey(owner_kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);

    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: pressure.MockPressureProbe = .{};

    var daemon = try Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "guard-bg-node",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .guard_interval_ms = 25,
        .enable_vault_proxy_server = true,
    });
    defer daemon.deinit();

    try std.testing.expect(daemon.vaultProxyServer() != null);
    const vp_url = (try daemon.vaultProxyUrlAlloc(gpa)).?;
    defer gpa.free(vp_url);
    try std.testing.expect(std.mem.startsWith(u8, vp_url, "http://127.0.0.1:"));

    io.sleep(.{ .nanoseconds = 60 * std.time.ns_per_ms }, .awake) catch {};
}
