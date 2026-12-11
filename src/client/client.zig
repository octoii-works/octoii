//! RFC-0002 & RFC-0005: Concurrent, multiplexed `octoii/v1` client SDK (`OctoiiClient`).
//!
//! Features:
//! - Unified UDS (`AF_UNIX`) and E2EE QUIC (`tunnel.Tunnel`) transports with automatic
//!   `.hello` / `.hello_ack` handshake and capability tracking
//! - Dedicated background reader thread multiplexing `.rpc_reply`, `.pong`,
//!   `.terminal_*` (`TerminalHandle`), and `.kernel_event` (`EventStreamHandle`)
//! - Lock-safe `std.Io.Mutex` + `std.Io.Condition` correlation with zero-deadlock
//!   disconnect/timeout wakeup and teardown-before-join handle safety
//! - Typed `Owned(T)` wrappers for all RFC-0002 RPC families + raw `callRpcResult`.

const std = @import("std");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;
const stream = @import("../stream/root.zig");
const protocol = @import("../protocol/root.zig");
const tunnel = @import("../tunnel/tunnel.zig");
const daemon_uds = @import("../daemon/uds.zig");
const sandbox = @import("../sandbox/root.zig");

pub const MAX_PENDING_EVENT_QUEUE: usize = 4096;
pub const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_RPC_TIMEOUT_MS: u64 = 30_000;

pub const ClientError = kernel_error.Error || error{
    PathTooLong,
    ConnectFailed,
    ConnectionClosed,
    HandshakeRejected,
    UnsupportedProtocolVersion,
    Timeout,
    ProtocolError,
    FrameTooLarge,
    IoError,
    TunnelError,
    OutOfMemory,
};

pub const ConnectOptions = struct {
    client_name: []const u8 = "octoii-client",
    client_version: []const u8 = "0.1.0",
    grant_chain: []const core.SignedGrant = &.{},
    /// Existing QUIC tunnel endpoint (not owned by client); mutually exclusive with binding a new one.
    tunnel_ptr: ?*const tunnel.Tunnel = null,
    /// Optional deterministic Ed25519 seed used when binding an internal QUIC tunnel.
    secret_seed: ?tunnel.SecretSeed = null,
    enable_ice: bool = false,
    connect_timeout_ms: u64 = DEFAULT_CONNECT_TIMEOUT_MS,
    default_rpc_timeout_ms: ?u64 = DEFAULT_RPC_TIMEOUT_MS,
};

pub fn Owned(comptime T: type) type {
    return struct {
        arena: std.heap.ArenaAllocator,
        value: T,

        pub fn deinit(self: *@This()) void {
            self.arena.deinit();
            self.* = undefined;
        }
    };
}

pub const OwnedRpcResult = struct {
    arena: std.heap.ArenaAllocator,
    result: protocol.RpcResult,

    pub fn deinit(self: *OwnedRpcResult) void {
        self.arena.deinit();
        self.* = undefined;
    }
};

pub const TerminalEventKind = union(enum) {
    output: struct {
        seq: u64,
        bytes: []const u8,
    },
    osc: struct {
        seq: u64,
        kind: []const u8,
        payload_json: []const u8,
    },
    size_owner: core.SizeOwnerSnapshot,
    exited: struct {
        instance: core.ProcInstance,
        code: ?i32,
        reason: core.ExitReason,
    },
};

pub const TerminalEvent = struct {
    arena: std.heap.ArenaAllocator,
    attachment_id: core.TerminalAttachmentId,
    kind: TerminalEventKind,

    pub fn deinit(self: *TerminalEvent) void {
        self.arena.deinit();
        self.* = undefined;
    }
};

pub const OwnedKernelEvent = struct {
    parsed: protocol.ParsedFrame,
    sub_id: core.EventSubId,
    event: core.KernelEvent,

    pub fn deinit(self: *OwnedKernelEvent) void {
        self.parsed.deinit();
        self.* = undefined;
    }
};

const PendingKind = enum {
    generic,
    terminal_attach,
    events_watch,
};

const PendingChannelSlot = union(enum) {
    none,
    terminal: *TerminalChannel,
    events: *EventChannel,
};

const PendingRpc = struct {
    req_id: u64,
    kind: PendingKind = .generic,
    chan_slot: PendingChannelSlot = .none,
    registered_chan: bool = false,
    done: bool = false,
    disconnected: bool = false,
    parsed: ?protocol.ParsedFrame = null,
    cond: std.Io.Condition = .init,
};

const PendingPing = struct {
    nonce: u64,
    done: bool = false,
    disconnected: bool = false,
    cond: std.Io.Condition = .init,
};

const TerminalChannel = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    refcount: std.atomic.Value(usize) = .init(1),
    attachment_id: core.TerminalAttachmentId = core.TerminalAttachmentId.fromBytes(@splat(0)),
    mutex: std.Io.Mutex = .init,
    cond: std.Io.Condition = .init,
    closed: bool = false,
    events: std.ArrayList(TerminalEvent) = .empty,
    read_idx: usize = 0,

    fn create(io: std.Io, gpa: std.mem.Allocator) !*TerminalChannel {
        const ch = try gpa.create(TerminalChannel);
        ch.* = .{
            .io = io,
            .gpa = gpa,
        };
        return ch;
    }

    fn retain(self: *TerminalChannel) void {
        _ = self.refcount.fetchAdd(1, .monotonic);
    }

    fn release(self: *TerminalChannel) void {
        if (self.refcount.fetchSub(1, .acq_rel) == 1) {
            for (self.events.items[self.read_idx..]) |*ev| {
                ev.deinit();
            }
            self.events.deinit(self.gpa);
            self.gpa.destroy(self);
        }
    }

    fn pushEvent(self: *TerminalChannel, ev: TerminalEvent) void {
        var owned_ev = ev;
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        if (self.closed or (self.events.items.len - self.read_idx) >= MAX_PENDING_EVENT_QUEUE) {
            owned_ev.deinit();
            return;
        }
        self.events.append(self.gpa, owned_ev) catch {
            owned_ev.deinit();
            return;
        };
        self.cond.broadcast(self.io);
    }

    fn markClosed(self: *TerminalChannel) void {
        self.mutex.lockUncancelable(self.io);
        self.closed = true;
        self.cond.broadcast(self.io);
        self.mutex.unlock(self.io);
    }

    fn popNext(self: *TerminalChannel, timeout_ms: ?u64) error{ Timeout, OutOfMemory }!?TerminalEvent {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        const deadline_ms: ?u64 = if (timeout_ms) |ms| nowAwakeMs(self.io) +| ms else null;
        while (self.read_idx >= self.events.items.len) {
            if (self.closed) return null;
            if (deadline_ms) |dl| {
                const now = nowAwakeMs(self.io);
                if (now >= dl) return error.Timeout;
                const rem_ns: i96 = @as(i96, dl - now) * std.time.ns_per_ms;
                self.cond.waitTimeout(self.io, &self.mutex, .{
                    .duration = .{ .raw = .{ .nanoseconds = rem_ns }, .clock = .awake },
                }) catch |err| switch (err) {
                    error.Timeout => if (self.read_idx < self.events.items.len) break else if (self.closed) return null else return error.Timeout,
                    error.Canceled => return if (self.closed) null else error.Timeout,
                };
            } else {
                self.cond.wait(self.io, &self.mutex) catch return if (self.closed) null else error.Timeout;
            }
        }

        const out = self.events.items[self.read_idx];
        self.read_idx += 1;
        if (self.read_idx == self.events.items.len) {
            self.events.clearRetainingCapacity();
            self.read_idx = 0;
        } else if (self.read_idx >= 64 and self.read_idx * 2 >= self.events.items.len) {
            const rem = self.events.items.len - self.read_idx;
            std.mem.copyForwards(TerminalEvent, self.events.items[0..rem], self.events.items[self.read_idx..]);
            self.events.items.len = rem;
            self.read_idx = 0;
        }
        return out;
    }
};

const EventChannel = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    refcount: std.atomic.Value(usize) = .init(1),
    sub_id: core.EventSubId = core.EventSubId.fromBytes(@splat(0)),
    mutex: std.Io.Mutex = .init,
    cond: std.Io.Condition = .init,
    closed: bool = false,
    events: std.ArrayList(OwnedKernelEvent) = .empty,
    read_idx: usize = 0,

    fn create(io: std.Io, gpa: std.mem.Allocator) !*EventChannel {
        const ch = try gpa.create(EventChannel);
        ch.* = .{
            .io = io,
            .gpa = gpa,
        };
        return ch;
    }

    fn retain(self: *EventChannel) void {
        _ = self.refcount.fetchAdd(1, .monotonic);
    }

    fn release(self: *EventChannel) void {
        if (self.refcount.fetchSub(1, .acq_rel) == 1) {
            for (self.events.items[self.read_idx..]) |*ev| {
                ev.deinit();
            }
            self.events.deinit(self.gpa);
            self.gpa.destroy(self);
        }
    }

    fn pushEvent(self: *EventChannel, ev: OwnedKernelEvent) void {
        var owned_ev = ev;
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        if (self.closed or (self.events.items.len - self.read_idx) >= MAX_PENDING_EVENT_QUEUE) {
            owned_ev.deinit();
            return;
        }
        self.events.append(self.gpa, owned_ev) catch {
            owned_ev.deinit();
            return;
        };
        self.cond.broadcast(self.io);
    }

    fn markClosed(self: *EventChannel) void {
        self.mutex.lockUncancelable(self.io);
        self.closed = true;
        self.cond.broadcast(self.io);
        self.mutex.unlock(self.io);
    }

    fn popNext(self: *EventChannel, timeout_ms: ?u64) error{ Timeout, OutOfMemory }!?OwnedKernelEvent {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        const deadline_ms: ?u64 = if (timeout_ms) |ms| nowAwakeMs(self.io) +| ms else null;
        while (self.read_idx >= self.events.items.len) {
            if (self.closed) return null;
            if (deadline_ms) |dl| {
                const now = nowAwakeMs(self.io);
                if (now >= dl) return error.Timeout;
                const rem_ns: i96 = @as(i96, dl - now) * std.time.ns_per_ms;
                self.cond.waitTimeout(self.io, &self.mutex, .{
                    .duration = .{ .raw = .{ .nanoseconds = rem_ns }, .clock = .awake },
                }) catch |err| switch (err) {
                    error.Timeout => if (self.read_idx < self.events.items.len) break else if (self.closed) return null else return error.Timeout,
                    error.Canceled => return if (self.closed) null else error.Timeout,
                };
            } else {
                self.cond.wait(self.io, &self.mutex) catch return if (self.closed) null else error.Timeout;
            }
        }

        const out = self.events.items[self.read_idx];
        self.read_idx += 1;
        if (self.read_idx == self.events.items.len) {
            self.events.clearRetainingCapacity();
            self.read_idx = 0;
        } else if (self.read_idx >= 64 and self.read_idx * 2 >= self.events.items.len) {
            const rem = self.events.items.len - self.read_idx;
            std.mem.copyForwards(OwnedKernelEvent, self.events.items[0..rem], self.events.items[self.read_idx..]);
            self.events.items.len = rem;
            self.read_idx = 0;
        }
        return out;
    }
};

pub const TerminalHandle = struct {
    client: *OctoiiClient,
    channel: *TerminalChannel,
    arena: std.heap.ArenaAllocator,
    attachment_id: core.TerminalAttachmentId,
    checkpoint: stream.ViewportCheckpoint,
    initial_size_owner: core.SizeOwnerSnapshot,
    detached: bool = false,

    /// Receives the next terminal push frame (`.output`, `.osc`, `.size_owner`, `.exited`).
    /// Returns `null` once detached or when the connection closes cleanly after draining queued events.
    pub fn nextEvent(self: *TerminalHandle, timeout_ms: ?u64) error{ Timeout, OutOfMemory }!?TerminalEvent {
        return try self.channel.popNext(timeout_ms);
    }

    pub fn sendBytes(self: *TerminalHandle, bytes: []const u8, expected_prompt_id: ?[]const u8) ClientError!void {
        return try self.client.terminalSendBytes(self.attachment_id, bytes, expected_prompt_id);
    }

    pub fn claimSize(self: *TerminalHandle, mode: core.SizeClaimMode, size: core.PtySize) ClientError!core.SizeOwnerSnapshot {
        return try self.client.terminalClaimSize(self.attachment_id, mode, size);
    }

    pub fn releaseSize(self: *TerminalHandle) ClientError!core.SizeOwnerSnapshot {
        return try self.client.terminalReleaseSize(self.attachment_id);
    }

    pub fn fetchHistory(
        self: *TerminalHandle,
        offset_from_bottom: u64,
        page_lines: u32,
    ) ClientError!Owned(stream.HistoryPage) {
        return try self.client.terminalFetchHistory(self.attachment_id, offset_from_bottom, page_lines);
    }

    pub fn detach(self: *TerminalHandle) ClientError!void {
        if (self.detached) return;
        self.detached = true;
        self.channel.markClosed();
        errdefer self.client.unregisterTerminalChannel(self.attachment_id);
        try self.client.terminalDetach(self.attachment_id);
        self.client.unregisterTerminalChannel(self.attachment_id);
    }

    /// Safe regardless of whether `client.deinit()` has already executed.
    pub fn deinit(self: *TerminalHandle) void {
        self.channel.markClosed();
        self.channel.release();
        self.arena.deinit();
        self.* = undefined;
    }
};

pub const EventStreamHandle = struct {
    client: *OctoiiClient,
    channel: *EventChannel,
    sub_id: core.EventSubId,
    start_seq: u64,
    unwatched: bool = false,

    /// Receives the next subscribed `KernelEvent`.
    /// Returns `null` once unwatched or when the connection closes cleanly after draining queued events.
    pub fn nextEvent(self: *EventStreamHandle, timeout_ms: ?u64) error{ Timeout, OutOfMemory }!?OwnedKernelEvent {
        return try self.channel.popNext(timeout_ms);
    }

    pub fn unwatch(self: *EventStreamHandle) ClientError!void {
        if (self.unwatched) return;
        self.unwatched = true;
        self.channel.markClosed();
        errdefer self.client.unregisterEventChannel(self.sub_id);
        try self.client.eventsUnwatch(self.sub_id);
        self.client.unregisterEventChannel(self.sub_id);
    }

    /// Safe regardless of whether `client.deinit()` has already executed.
    pub fn deinit(self: *EventStreamHandle) void {
        self.channel.markClosed();
        self.channel.release();
        self.* = undefined;
    }
};

const Transport = union(enum) {
    uds: struct {
        fd: std.posix.fd_t,
        wake_pipe: [2]std.posix.fd_t,
    },
    quic: struct {
        owns_tunnel: bool,
        tun: tunnel.Tunnel,
        sess: tunnel.Session,
        stream: tunnel.FramedStream,
    },
};

pub const OctoiiClient = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    transport: Transport,
    default_rpc_timeout_ms: ?u64,

    node_id: core.NodeId,
    node_name: []u8,
    server_version: []u8,
    effective_caps: core.Caps,

    write_mutex: std.Io.Mutex = .init,
    transport_closed: std.atomic.Value(bool) = .init(false),

    mutex: std.Io.Mutex = .init,
    closed: bool = false,
    next_req_id: u64 = 1,
    next_ping_nonce: u64 = 1,
    pending_rpcs: std.AutoHashMapUnmanaged(u64, *PendingRpc) = .empty,
    pending_pings: std.AutoHashMapUnmanaged(u64, *PendingPing) = .empty,
    terminals: std.AutoHashMapUnmanaged(core.TerminalAttachmentId, *TerminalChannel) = .empty,
    event_subs: std.AutoHashMapUnmanaged(core.EventSubId, *EventChannel) = .empty,

    last_error_code: ?core.KernelErrorCode = null,
    last_error_msg: ?[]u8 = null,

    reader_thread: ?std.Thread = null,

    pub fn connectUnix(
        io: std.Io,
        gpa: std.mem.Allocator,
        socket_path: []const u8,
        opts: ConnectOptions,
    ) ClientError!*OctoiiClient {
        if (socket_path.len == 0 or socket_path.len > daemon_uds.MAX_SUN_PATH_BYTES) {
            return error.PathTooLong;
        }

        const raw_fd = std.c.socket(std.c.AF.UNIX, std.c.SOCK.STREAM, 0);
        if (raw_fd < 0) return error.ConnectFailed;
        const fd: std.posix.fd_t = @intCast(raw_fd);
        var owns_fd = true;
        errdefer if (owns_fd) {
            _ = std.posix.system.close(fd);
        };

        setCloexec(fd);
        setNoSigpipe(fd);

        var addr: std.c.sockaddr.un = .{
            .family = std.c.AF.UNIX,
            .path = @splat(0),
        };
        @memcpy(addr.path[0..socket_path.len], socket_path);
        const addr_len: std.c.socklen_t = @intCast(@offsetOf(std.c.sockaddr.un, "path") + socket_path.len + 1);
        if (@hasField(std.c.sockaddr.un, "len")) {
            addr.len = @intCast(addr_len);
        }

        if (std.c.connect(fd, @ptrCast(&addr), addr_len) != 0) {
            return error.ConnectFailed;
        }

        var wake_pipe: [2]std.posix.fd_t = undefined;
        if (std.c.pipe(&wake_pipe) != 0) return error.IoError;
        var owns_wake = true;
        errdefer if (owns_wake) {
            _ = std.posix.system.close(wake_pipe[0]);
            _ = std.posix.system.close(wake_pipe[1]);
        };
        setCloexec(wake_pipe[0]);
        setCloexec(wake_pipe[1]);
        setNonblocking(wake_pipe[0]);
        setNonblocking(wake_pipe[1]);

        var transport: Transport = .{ .uds = .{
            .fd = fd,
            .wake_pipe = wake_pipe,
        } };
        owns_fd = false;
        owns_wake = false;
        errdefer destroyTransport(&transport);

        const ack = try performHandshake(io, gpa, &transport, opts);
        return try finishClientInit(io, gpa, transport, ack, opts);
    }

    pub fn connectQuic(
        io: std.Io,
        gpa: std.mem.Allocator,
        server_addr_json: []const u8,
        opts: ConnectOptions,
    ) ClientError!*OctoiiClient {
        var owns_tun = false;
        var tun_val: tunnel.Tunnel = undefined;
        const tun_ptr: *const tunnel.Tunnel = if (opts.tunnel_ptr) |ext| blk: {
            break :blk ext;
        } else blk: {
            const seed_ptr: ?*const tunnel.SecretSeed = if (opts.secret_seed) |*s| s else null;
            tun_val = tunnel.Tunnel.bind(.{
                .secret_seed = seed_ptr,
                .alpn = protocol.PROTOCOL_ALPN,
                .enable_ice = opts.enable_ice,
            }) catch |err| switch (err) {
                tunnel.Error.OutOfMemory => return error.OutOfMemory,
                else => return error.ConnectFailed,
            };
            owns_tun = true;
            break :blk &tun_val;
        };
        errdefer if (owns_tun) {
            tun_val.close();
            tun_val.deinit();
        };

        var sess = tun_ptr.connect(server_addr_json, protocol.PROTOCOL_ALPN) catch |err| switch (err) {
            tunnel.Error.OutOfMemory => return error.OutOfMemory,
            else => return error.ConnectFailed,
        };
        var owns_sess = true;
        errdefer if (owns_sess) {
            sess.close(0, "connect failed");
            sess.deinit();
        };

        var st = sess.openStream(.urgent, protocol.MAX_WIRE_FRAME_BYTES) catch |err| switch (err) {
            tunnel.Error.OutOfMemory => return error.OutOfMemory,
            else => return error.ConnectFailed,
        };
        errdefer st.deinit();

        var transport: Transport = .{ .quic = .{
            .owns_tunnel = owns_tun,
            .tun = if (owns_tun) tun_val else undefined,
            .sess = sess,
            .stream = st,
        } };
        owns_tun = false;
        owns_sess = false;
        errdefer destroyTransport(&transport);

        const ack = try performHandshake(io, gpa, &transport, opts);
        return try finishClientInit(io, gpa, transport, ack, opts);
    }

    /// Initiates transport shutdown and wakes all blocked callers and streaming handles immediately.
    pub fn close(self: *OctoiiClient) void {
        if (!self.transport_closed.swap(true, .acq_rel)) {
            switch (self.transport) {
                .uds => |u| {
                    _ = std.c.shutdown(u.fd, 2);
                    var b = [_]u8{1};
                    _ = std.c.write(u.wake_pipe[1], &b, 1);
                },
                .quic => |*q| {
                    q.sess.close(0, "client close");
                },
            }
        }
        self.mutex.lockUncancelable(self.io);
        self.markClosedLocked();
        self.mutex.unlock(self.io);
    }

    pub fn deinit(self: *OctoiiClient) void {
        self.close();

        if (self.reader_thread) |t| {
            t.join();
            self.reader_thread = null;
        }

        // Destroy transport handles strictly AFTER `reader_thread.join()` so `recv()` can never UAF.
        destroyTransport(&self.transport);

        self.mutex.lockUncancelable(self.io);
        self.markClosedLocked();

        var term_it = self.terminals.valueIterator();
        while (term_it.next()) |ch_ptr| {
            ch_ptr.*.release();
        }
        self.terminals.deinit(self.gpa);

        var ev_it = self.event_subs.valueIterator();
        while (ev_it.next()) |ch_ptr| {
            ch_ptr.*.release();
        }
        self.event_subs.deinit(self.gpa);

        self.pending_rpcs.deinit(self.gpa);
        self.pending_pings.deinit(self.gpa);
        if (self.last_error_msg) |m| self.gpa.free(m);
        self.mutex.unlock(self.io);

        self.gpa.free(self.node_name);
        self.gpa.free(self.server_version);
        self.gpa.destroy(self);
    }

    pub fn isClosed(self: *OctoiiClient) bool {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        return self.closed;
    }

    pub fn lastKernelError(self: *OctoiiClient, gpa: std.mem.Allocator) !?struct { code: core.KernelErrorCode, message: []u8 } {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        const code = self.last_error_code orelse return null;
        const msg = try gpa.dupe(u8, self.last_error_msg orelse code.asStr());
        return .{ .code = code, .message = msg };
    }

    // -------------------------------------------------------------------------
    // Core transport & multiplexing primitives
    // -------------------------------------------------------------------------

    pub fn ping(self: *OctoiiClient, timeout_ms: ?u64) ClientError!u64 {
        const eff_timeout = timeout_ms orelse self.default_rpc_timeout_ms;
        var slot: PendingPing = .{ .nonce = 0 };

        self.mutex.lockUncancelable(self.io);
        var locked = true;
        defer if (locked) self.mutex.unlock(self.io);
        if (self.closed) return error.ConnectionClosed;
        const nonce = self.next_ping_nonce;
        self.next_ping_nonce += 1;
        slot.nonce = nonce;
        try self.pending_pings.put(self.gpa, nonce, &slot);
        self.mutex.unlock(self.io);
        locked = false;

        var registered = true;
        defer if (registered) {
            self.mutex.lockUncancelable(self.io);
            _ = self.pending_pings.remove(nonce);
            self.mutex.unlock(self.io);
        };

        const start_ms = nowAwakeMs(self.io);
        self.sendWireFrame(.{ .ping = .{ .nonce = nonce } }) catch |err| {
            return err;
        };

        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        const deadline_ms: ?u64 = if (eff_timeout) |ms| nowAwakeMs(self.io) +| ms else null;
        while (!slot.done and !slot.disconnected and !self.closed) {
            if (deadline_ms) |dl| {
                const now = nowAwakeMs(self.io);
                if (now >= dl) return error.Timeout;
                const rem_ns: i96 = @as(i96, dl - now) * std.time.ns_per_ms;
                slot.cond.waitTimeout(self.io, &self.mutex, .{
                    .duration = .{ .raw = .{ .nanoseconds = rem_ns }, .clock = .awake },
                }) catch |err| switch (err) {
                    error.Timeout => {
                        if (slot.done) break;
                        if (slot.disconnected or self.closed) return error.ConnectionClosed;
                        return error.Timeout;
                    },
                    error.Canceled => return error.ConnectionClosed,
                };
            } else {
                slot.cond.wait(self.io, &self.mutex) catch return error.ConnectionClosed;
            }
        }
        _ = self.pending_pings.remove(nonce);
        registered = false;

        if (!slot.done) return error.ConnectionClosed;
        const end_ms = nowAwakeMs(self.io);
        return end_ms -| start_ms;
    }

    pub fn callRpcRaw(
        self: *OctoiiClient,
        call: protocol.RpcCall,
        idempotency_key: ?[]const u8,
        timeout_ms: ?u64,
    ) ClientError!OwnedRpcResult {
        return try self.executeRpcSlot(call, idempotency_key, .generic, .none, timeout_ms);
    }

    fn callTyped(
        self: *OctoiiClient,
        comptime T: type,
        call: protocol.RpcCall,
        idempotency_key: ?[]const u8,
        timeout_ms: ?u64,
        comptime extract: fn (protocol.RpcReply) ClientError!T,
    ) ClientError!Owned(T) {
        var raw = try self.callRpcRaw(call, idempotency_key, timeout_ms);
        errdefer raw.deinit();

        switch (raw.result) {
            .ok => |rep| {
                const val = try extract(rep);
                return .{ .arena = raw.arena, .value = val };
            },
            .err => |kerr| {
                self.recordKernelError(kerr);
                return kerr.code.toError();
            },
        }
    }

    fn callUnit(
        self: *OctoiiClient,
        call: protocol.RpcCall,
        idempotency_key: ?[]const u8,
        timeout_ms: ?u64,
    ) ClientError!void {
        var raw = try self.callRpcRaw(call, idempotency_key, timeout_ms);
        defer raw.deinit();
        switch (raw.result) {
            .ok => |rep| switch (rep) {
                .ok => return,
                else => return error.ProtocolError,
            },
            .err => |kerr| {
                self.recordKernelError(kerr);
                return kerr.code.toError();
            },
        }
    }

    // -------------------------------------------------------------------------
    // 1. node.*
    // -------------------------------------------------------------------------

    pub fn nodeInfo(self: *OctoiiClient) ClientError!Owned(protocol.NodeInfo) {
        return self.callTyped(protocol.NodeInfo, .{ .node_info = .{} }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!protocol.NodeInfo {
                return switch (rep) {
                    .node_info => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn nodeMetrics(self: *OctoiiClient) ClientError!Owned(protocol.NodeMetrics) {
        return self.callTyped(protocol.NodeMetrics, .{ .node_metrics = .{} }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!protocol.NodeMetrics {
                return switch (rep) {
                    .node_metrics => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn nodeSyncStatus(self: *OctoiiClient, session_id: ?core.SessionId) ClientError!Owned(protocol.NodeSyncStatus) {
        return self.callTyped(protocol.NodeSyncStatus, .{ .node_sync_status = .{ .session_id = session_id } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!protocol.NodeSyncStatus {
                return switch (rep) {
                    .node_sync_status => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn nodeSync(self: *OctoiiClient, peer: ?core.NodeId, session_id: ?core.SessionId) ClientError!Owned(protocol.NodeSyncStatus) {
        return self.callTyped(protocol.NodeSyncStatus, .{ .node_sync = .{ .peer = peer, .session_id = session_id } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!protocol.NodeSyncStatus {
                return switch (rep) {
                    .node_sync_status => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    // -------------------------------------------------------------------------
    // 2. session.*
    // -------------------------------------------------------------------------

    pub fn sessionCreate(
        self: *OctoiiClient,
        req: @FieldType(protocol.RpcCall, "session_create"),
        idempotency_key: ?[]const u8,
    ) ClientError!Owned(core.Session) {
        return self.callTyped(core.Session, .{ .session_create = req }, idempotency_key, null, extractSession);
    }

    pub fn sessionGet(self: *OctoiiClient, session_id: core.SessionId) ClientError!Owned(core.Session) {
        return self.callTyped(core.Session, .{ .session_get = .{ .session_id = session_id } }, null, null, extractSession);
    }

    pub fn sessionList(
        self: *OctoiiClient,
        include_archived: bool,
        include_deleted: bool,
    ) ClientError!Owned([]const core.Session) {
        return self.callTyped([]const core.Session, .{ .session_list = .{
            .include_archived = include_archived,
            .include_deleted = include_deleted,
        } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError![]const core.Session {
                return switch (rep) {
                    .session_list => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn sessionUpdateStatus(
        self: *OctoiiClient,
        req: @FieldType(protocol.RpcCall, "session_update_status"),
    ) ClientError!Owned(core.Session) {
        return self.callTyped(core.Session, .{ .session_update_status = req }, null, null, extractSession);
    }

    pub fn sessionUpdateMetadata(
        self: *OctoiiClient,
        req: @FieldType(protocol.RpcCall, "session_update_metadata"),
    ) ClientError!Owned(core.Session) {
        return self.callTyped(core.Session, .{ .session_update_metadata = req }, null, null, extractSession);
    }

    pub fn sessionUpdateFsScope(
        self: *OctoiiClient,
        req: @FieldType(protocol.RpcCall, "session_update_fs_scope"),
    ) ClientError!Owned(core.Session) {
        return self.callTyped(core.Session, .{ .session_update_fs_scope = req }, null, null, extractSession);
    }

    pub fn sessionDelete(self: *OctoiiClient, session_id: core.SessionId, expected_rev: ?u64) ClientError!void {
        return self.callUnit(.{ .session_delete = .{ .session_id = session_id, .expected_rev = expected_rev } }, null, null);
    }

    // -------------------------------------------------------------------------
    // 3. fs.*
    // -------------------------------------------------------------------------

    pub fn fsRead(self: *OctoiiClient, req: @FieldType(protocol.RpcCall, "fs_read")) ClientError!Owned(protocol.FileSlice) {
        return self.callTyped(protocol.FileSlice, .{ .fs_read = req }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!protocol.FileSlice {
                return switch (rep) {
                    .fs_slice => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    // -------------------------------------------------------------------------
    // 4. proc.*
    // -------------------------------------------------------------------------

    pub fn procSpawn(
        self: *OctoiiClient,
        req: protocol.SpawnProcRequest,
        idempotency_key: ?[]const u8,
    ) ClientError!core.ProcInstance {
        var res = try self.callTyped(core.ProcInstance, .{ .proc_spawn = req }, idempotency_key, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!core.ProcInstance {
                return switch (rep) {
                    .proc_spawned => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
        defer res.deinit();
        return res.value;
    }

    pub fn procGet(self: *OctoiiClient, target: core.ProcInstance) ClientError!Owned(protocol.ProcView) {
        return self.callTyped(protocol.ProcView, .{ .proc_get = .{ .target = target } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!protocol.ProcView {
                return switch (rep) {
                    .proc => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn procList(
        self: *OctoiiClient,
        session_id: ?core.SessionId,
        include_exited: bool,
    ) ClientError!Owned([]const protocol.ProcView) {
        return self.callTyped([]const protocol.ProcView, .{ .proc_list = .{
            .session_id = session_id,
            .include_exited = include_exited,
        } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError![]const protocol.ProcView {
                return switch (rep) {
                    .proc_list => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn procStop(
        self: *OctoiiClient,
        target: core.ProcInstance,
        sig: core.StopSignal,
        cascade: bool,
    ) ClientError!void {
        return self.callUnit(.{ .proc_stop = .{ .target = target, .signal = sig, .cascade = cascade } }, null, null);
    }

    pub fn procPause(self: *OctoiiClient, target: core.ProcInstance, cascade: bool) ClientError!void {
        return self.callUnit(.{ .proc_pause = .{ .target = target, .cascade = cascade } }, null, null);
    }

    pub fn procResume(self: *OctoiiClient, target: core.ProcInstance, cascade: bool) ClientError!void {
        return self.callUnit(.{ .proc_resume = .{ .target = target, .cascade = cascade } }, null, null);
    }

    pub fn procWait(self: *OctoiiClient, target: core.ProcInstance, timeout_ms: ?u64) ClientError!protocol.ProcWaitReply {
        // Ensure client wait exceeds daemon-side timeout (or blocks cleanly until daemon answers / disconnects).
        const client_wait: ?u64 = if (timeout_ms) |ms| ms +| 5_000 else null;
        var res = try self.callTyped(protocol.ProcWaitReply, .{ .proc_wait = .{
            .target = target,
            .timeout_ms = timeout_ms,
        } }, null, client_wait, struct {
            fn f(rep: protocol.RpcReply) ClientError!protocol.ProcWaitReply {
                return switch (rep) {
                    .proc_wait => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
        defer res.deinit();
        return res.value;
    }

    pub fn procRead(
        self: *OctoiiClient,
        target: core.ProcInstance,
        include_history_tail: bool,
        history_lines: u32,
    ) ClientError!Owned(core.ProcReadSnapshot) {
        return self.callTyped(core.ProcReadSnapshot, .{ .proc_read = .{
            .target = target,
            .include_history_tail = include_history_tail,
            .history_lines = history_lines,
        } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!core.ProcReadSnapshot {
                return switch (rep) {
                    .proc_read => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn procGrep(self: *OctoiiClient, target: core.ProcInstance, query: core.GrepQuery) ClientError!Owned(protocol.ProcGrepReply) {
        return self.callTyped(protocol.ProcGrepReply, .{ .proc_grep = .{ .target = target, .query = query } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!protocol.ProcGrepReply {
                return switch (rep) {
                    .proc_grep => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn procPipeWrite(
        self: *OctoiiClient,
        target: core.ProcInstance,
        data: []const u8,
        close_stdin: bool,
    ) ClientError!u64 {
        var res = try self.callTyped(u64, .{ .proc_pipe_write = .{
            .target = target,
            .data = protocol.Bytes.init(data),
            .close_stdin = close_stdin,
        } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!u64 {
                return switch (rep) {
                    .proc_pipe_written => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
        defer res.deinit();
        return res.value;
    }

    pub fn procPipeRead(
        self: *OctoiiClient,
        target: core.ProcInstance,
        pipe_stream: protocol.PipeStream,
        max_bytes: u32,
        timeout_ms: ?u64,
    ) ClientError!Owned(protocol.PipeChunk) {
        const client_wait: ?u64 = if (timeout_ms) |ms| ms +| 5_000 else null;
        return self.callTyped(protocol.PipeChunk, .{ .proc_pipe_read = .{
            .target = target,
            .stream = pipe_stream,
            .max_bytes = max_bytes,
            .timeout_ms = timeout_ms,
        } }, null, client_wait, struct {
            fn f(rep: protocol.RpcReply) ClientError!protocol.PipeChunk {
                return switch (rep) {
                    .proc_pipe_chunk => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    // -------------------------------------------------------------------------
    // 5. terminal.*
    // -------------------------------------------------------------------------

    pub fn terminalAttach(
        self: *OctoiiClient,
        target: core.ProcInstance,
        role: core.TerminalRole,
        initial_size: ?core.PtySize,
    ) ClientError!TerminalHandle {
        const ch = try TerminalChannel.create(self.io, self.gpa);
        errdefer ch.release();

        var raw = try self.executeRpcSlot(
            .{ .terminal_attach = .{ .target = target, .role = role, .initial_size = initial_size } },
            null,
            .terminal_attach,
            .{ .terminal = ch },
            null,
        );
        errdefer raw.deinit();

        switch (raw.result) {
            .ok => |rep| switch (rep) {
                .terminal_attach => |ta| {
                    return .{
                        .client = self,
                        .channel = ch,
                        .arena = raw.arena,
                        .attachment_id = ta.attachment_id,
                        .checkpoint = ta.checkpoint,
                        .initial_size_owner = ta.size_owner,
                    };
                },
                else => {
                    ch.markClosed();
                    return error.ProtocolError;
                },
            },
            .err => |kerr| {
                self.recordKernelError(kerr);
                return kerr.code.toError();
            },
        }
    }

    pub fn terminalDetach(self: *OctoiiClient, attachment_id: core.TerminalAttachmentId) ClientError!void {
        return self.callUnit(.{ .terminal_detach = .{ .attachment_id = attachment_id } }, null, null);
    }

    pub fn terminalSendBytes(
        self: *OctoiiClient,
        attachment_id: core.TerminalAttachmentId,
        bytes: []const u8,
        expected_prompt_id: ?[]const u8,
    ) ClientError!void {
        return self.callUnit(.{ .terminal_send_bytes = .{
            .attachment_id = attachment_id,
            .bytes = protocol.Bytes.init(bytes),
            .expected_prompt_id = expected_prompt_id,
        } }, null, null);
    }

    pub fn terminalClaimSize(
        self: *OctoiiClient,
        attachment_id: core.TerminalAttachmentId,
        mode: core.SizeClaimMode,
        size: core.PtySize,
    ) ClientError!core.SizeOwnerSnapshot {
        var res = try self.callTyped(core.SizeOwnerSnapshot, .{ .terminal_claim_size = .{
            .attachment_id = attachment_id,
            .mode = mode,
            .size = size,
        } }, null, null, extractSizeOwner);
        defer res.deinit();
        return res.value;
    }

    pub fn terminalReleaseSize(self: *OctoiiClient, attachment_id: core.TerminalAttachmentId) ClientError!core.SizeOwnerSnapshot {
        var res = try self.callTyped(core.SizeOwnerSnapshot, .{ .terminal_release_size = .{
            .attachment_id = attachment_id,
        } }, null, null, extractSizeOwner);
        defer res.deinit();
        return res.value;
    }

    pub fn terminalFetchHistory(
        self: *OctoiiClient,
        attachment_id: core.TerminalAttachmentId,
        offset_from_bottom: u64,
        page_lines: u32,
    ) ClientError!Owned(stream.HistoryPage) {
        return self.callTyped(stream.HistoryPage, .{ .terminal_fetch_history = .{
            .attachment_id = attachment_id,
            .offset_from_bottom = offset_from_bottom,
            .page_lines = page_lines,
        } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!stream.HistoryPage {
                return switch (rep) {
                    .terminal_history => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    // -------------------------------------------------------------------------
    // 6. queue.*
    // -------------------------------------------------------------------------

    pub fn queueSend(
        self: *OctoiiClient,
        req: @FieldType(protocol.RpcCall, "queue_send"),
        idempotency_key: ?[]const u8,
    ) ClientError!Owned(core.QueueItem) {
        return self.callTyped(core.QueueItem, .{ .queue_send = req }, idempotency_key, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!core.QueueItem {
                return switch (rep) {
                    .queue_item => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn queueList(
        self: *OctoiiClient,
        req: @FieldType(protocol.RpcCall, "queue_list"),
    ) ClientError!Owned([]const core.QueueItem) {
        return self.callTyped([]const core.QueueItem, .{ .queue_list = req }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError![]const core.QueueItem {
                return switch (rep) {
                    .queue_list => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn queueCancel(self: *OctoiiClient, session_id: core.SessionId, item_id: core.QueueItemId) ClientError!void {
        return self.callUnit(.{ .queue_cancel = .{ .session_id = session_id, .item_id = item_id } }, null, null);
    }

    // -------------------------------------------------------------------------
    // 7. ask.*
    // -------------------------------------------------------------------------

    pub fn askOpen(self: *OctoiiClient, req: core.AskRequest, idempotency_key: ?[]const u8) ClientError!Owned(core.AskRecord) {
        return self.callTyped(core.AskRecord, .{ .ask_open = .{ .request = req } }, idempotency_key, null, extractAskRecord);
    }

    pub fn askReply(
        self: *OctoiiClient,
        ask_id: core.AskId,
        expected_digest: [32]u8,
        answer: []const u8,
    ) ClientError!Owned(core.AskRecord) {
        return self.callTyped(core.AskRecord, .{ .ask_reply = .{
            .ask_id = ask_id,
            .expected_digest = expected_digest,
            .answer = answer,
        } }, null, null, extractAskRecord);
    }

    pub fn askCancel(self: *OctoiiClient, ask_id: core.AskId, reason: ?[]const u8) ClientError!Owned(core.AskRecord) {
        return self.callTyped(core.AskRecord, .{ .ask_cancel = .{
            .ask_id = ask_id,
            .reason = reason,
        } }, null, null, extractAskRecord);
    }

    pub fn askList(self: *OctoiiClient, session_id: ?core.SessionId, status: ?core.AskStatus) ClientError!Owned([]const core.AskRecord) {
        return self.callTyped([]const core.AskRecord, .{ .ask_list = .{
            .session_id = session_id,
            .status = status,
        } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError![]const core.AskRecord {
                return switch (rep) {
                    .ask_list => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    // -------------------------------------------------------------------------
    // 8. artifact.*
    // -------------------------------------------------------------------------

    pub fn artifactPut(
        self: *OctoiiClient,
        session_id: core.SessionId,
        mime: []const u8,
        name: ?[]const u8,
        data: []const u8,
        idempotency_key: ?[]const u8,
    ) ClientError!Owned(core.ArtifactMeta) {
        return self.callTyped(core.ArtifactMeta, .{ .artifact_put = .{
            .session_id = session_id,
            .mime = mime,
            .name = name,
            .data = protocol.Bytes.init(data),
        } }, idempotency_key, null, extractArtifactMeta);
    }

    pub fn artifactGet(
        self: *OctoiiClient,
        session_id: core.SessionId,
        hash_hex: []const u8,
    ) ClientError!Owned(core.ArtifactBlob) {
        return self.callTyped(core.ArtifactBlob, .{ .artifact_get = .{
            .session_id = session_id,
            .hash_hex = hash_hex,
        } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!core.ArtifactBlob {
                return switch (rep) {
                    .artifact_blob => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn artifactStat(
        self: *OctoiiClient,
        session_id: core.SessionId,
        hash_hex: []const u8,
    ) ClientError!Owned(core.ArtifactMeta) {
        return self.callTyped(core.ArtifactMeta, .{ .artifact_stat = .{
            .session_id = session_id,
            .hash_hex = hash_hex,
        } }, null, null, extractArtifactMeta);
    }

    pub fn artifactList(self: *OctoiiClient, session_id: core.SessionId) ClientError!Owned([]const core.ArtifactMeta) {
        return self.callTyped([]const core.ArtifactMeta, .{ .artifact_list = .{ .session_id = session_id } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError![]const core.ArtifactMeta {
                return switch (rep) {
                    .artifact_list => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    // -------------------------------------------------------------------------
    // 9. events.*
    // -------------------------------------------------------------------------

    pub fn eventsWatch(self: *OctoiiClient, after_seq: u64, session_id: ?core.SessionId) ClientError!EventStreamHandle {
        const ch = try EventChannel.create(self.io, self.gpa);
        errdefer ch.release();

        var raw = try self.executeRpcSlot(
            .{ .events_watch = .{ .after_seq = after_seq, .session_id = session_id } },
            null,
            .events_watch,
            .{ .events = ch },
            null,
        );
        defer raw.deinit();

        switch (raw.result) {
            .ok => |rep| switch (rep) {
                .events_watched => |ew| {
                    return .{
                        .client = self,
                        .channel = ch,
                        .sub_id = ew.sub_id,
                        .start_seq = ew.start_seq,
                    };
                },
                else => {
                    ch.markClosed();
                    return error.ProtocolError;
                },
            },
            .err => |kerr| {
                self.recordKernelError(kerr);
                return kerr.code.toError();
            },
        }
    }

    pub fn eventsUnwatch(self: *OctoiiClient, sub_id: core.EventSubId) ClientError!void {
        return self.callUnit(.{ .events_unwatch = .{ .sub_id = sub_id } }, null, null);
    }

    // -------------------------------------------------------------------------
    // 10. grant.* & 11. vault.*
    // -------------------------------------------------------------------------

    pub fn grantRevoke(
        self: *OctoiiClient,
        target: protocol.RevokeTarget,
        reason: ?[]const u8,
    ) ClientError!Owned(protocol.RevocationEntry) {
        return self.callTyped(protocol.RevocationEntry, .{ .grant_revoke = .{
            .target = target,
            .reason = reason,
        } }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError!protocol.RevocationEntry {
                return switch (rep) {
                    .grant_revoked => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn grantListRevocations(self: *OctoiiClient) ClientError!Owned([]const protocol.RevocationEntry) {
        return self.callTyped([]const protocol.RevocationEntry, .{ .grant_list_revocations = .{} }, null, null, struct {
            fn f(rep: protocol.RpcReply) ClientError![]const protocol.RevocationEntry {
                return switch (rep) {
                    .grant_revocations => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    pub fn vaultProxyRequest(self: *OctoiiClient, req: protocol.VaultProxyRequest) ClientError!Owned(protocol.VaultProxyReply) {
        const client_wait: ?u64 = @as(u64, req.timeout_ms) +| 5_000;
        return self.callTyped(protocol.VaultProxyReply, .{ .vault_proxy_request = req }, null, client_wait, struct {
            fn f(rep: protocol.RpcReply) ClientError!protocol.VaultProxyReply {
                return switch (rep) {
                    .vault_proxy_reply => |v| v,
                    else => error.ProtocolError,
                };
            }
        }.f);
    }

    // -------------------------------------------------------------------------
    // Internal implementation
    // -------------------------------------------------------------------------

    fn finishClientInit(
        io: std.Io,
        gpa: std.mem.Allocator,
        transport: Transport,
        ack_parsed: protocol.ParsedFrame,
        opts: ConnectOptions,
    ) ClientError!*OctoiiClient {
        var mut_ack = ack_parsed;
        defer mut_ack.deinit();

        const ack = switch (mut_ack.frame) {
            .hello_ack => |a| a,
            else => return error.HandshakeRejected,
        };

        const self = try gpa.create(OctoiiClient);
        errdefer gpa.destroy(self);

        const name_dup = try gpa.dupe(u8, ack.node_name);
        errdefer gpa.free(name_dup);
        const ver_dup = try gpa.dupe(u8, ack.server_version);
        errdefer gpa.free(ver_dup);

        self.* = .{
            .io = io,
            .gpa = gpa,
            .transport = transport,
            .default_rpc_timeout_ms = opts.default_rpc_timeout_ms,
            .node_id = ack.node_id,
            .node_name = name_dup,
            .server_version = ver_dup,
            .effective_caps = ack.effective_caps,
        };

        self.reader_thread = std.Thread.spawn(.{}, readerThreadMain, .{self}) catch return error.IoError;
        return self;
    }

    fn executeRpcSlot(
        self: *OctoiiClient,
        call: protocol.RpcCall,
        idempotency_key: ?[]const u8,
        kind: PendingKind,
        chan_slot: PendingChannelSlot,
        timeout_ms: ?u64,
    ) ClientError!OwnedRpcResult {
        const eff_timeout = timeout_ms orelse self.default_rpc_timeout_ms;
        var slot: PendingRpc = .{
            .req_id = 0,
            .kind = kind,
            .chan_slot = chan_slot,
        };

        self.mutex.lockUncancelable(self.io);
        var locked = true;
        defer if (locked) self.mutex.unlock(self.io);
        if (self.closed) return error.ConnectionClosed;
        const req_id = self.next_req_id;
        self.next_req_id += 1;
        slot.req_id = req_id;
        // Reserve capacity BEFORE sending RPC so reader-thread insertion of terminal/event
        // channels on `.ok` cannot fail with OutOfMemory after reply arrives.
        switch (kind) {
            .terminal_attach => try self.terminals.ensureUnusedCapacity(self.gpa, 1),
            .events_watch => try self.event_subs.ensureUnusedCapacity(self.gpa, 1),
            .generic => {},
        }
        try self.pending_rpcs.put(self.gpa, req_id, &slot);
        self.mutex.unlock(self.io);
        locked = false;

        var registered = true;
        errdefer if (registered) {
            self.mutex.lockUncancelable(self.io);
            _ = self.pending_rpcs.remove(req_id);
            if (slot.registered_chan) {
                switch (slot.chan_slot) {
                    .terminal => |ch| {
                        if (self.terminals.fetchRemove(ch.attachment_id)) |kv| {
                            kv.value.markClosed();
                            kv.value.release();
                        }
                    },
                    .events => |ch| {
                        if (self.event_subs.fetchRemove(ch.sub_id)) |kv| {
                            kv.value.markClosed();
                            kv.value.release();
                        }
                    },
                    .none => {},
                }
            }
            if (slot.parsed) |*p| {
                p.deinit();
                slot.parsed = null;
            }
            self.mutex.unlock(self.io);
        };

        try self.sendWireFrame(.{ .rpc_call = .{
            .req_id = req_id,
            .idempotency_key = idempotency_key,
            .call = call,
        } });

        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        const deadline_ms: ?u64 = if (eff_timeout) |ms| nowAwakeMs(self.io) +| ms else null;
        while (!slot.done and !slot.disconnected and !self.closed) {
            if (deadline_ms) |dl| {
                const now = nowAwakeMs(self.io);
                if (now >= dl) {
                    _ = self.pending_rpcs.remove(req_id);
                    return error.Timeout;
                }
                const rem_ns: i96 = @as(i96, dl - now) * std.time.ns_per_ms;
                slot.cond.waitTimeout(self.io, &self.mutex, .{
                    .duration = .{ .raw = .{ .nanoseconds = rem_ns }, .clock = .awake },
                }) catch |err| switch (err) {
                    error.Timeout => {
                        if (slot.done) break;
                        _ = self.pending_rpcs.remove(req_id);
                        if (slot.disconnected or self.closed) return error.ConnectionClosed;
                        return error.Timeout;
                    },
                    error.Canceled => {
                        _ = self.pending_rpcs.remove(req_id);
                        return error.ConnectionClosed;
                    },
                };
            } else {
                slot.cond.wait(self.io, &self.mutex) catch {
                    _ = self.pending_rpcs.remove(req_id);
                    return error.ConnectionClosed;
                };
            }
        }
        _ = self.pending_rpcs.remove(req_id);
        registered = false;

        if (!slot.done or slot.parsed == null) {
            if (slot.parsed) |*p| p.deinit();
            return error.ConnectionClosed;
        }

        const pf = slot.parsed.?;
        slot.parsed = null;
        const result = switch (pf.frame) {
            .rpc_reply => |rep| rep.result,
            else => {
                var mut_pf = pf;
                mut_pf.deinit();
                return error.ProtocolError;
            },
        };
        return .{
            .arena = pf.arena,
            .result = result,
        };
    }

    fn recordKernelError(self: *OctoiiClient, kerr: core.KernelError) void {
        const dup = self.gpa.dupe(u8, kerr.message) catch null;
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        self.last_error_code = kerr.code;
        if (self.last_error_msg) |old| self.gpa.free(old);
        self.last_error_msg = dup;
    }

    fn unregisterTerminalChannel(self: *OctoiiClient, attachment_id: core.TerminalAttachmentId) void {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        if (self.terminals.fetchRemove(attachment_id)) |kv| {
            kv.value.markClosed();
            kv.value.release();
        }
    }

    fn unregisterEventChannel(self: *OctoiiClient, sub_id: core.EventSubId) void {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        if (self.event_subs.fetchRemove(sub_id)) |kv| {
            kv.value.markClosed();
            kv.value.release();
        }
    }

    fn markClosedLocked(self: *OctoiiClient) void {
        if (self.closed) return;
        self.closed = true;

        var rpc_it = self.pending_rpcs.valueIterator();
        while (rpc_it.next()) |slot_ptr| {
            slot_ptr.*.disconnected = true;
            slot_ptr.*.cond.broadcast(self.io);
        }

        var ping_it = self.pending_pings.valueIterator();
        while (ping_it.next()) |slot_ptr| {
            slot_ptr.*.disconnected = true;
            slot_ptr.*.cond.broadcast(self.io);
        }

        var term_it = self.terminals.valueIterator();
        while (term_it.next()) |ch_ptr| {
            ch_ptr.*.markClosed();
        }

        var ev_it = self.event_subs.valueIterator();
        while (ev_it.next()) |ch_ptr| {
            ch_ptr.*.markClosed();
        }
    }

    fn sendWireFrame(self: *OctoiiClient, frame: protocol.WireFrame) ClientError!void {
        if (self.transport_closed.load(.acquire)) return error.ConnectionClosed;
        switch (self.transport) {
            .uds => |u| {
                var aw: std.Io.Writer.Allocating = .init(self.gpa);
                defer aw.deinit();
                protocol.writeLengthPrefixedFrame(&aw.writer, self.gpa, frame) catch |err| switch (err) {
                    error.OutOfMemory => return error.OutOfMemory,
                    error.FrameTooLarge => return error.FrameTooLarge,
                    else => return error.ProtocolError,
                };

                self.write_mutex.lockUncancelable(self.io);
                defer self.write_mutex.unlock(self.io);
                if (self.transport_closed.load(.acquire)) return error.ConnectionClosed;
                writeAllFd(u.fd, aw.written()) catch return error.ConnectionClosed;
            },
            .quic => |*q| {
                const payload = protocol.encodeFrame(self.gpa, frame) catch |err| switch (err) {
                    error.OutOfMemory => return error.OutOfMemory,
                    error.FrameTooLarge => return error.FrameTooLarge,
                    else => return error.ProtocolError,
                };
                defer self.gpa.free(payload);

                self.write_mutex.lockUncancelable(self.io);
                defer self.write_mutex.unlock(self.io);
                if (self.transport_closed.load(.acquire)) return error.ConnectionClosed;
                var mut_stream = q.stream;
                mut_stream.send(payload) catch return error.ConnectionClosed;
            },
        }
    }

    fn readerThreadMain(self: *OctoiiClient) void {
        while (!self.transport_closed.load(.acquire)) {
            const parsed_opt = recvTransportFrame(self.gpa, &self.transport, &self.transport_closed, null) catch break;
            var parsed = parsed_opt orelse break;

            switch (parsed.frame) {
                .rpc_reply => |rep| {
                    self.mutex.lockUncancelable(self.io);
                    if (self.pending_rpcs.fetchRemove(rep.req_id)) |kv| {
                        const slot = kv.value;
                        // Register push channel atomically under `self.mutex` BEFORE waking caller or reading next frame!
                        if (rep.result == .ok) {
                            switch (slot.kind) {
                                .terminal_attach => switch (rep.result.ok) {
                                    .terminal_attach => |ta| switch (slot.chan_slot) {
                                        .terminal => |ch| {
                                            ch.attachment_id = ta.attachment_id;
                                            ch.retain();
                                            self.terminals.putAssumeCapacity(ta.attachment_id, ch);
                                            slot.registered_chan = true;
                                        },
                                        else => {},
                                    },
                                    else => {},
                                },
                                .events_watch => switch (rep.result.ok) {
                                    .events_watched => |ew| switch (slot.chan_slot) {
                                        .events => |ch| {
                                            ch.sub_id = ew.sub_id;
                                            ch.retain();
                                            self.event_subs.putAssumeCapacity(ew.sub_id, ch);
                                            slot.registered_chan = true;
                                        },
                                        else => {},
                                    },
                                    else => {},
                                },
                                .generic => {},
                            }
                        }
                        slot.parsed = parsed;
                        slot.done = true;
                        slot.cond.signal(self.io);
                        self.mutex.unlock(self.io);
                    } else {
                        self.mutex.unlock(self.io);
                        parsed.deinit();
                    }
                },
                .pong => |p| {
                    self.mutex.lockUncancelable(self.io);
                    if (self.pending_pings.fetchRemove(p.nonce)) |kv| {
                        kv.value.done = true;
                        kv.value.cond.signal(self.io);
                    }
                    self.mutex.unlock(self.io);
                    parsed.deinit();
                },
                .terminal_output => |to| {
                    self.dispatchTerminalOutput(to.attachment_id, to.seq, to.encoding, to.payload.data);
                    parsed.deinit();
                },
                .terminal_osc => |to| {
                    self.dispatchTerminalOsc(to.attachment_id, to.seq, to.kind, to.payload_json);
                    parsed.deinit();
                },
                .terminal_size_owner => |tso| {
                    self.dispatchTerminalEvent(tso.attachment_id, .{ .size_owner = tso.snapshot });
                    parsed.deinit();
                },
                .terminal_exited => |te| {
                    self.dispatchTerminalEvent(te.attachment_id, .{ .exited = .{
                        .instance = te.instance,
                        .code = te.code,
                        .reason = te.reason,
                    } });
                    parsed.deinit();
                },
                .kernel_event => |ke| {
                    self.dispatchKernelEvent(parsed, ke.sub_id, ke.event);
                },
                else => {
                    parsed.deinit();
                },
            }
        }

        self.mutex.lockUncancelable(self.io);
        self.markClosedLocked();
        self.mutex.unlock(self.io);
    }

    fn retainTerminalLocked(self: *OctoiiClient, attachment_id: core.TerminalAttachmentId) ?*TerminalChannel {
        const ch = self.terminals.get(attachment_id) orelse return null;
        ch.mutex.lockUncancelable(self.io);
        const closed = ch.closed;
        ch.mutex.unlock(self.io);
        if (closed) {
            if (self.terminals.fetchRemove(attachment_id)) |kv| {
                kv.value.release();
            }
            return null;
        }
        ch.retain();
        return ch;
    }

    fn dispatchTerminalOutput(
        self: *OctoiiClient,
        attachment_id: core.TerminalAttachmentId,
        seq: u64,
        encoding: stream.WireEncoding,
        payload: []const u8,
    ) void {
        self.mutex.lockUncancelable(self.io);
        const ch = self.retainTerminalLocked(attachment_id);
        self.mutex.unlock(self.io);
        const channel = ch orelse return;
        defer channel.release();

        var arena_state = std.heap.ArenaAllocator.init(self.gpa);
        errdefer arena_state.deinit();
        const decoded = stream.decodePayload(arena_state.allocator(), encoding, payload) catch return;

        channel.pushEvent(.{
            .arena = arena_state,
            .attachment_id = attachment_id,
            .kind = .{ .output = .{ .seq = seq, .bytes = decoded } },
        });
    }

    fn dispatchTerminalOsc(
        self: *OctoiiClient,
        attachment_id: core.TerminalAttachmentId,
        seq: u64,
        kind: []const u8,
        payload_json: []const u8,
    ) void {
        self.mutex.lockUncancelable(self.io);
        const ch = self.retainTerminalLocked(attachment_id);
        self.mutex.unlock(self.io);
        const channel = ch orelse return;
        defer channel.release();

        var arena_state = std.heap.ArenaAllocator.init(self.gpa);
        errdefer arena_state.deinit();
        const arena = arena_state.allocator();
        const k_dup = arena.dupe(u8, kind) catch return;
        const j_dup = arena.dupe(u8, payload_json) catch return;

        channel.pushEvent(.{
            .arena = arena_state,
            .attachment_id = attachment_id,
            .kind = .{ .osc = .{ .seq = seq, .kind = k_dup, .payload_json = j_dup } },
        });
    }

    fn dispatchTerminalEvent(
        self: *OctoiiClient,
        attachment_id: core.TerminalAttachmentId,
        kind: TerminalEventKind,
    ) void {
        self.mutex.lockUncancelable(self.io);
        const ch = self.retainTerminalLocked(attachment_id);
        self.mutex.unlock(self.io);
        const channel = ch orelse return;
        defer channel.release();

        channel.pushEvent(.{
            .arena = std.heap.ArenaAllocator.init(self.gpa),
            .attachment_id = attachment_id,
            .kind = kind,
        });
    }

    fn dispatchKernelEvent(
        self: *OctoiiClient,
        parsed: protocol.ParsedFrame,
        sub_id: core.EventSubId,
        event: core.KernelEvent,
    ) void {
        var mut_parsed = parsed;
        self.mutex.lockUncancelable(self.io);
        const ch = blk: {
            const c = self.event_subs.get(sub_id) orelse break :blk null;
            c.mutex.lockUncancelable(self.io);
            const closed = c.closed;
            c.mutex.unlock(self.io);
            if (closed) {
                if (self.event_subs.fetchRemove(sub_id)) |kv| kv.value.release();
                break :blk null;
            }
            c.retain();
            break :blk c;
        };
        self.mutex.unlock(self.io);

        const channel = ch orelse {
            mut_parsed.deinit();
            return;
        };
        defer channel.release();

        channel.pushEvent(.{
            .parsed = mut_parsed,
            .sub_id = sub_id,
            .event = event,
        });
    }
};

fn extractSession(rep: protocol.RpcReply) ClientError!core.Session {
    return switch (rep) {
        .session => |v| v,
        else => error.ProtocolError,
    };
}

fn extractSizeOwner(rep: protocol.RpcReply) ClientError!core.SizeOwnerSnapshot {
    return switch (rep) {
        .terminal_size_owner => |v| v,
        else => error.ProtocolError,
    };
}

fn extractAskRecord(rep: protocol.RpcReply) ClientError!core.AskRecord {
    return switch (rep) {
        .ask_record => |v| v,
        else => error.ProtocolError,
    };
}

fn extractArtifactMeta(rep: protocol.RpcReply) ClientError!core.ArtifactMeta {
    return switch (rep) {
        .artifact_meta => |v| v,
        else => error.ProtocolError,
    };
}

fn performHandshake(
    io: std.Io,
    gpa: std.mem.Allocator,
    transport: *Transport,
    opts: ConnectOptions,
) ClientError!protocol.ParsedFrame {
    const hello: protocol.WireFrame = .{ .hello = .{
        .protocol_version = protocol.PROTOCOL_VERSION,
        .client_name = opts.client_name,
        .client_version = opts.client_version,
        .grant_chain = opts.grant_chain,
    } };

    switch (transport.*) {
        .uds => |u| {
            var aw: std.Io.Writer.Allocating = .init(gpa);
            defer aw.deinit();
            protocol.writeLengthPrefixedFrame(&aw.writer, gpa, hello) catch |err| switch (err) {
                error.OutOfMemory => return error.OutOfMemory,
                error.FrameTooLarge => return error.FrameTooLarge,
                else => return error.ProtocolError,
            };
            writeAllFd(u.fd, aw.written()) catch return error.HandshakeRejected;
        },
        .quic => |*q| {
            const payload = protocol.encodeFrame(gpa, hello) catch |err| switch (err) {
                error.OutOfMemory => return error.OutOfMemory,
                error.FrameTooLarge => return error.FrameTooLarge,
                else => return error.ProtocolError,
            };
            defer gpa.free(payload);
            var mut_stream = q.stream;
            mut_stream.send(payload) catch return error.HandshakeRejected;
        },
    }

    const dummy_closed: std.atomic.Value(bool) = .init(false);
    const timeout_i32: ?i32 = @intCast(@min(opts.connect_timeout_ms, std.math.maxInt(i32)));
    const ack_opt = recvTransportFrame(gpa, transport, &dummy_closed, timeout_i32) catch |err| switch (err) {
        error.Timeout => return error.Timeout,
        error.OutOfMemory => return error.OutOfMemory,
        error.FrameTooLarge, error.ProtocolError => return error.ProtocolError,
        else => return error.HandshakeRejected,
    };
    var ack = ack_opt orelse return error.HandshakeRejected;
    errdefer ack.deinit();

    ack.frame.checkProtocolVersion() catch return error.UnsupportedProtocolVersion;
    if (ack.frame != .hello_ack) return error.HandshakeRejected;
    _ = io;
    return ack;
}

fn destroyTransport(transport: *Transport) void {
    switch (transport.*) {
        .uds => |u| {
            _ = std.posix.system.close(u.fd);
            _ = std.posix.system.close(u.wake_pipe[0]);
            _ = std.posix.system.close(u.wake_pipe[1]);
        },
        .quic => |*q| {
            q.stream.deinit();
            q.sess.close(0, "disconnect");
            q.sess.deinit();
            if (q.owns_tunnel) {
                q.tun.close();
                q.tun.deinit();
            }
        },
    }
    transport.* = undefined;
}

fn recvTransportFrame(
    gpa: std.mem.Allocator,
    transport: *Transport,
    closed_flag: *const std.atomic.Value(bool),
    timeout_ms: ?i32,
) ClientError!?protocol.ParsedFrame {
    switch (transport.*) {
        .uds => |u| {
            var hdr: [4]u8 = undefined;
            if (!(try readExactFd(u.fd, u.wake_pipe[0], closed_flag, timeout_ms, &hdr))) {
                return null;
            }
            const frame_len = std.mem.readInt(u32, &hdr, .big);
            if (frame_len == 0) return error.ConnectionClosed;
            if (frame_len > protocol.MAX_WIRE_FRAME_BYTES) return error.FrameTooLarge;

            const buf = try gpa.alloc(u8, frame_len);
            defer gpa.free(buf);
            if (!(try readExactFd(u.fd, u.wake_pipe[0], closed_flag, timeout_ms, buf))) {
                return error.ConnectionClosed;
            }
            return protocol.decodeFrame(gpa, buf) catch |err| switch (err) {
                error.OutOfMemory => return error.OutOfMemory,
                error.FrameTooLarge => return error.FrameTooLarge,
                else => return error.ProtocolError,
            };
        },
        .quic => |*q| {
            if (closed_flag.load(.acquire)) return null;
            var mut_stream = q.stream;
            const bytes_opt = mut_stream.recv(gpa) catch |err| switch (err) {
                tunnel.Error.OutOfMemory => return error.OutOfMemory,
                tunnel.Error.Closed, tunnel.Error.SessionError, tunnel.Error.FrameError => return null,
                else => return error.ConnectionClosed,
            };
            const bytes = bytes_opt orelse return null;
            defer gpa.free(bytes);
            if (bytes.len > protocol.MAX_WIRE_FRAME_BYTES) return error.FrameTooLarge;
            return protocol.decodeFrame(gpa, bytes) catch |err| switch (err) {
                error.OutOfMemory => return error.OutOfMemory,
                error.FrameTooLarge => return error.FrameTooLarge,
                else => return error.ProtocolError,
            };
        },
    }
}

fn readExactFd(
    fd: std.posix.fd_t,
    wake_fd: std.posix.fd_t,
    closed_flag: *const std.atomic.Value(bool),
    timeout_ms: ?i32,
    out: []u8,
) ClientError!bool {
    var got: usize = 0;
    while (got < out.len) {
        if (closed_flag.load(.acquire)) return false;

        var pfds = [_]std.posix.pollfd{
            .{ .fd = fd, .events = std.posix.POLL.IN, .revents = 0 },
            .{ .fd = wake_fd, .events = std.posix.POLL.IN, .revents = 0 },
        };
        const rc = std.posix.poll(&pfds, timeout_ms orelse -1) catch return error.IoError;
        if (rc == 0) return error.Timeout;
        if ((pfds[1].revents & std.posix.POLL.IN) != 0) return false;
        if ((pfds[0].revents & (std.posix.POLL.ERR | std.posix.POLL.NVAL)) != 0 and
            (pfds[0].revents & std.posix.POLL.IN) == 0)
        {
            return false;
        }

        const n = std.c.read(fd, out[got..].ptr, out.len - got);
        if (n > 0) {
            got += @intCast(n);
            continue;
        }
        if (n == 0) return if (got == 0) false else error.ConnectionClosed;
        const err = std.posix.errno(n);
        switch (err) {
            .INTR, .AGAIN => continue,
            else => return if (got == 0) false else error.ConnectionClosed,
        }
    }
    return true;
}

fn writeAllFd(fd: std.posix.fd_t, data: []const u8) !void {
    var off: usize = 0;
    while (off < data.len) {
        const n: isize = if (@hasDecl(std.c, "MSG") and @hasDecl(std.c.MSG, "NOSIGNAL"))
            std.c.send(fd, data[off..].ptr, data.len - off, std.c.MSG.NOSIGNAL)
        else
            std.c.write(fd, data[off..].ptr, data.len - off);
        if (n > 0) {
            off += @intCast(n);
            continue;
        }
        const err = std.posix.errno(n);
        if (err == .INTR or err == .AGAIN) continue;
        return error.IoError;
    }
}

fn setCloexec(fd: std.posix.fd_t) void {
    _ = std.c.fcntl(fd, std.c.F.SETFD, @as(c_int, std.c.FD_CLOEXEC));
}

fn setNonblocking(fd: std.posix.fd_t) void {
    const flags = std.c.fcntl(fd, std.c.F.GETFL);
    if (flags >= 0) {
        const nonblock_bit: c_int = @bitCast(std.c.O{ .NONBLOCK = true });
        _ = std.c.fcntl(fd, std.c.F.SETFL, flags | nonblock_bit);
    }
}

fn setNoSigpipe(fd: std.posix.fd_t) void {
    if (@hasDecl(std.c.SO, "NOSIGPIPE")) {
        var one: c_int = 1;
        _ = std.c.setsockopt(fd, std.c.SOL.SOCKET, std.c.SO.NOSIGPIPE, &one, @sizeOf(c_int));
    }
}

fn nowAwakeMs(io: std.Io) u64 {
    const ns = std.Io.Clock.awake.now(io).nanoseconds;
    if (ns <= 0) return 0;
    return @intCast(@divTrunc(ns, std.time.ns_per_ms));
}

// =============================================================================
// End-to-End Multiplexed Client Tests (UDS + E2EE QUIC + Revocation + Teardown)
// =============================================================================

const daemon = @import("../daemon/root.zig");
const vault_proxy = @import("../vault_proxy/root.zig");

test "OctoiiClient UDS E2E: handshake, concurrent RPCs, TerminalHandle + EventStreamHandle, and clean teardown" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();

    try tmp.dir.createDirPath(io, "store");
    try tmp.dir.createDirPath(io, "work");
    try tmp.dir.writeFile(io, .{ .sub_path = "work/hello.txt", .data = "client-fs-read-ok" });
    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);

    const work_abs = try tmp.dir.realPathFileAlloc(io, "work", gpa);
    defer gpa.free(work_abs);
    var work_mount = try sandbox.verifyMountDir(io, gpa, work_abs, .read_write);
    defer work_mount.deinit(gpa);

    const tmp_abs = try tmp.dir.realPathFileAlloc(io, ".", gpa);
    defer gpa.free(tmp_abs);
    var sock_owned: ?[]u8 = null;
    defer if (sock_owned) |p| gpa.free(p);

    const cand = try std.fmt.allocPrint(gpa, "{s}/c.sock", .{tmp_abs});
    const sock_path: []const u8 = if (cand.len <= daemon.uds.MAX_SUN_PATH_BYTES) blk: {
        sock_owned = cand;
        break :blk cand;
    } else blk: {
        gpa.free(cand);
        var rand_b: [8]u8 = undefined;
        io.random(&rand_b);
        const fallback = try std.fmt.allocPrint(gpa, "/tmp/octoii-cl-{s}.sock", .{std.fmt.bytesToHex(rand_b, .lower)});
        sock_owned = fallback;
        break :blk fallback;
    };

    const owner_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core.NodeId.fromPublicKey(owner_kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);

    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: daemon.MockPressureProbe = .{};

    var srv = try daemon.Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "client-uds-node",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .uds_path = sock_path,
        .guard_interval_ms = 0,
    });
    defer srv.deinit();

    var client = try OctoiiClient.connectUnix(io, gpa, sock_path, .{});
    defer client.deinit();

    try std.testing.expectEqual(core.Caps.ALL, client.effective_caps);
    try std.testing.expectEqualStrings("client-uds-node", client.node_name);
    _ = try client.ping(2_000);

    var info = try client.nodeInfo();
    defer info.deinit();
    try std.testing.expect(info.value.node_id.eql(node_id));

    var scope = try core.FsScope.init(gpa, work_abs, (&work_mount)[0..1]);
    defer scope.deinit(gpa);

    var sess = try client.sessionCreate(.{ .title = "client-e2e", .fs_scope = scope }, "cl-sess-1");
    defer sess.deinit();
    const sid = sess.value.id;

    // fsRead + artifactPut/Get + queueSend
    var fs_res = try client.fsRead(.{ .session_id = sid, .path = "hello.txt", .offset = 0, .max_bytes = 64 });
    defer fs_res.deinit();
    try std.testing.expectEqualStrings("client-fs-read-ok", fs_res.value.data.data);

    var art = try client.artifactPut(sid, "text/plain", "note.txt", "artifact-payload", "cl-art-1");
    defer art.deinit();
    var art_blob = try client.artifactGet(sid, art.value.hash_hex);
    defer art_blob.deinit();
    try std.testing.expectEqualStrings("artifact-payload", art_blob.value.bytes);

    var ev_handle = try client.eventsWatch(0, sid);
    defer ev_handle.deinit();

    const proc_inst = try client.procSpawn(.{
        .session_id = sid,
        .io = .pty,
        .program = "/bin/sh",
        .args = &.{ "-c", "read v; printf '\\033]7900;t=badge:k=ok:v=b2s\\007CL:%s\\n' \"$v\"; exit 0" },
        .fs_scope = scope,
    }, "cl-spawn-1");

    var term = try client.terminalAttach(proc_inst, .controller, .{ .cols = 80, .rows = 24 });
    defer term.deinit();

    const claimed = try term.claimSize(.take, .{ .cols = 100, .rows = 28 });
    try std.testing.expectEqual(@as(u16, 100), claimed.size.cols);

    // Concurrent RPC call while attached & watching
    var plist = try client.procList(sid, true);
    defer plist.deinit();
    try std.testing.expectEqual(@as(usize, 1), plist.value.len);

    try term.sendBytes("hello_sdk\n", null);

    var out_buf: std.ArrayList(u8) = .empty;
    defer out_buf.deinit(gpa);
    var saw_osc = false;
    var saw_exit = false;
    var saw_size_owner = false;

    var guard_iters: usize = 0;
    while (guard_iters < 64 and (!saw_osc or !saw_exit or !saw_size_owner or std.mem.indexOf(u8, out_buf.items, "CL:hello_sdk") == null)) : (guard_iters += 1) {
        var tev = (try term.nextEvent(2_000)) orelse break;
        defer tev.deinit();
        switch (tev.kind) {
            .output => |o| try out_buf.appendSlice(gpa, o.bytes),
            .osc => |o| if (std.mem.eql(u8, o.kind, "osc7900")) {
                saw_osc = true;
            },
            .size_owner => saw_size_owner = true,
            .exited => |ex| {
                try std.testing.expectEqual(@as(?i32, 0), ex.code);
                saw_exit = true;
            },
        }
    }
    try std.testing.expect(std.mem.indexOf(u8, out_buf.items, "CL:hello_sdk") != null);
    try std.testing.expect(saw_osc);
    try std.testing.expect(saw_size_owner);
    try std.testing.expect(saw_exit);

    var saw_k_start = false;
    var saw_k_exit = false;
    var ev_iters: usize = 0;
    while (ev_iters < 32 and (!saw_k_start or !saw_k_exit)) : (ev_iters += 1) {
        var kev = (try ev_handle.nextEvent(2_000)) orelse break;
        defer kev.deinit();
        switch (kev.event.kind) {
            .proc_started => saw_k_start = true,
            .proc_exited => saw_k_exit = true,
            else => {},
        }
    }
    try std.testing.expect(saw_k_start);
    try std.testing.expect(saw_k_exit);

    try term.detach();
    try ev_handle.unwatch();
}

test "OctoiiClient QUIC E2E: SignedGrant auth, nodeInfo, and deadlock-free wakeup on grant.revoke" {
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
    var mock_probe: daemon.MockPressureProbe = .{};

    var srv = try daemon.Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "client-quic-node",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .enable_quic = true,
        .enable_ice = false,
        .guard_interval_ms = 0,
    });
    defer srv.deinit();

    const server_addr = (try srv.quicAddrJson(gpa)).?;
    defer gpa.free(server_addr);

    var client_tun = try tunnel.Tunnel.bind(.{ .enable_ice = false });
    defer client_tun.deinit();
    const client_peer = try client_tun.peerId();
    const client_actor = core.ActorId.fromBytes(client_peer);
    const grant_id = core.GrantId.fromBytes(@splat(0x7a));

    var signed_g = try core.SignedGrant.sign(gpa, .{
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
    defer signed_g.deinit(gpa);

    var client = try OctoiiClient.connectQuic(io, gpa, server_addr, .{
        .client_name = "quic-sdk",
        .tunnel_ptr = &client_tun,
        .grant_chain = (&signed_g)[0..1],
        .default_rpc_timeout_ms = 2_000,
    });
    defer client.deinit();

    try std.testing.expectEqual(core.Caps.READ, client.effective_caps);
    var info = try client.nodeInfo();
    defer info.deinit();
    try std.testing.expectEqualStrings("client-quic-node", info.value.name);

    var ev_handle = try client.eventsWatch(0, null);
    defer ev_handle.deinit();

    // Owner revokes the grant locally -> live QUIC session must be kicked and wake up immediately!
    var rev = try srv.kernel().handleRpc(.{ .local_owner = owner_actor }, null, .{ .grant_revoke = .{
        .target = .{ .grant_id = grant_id },
        .reason = "sdk-revoke-test",
    } });
    defer rev.deinit();
    try std.testing.expect(rev.result == .ok);

    // Event stream and subsequent RPCs must unwind cleanly without deadlock!
    while (ev_handle.nextEvent(2_000) catch null) |ev_val| {
        var ev = ev_val;
        ev.deinit();
    }
    try std.testing.expect(client.isClosed());
    try std.testing.expectError(error.ConnectionClosed, client.nodeInfo());
}

test "OctoiiClient lastKernelError and reverse-order teardown (client.deinit before handles)" {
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

    var rand_b: [8]u8 = undefined;
    io.random(&rand_b);
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-rev-{s}.sock", .{std.fmt.bytesToHex(rand_b, .lower)});
    defer gpa.free(sock_path);

    const owner_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core.NodeId.fromPublicKey(owner_kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);

    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: daemon.MockPressureProbe = .{};

    var srv = try daemon.Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "rev-teardown-node",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .uds_path = sock_path,
        .guard_interval_ms = 0,
    });
    defer srv.deinit();

    var cl = try OctoiiClient.connectUnix(io, gpa, sock_path, .{});

    // Verify lastKernelError() records kernel errors cleanly and frees without leaks.
    const missing_sid = core.SessionId.fromBytes(@splat(0xde));
    try std.testing.expectError(error.Enoent, cl.sessionGet(missing_sid));
    const kerr = (try cl.lastKernelError(gpa)).?;
    defer gpa.free(kerr.message);
    try std.testing.expectEqual(core.KernelErrorCode.enoent, kerr.code);
    try std.testing.expect(kerr.message.len > 0);

    var scope = try core.FsScope.init(gpa, work_abs, (&work_mount)[0..1]);
    defer scope.deinit(gpa);

    var sess = try cl.sessionCreate(.{ .title = "rev-sess", .fs_scope = scope }, null);
    defer sess.deinit();
    const sid = sess.value.id;

    var ev_handle = try cl.eventsWatch(0, sid);
    defer ev_handle.deinit();

    const inst = try cl.procSpawn(.{
        .session_id = sid,
        .io = .pty,
        .program = "/bin/sh",
        .args = &.{ "-c", "sleep 5" },
        .fs_scope = scope,
    }, null);

    var term = try cl.terminalAttach(inst, .observer, null);
    defer term.deinit();

    // Reverse teardown: destroy client BEFORE handles are deinited by `defer`!
    cl.deinit();

    // Handles must drain any buffered events cleanly and then observe closed channel (`null`) with zero UAF/leaks.
    while (try term.nextEvent(1_000)) |ev_const| {
        var ev = ev_const;
        ev.deinit();
    }
    while (try ev_handle.nextEvent(1_000)) |ev_const| {
        var ev = ev_const;
        ev.deinit();
    }
    try std.testing.expectEqual(@as(?TerminalEvent, null), try term.nextEvent(1_000));
    try std.testing.expectEqual(@as(?OwnedKernelEvent, null), try ev_handle.nextEvent(1_000));
}
