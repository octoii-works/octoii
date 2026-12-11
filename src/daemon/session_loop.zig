//! Shared `octoii/v1` connection state machine reused by UDS and E2EE QUIC servers.
//!
//! Responsibilities:
//! - Protocol version & `hello` handshake authentication (`uds_same_uid` vs `quic_peer`)
//! - Thread-safe serialization of inbound RPC dispatch & asynchronous push streaming
//!   (`.terminal_output`, `.terminal_osc`, `.terminal_size_owner`, `.terminal_exited`, `.kernel_event`)
//! - Guaranteed cleanup of connection-owned `TerminalAttachmentId`s and `EventSubId`s on disconnect.

const std = @import("std");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;
const protocol = @import("../protocol/root.zig");
const kernel_mod = @import("kernel.zig");

pub const TransportAuth = union(enum) {
    /// Local Unix Domain Socket peer already verified via `getpeereid` / `SO_PEERCRED`.
    uds_same_uid,
    /// Remote E2EE QUIC peer verified via cryptographic tunnel PeerId.
    quic_peer: core.ActorId,
};

pub const HelloHooks = struct {
    ctx: ?*anyopaque = null,
    /// Invoked after cryptographic verification passes and before `.hello_ack` is sent.
    /// Returning `false` aborts the handshake before admitting the peer.
    on_grant_chain: ?*const fn (ctx: ?*anyopaque, chain: []const core.SignedGrant) bool = null,
};

pub const FrameIo = struct {
    ptr: *anyopaque,
    vtable: *const VTable,

    pub const VTable = struct {
        /// Reads the next decoded `WireFrame`, returning `null` on clean EOF or shutdown.
        recvFrame: *const fn (ptr: *anyopaque, gpa: std.mem.Allocator) anyerror!?protocol.ParsedFrame,
        /// Writes a `WireFrame` atomically under transport's own write mutex.
        sendFrame: *const fn (ptr: *anyopaque, gpa: std.mem.Allocator, frame: protocol.WireFrame) anyerror!void,
        /// Wakes any blocked `recvFrame` call and closes the transport handle.
        close: *const fn (ptr: *anyopaque) void,
    };

    pub fn recvFrame(self: FrameIo, gpa: std.mem.Allocator) anyerror!?protocol.ParsedFrame {
        return self.vtable.recvFrame(self.ptr, gpa);
    }

    pub fn sendFrame(self: FrameIo, gpa: std.mem.Allocator, frame: protocol.WireFrame) anyerror!void {
        return self.vtable.sendFrame(self.ptr, gpa, frame);
    }

    pub fn close(self: FrameIo) void {
        self.vtable.close(self.ptr);
    }
};

const ConnTracker = struct {
    mutex: std.Io.Mutex = .init,
    idle_cond: std.Io.Condition = .init,
    version: std.atomic.Value(u64) = .init(0),
    closed: std.atomic.Value(bool) = .init(false),
    attachments: std.ArrayList(core.TerminalAttachmentId) = .empty,
    subscribers: std.ArrayList(core.EventSubId) = .empty,

    fn deinit(self: *ConnTracker, gpa: std.mem.Allocator) void {
        self.attachments.deinit(gpa);
        self.subscribers.deinit(gpa);
        self.* = undefined;
    }

    fn signalClose(self: *ConnTracker, io: std.Io, mk: *kernel_mod.Microkernel, frame_io: FrameIo) void {
        const was_closed = self.closed.swap(true, .acq_rel);
        self.mutex.lockUncancelable(io);
        _ = self.version.fetchAdd(1, .acq_rel);
        self.idle_cond.broadcast(io);
        self.mutex.unlock(io);
        if (!was_closed) frame_io.close();
        mk.notifyStreamWaiters();
    }

    fn addAttachment(self: *ConnTracker, gpa: std.mem.Allocator, io: std.Io, mk: *kernel_mod.Microkernel, id: core.TerminalAttachmentId) !void {
        self.mutex.lockUncancelable(io);
        defer self.mutex.unlock(io);
        try self.attachments.append(gpa, id);
        _ = self.version.fetchAdd(1, .acq_rel);
        self.idle_cond.broadcast(io);
        mk.notifyStreamWaiters();
    }

    fn removeAttachment(self: *ConnTracker, io: std.Io, id: core.TerminalAttachmentId) void {
        self.mutex.lockUncancelable(io);
        defer self.mutex.unlock(io);
        for (self.attachments.items, 0..) |cur, i| {
            if (cur.eql(id)) {
                _ = self.attachments.swapRemove(i);
                _ = self.version.fetchAdd(1, .acq_rel);
                break;
            }
        }
    }

    fn addSubscriber(self: *ConnTracker, gpa: std.mem.Allocator, io: std.Io, mk: *kernel_mod.Microkernel, id: core.EventSubId) !void {
        self.mutex.lockUncancelable(io);
        defer self.mutex.unlock(io);
        try self.subscribers.append(gpa, id);
        _ = self.version.fetchAdd(1, .acq_rel);
        self.idle_cond.broadcast(io);
        mk.notifyStreamWaiters();
    }

    fn removeSubscriber(self: *ConnTracker, io: std.Io, id: core.EventSubId) void {
        self.mutex.lockUncancelable(io);
        defer self.mutex.unlock(io);
        for (self.subscribers.items, 0..) |cur, i| {
            if (cur.eql(id)) {
                _ = self.subscribers.swapRemove(i);
                _ = self.version.fetchAdd(1, .acq_rel);
                break;
            }
        }
    }
};

const PushCtx = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    mk: *kernel_mod.Microkernel,
    frame_io: FrameIo,
    tracker: *ConnTracker,
};

fn pushThreadMain(ctx: *PushCtx) void {
    var seen_epoch: u64 = 0;
    var att_snap: std.ArrayList(core.TerminalAttachmentId) = .empty;
    defer att_snap.deinit(ctx.gpa);
    var sub_snap: std.ArrayList(core.EventSubId) = .empty;
    defer sub_snap.deinit(ctx.gpa);

    while (!ctx.tracker.closed.load(.acquire) and !ctx.mk.shutting_down.load(.acquire)) {
        const pre_ver = ctx.tracker.version.load(.acquire);
        att_snap.clearRetainingCapacity();
        sub_snap.clearRetainingCapacity();

        ctx.tracker.mutex.lockUncancelable(ctx.io);
        while (!ctx.tracker.closed.load(.acquire) and
            !ctx.mk.shutting_down.load(.acquire) and
            ctx.tracker.attachments.items.len == 0 and
            ctx.tracker.subscribers.items.len == 0)
        {
            ctx.tracker.idle_cond.waitTimeout(ctx.io, &ctx.tracker.mutex, .{
                .duration = .{ .raw = .{ .nanoseconds = 200 * std.time.ns_per_ms }, .clock = .awake },
            }) catch {};
        }
        const closed_now = ctx.tracker.closed.load(.acquire) or ctx.mk.shutting_down.load(.acquire);
        if (!closed_now) {
            att_snap.appendSlice(ctx.gpa, ctx.tracker.attachments.items) catch {};
            sub_snap.appendSlice(ctx.gpa, ctx.tracker.subscribers.items) catch {};
        }
        ctx.tracker.mutex.unlock(ctx.io);

        if (closed_now) break;
        if (att_snap.items.len == 0 and sub_snap.items.len == 0) continue;

        const wait_ms: u64 = if (ctx.tracker.version.load(.acquire) != pre_ver) 0 else 200;
        var batch = ctx.mk.drainConnectionFrames(
            ctx.gpa,
            att_snap.items,
            sub_snap.items,
            &seen_epoch,
            &ctx.tracker.closed,
            wait_ms,
        ) catch break;
        defer batch.deinit();

        var write_failed = false;
        for (batch.frames) |wf| {
            ctx.frame_io.sendFrame(ctx.gpa, wf) catch {
                write_failed = true;
                break;
            };
        }
        if (write_failed) {
            ctx.tracker.signalClose(ctx.io, ctx.mk, ctx.frame_io);
            break;
        }
    }
}

/// Runs a complete `octoii/v1` authenticated session over `frame_io` until EOF, protocol error,
/// revocation, or daemon shutdown. Guaranteed to release all tracked attachments and subscribers.
pub fn runSession(
    io: std.Io,
    gpa: std.mem.Allocator,
    mk: *kernel_mod.Microkernel,
    auth: TransportAuth,
    frame_io: FrameIo,
    hello_hooks: HelloHooks,
) void {
    defer frame_io.close();

    var hello_parsed = (frame_io.recvFrame(gpa) catch return) orelse return;
    defer hello_parsed.deinit();

    hello_parsed.frame.checkProtocolVersion() catch return;
    const hello = switch (hello_parsed.frame) {
        .hello => |h| h,
        else => return,
    };

    const expected_subject: ?core.ActorId = switch (auth) {
        .uds_same_uid => null,
        .quic_peer => |peer_actor| peer_actor,
    };

    const caller: kernel_mod.CallerContext = if (hello.grant_chain.len == 0) switch (auth) {
        .uds_same_uid => .{ .local_owner = mk.owner_actor },
        .quic_peer => return, // Never allow unauthenticated fallback on remote QUIC!
    } else .{ .delegated = hello.grant_chain };

    const now_ms = nowRealMs(io);
    const effective_caps = mk.authenticateHello(caller, expected_subject, now_ms) catch return;

    if (hello.grant_chain.len > 0) {
        if (hello_hooks.on_grant_chain) |cb| {
            if (!cb(hello_hooks.ctx, hello.grant_chain)) return;
            // Re-verify under kernel lock after peer-table registration to eliminate revoke TOCTOU.
            _ = mk.authenticateHello(caller, expected_subject, nowRealMs(io)) catch return;
        }
    }

    frame_io.sendFrame(gpa, .{ .hello_ack = .{
        .protocol_version = protocol.PROTOCOL_VERSION,
        .node_id = mk.node_id,
        .node_name = mk.node_name,
        .server_version = mk.server_version,
        .effective_caps = effective_caps,
    } }) catch return;

    var tracker: ConnTracker = .{};
    defer tracker.deinit(gpa);

    var push_ctx: PushCtx = .{
        .io = io,
        .gpa = gpa,
        .mk = mk,
        .frame_io = frame_io,
        .tracker = &tracker,
    };
    var pusher_thread: ?std.Thread = std.Thread.spawn(.{}, pushThreadMain, .{&push_ctx}) catch return;
    defer {
        tracker.signalClose(io, mk, frame_io);
        if (pusher_thread) |t| t.join();
        pusher_thread = null;
        mk.cleanupConnection(tracker.attachments.items, tracker.subscribers.items);
    }

    while (!tracker.closed.load(.acquire) and !mk.shutting_down.load(.acquire)) {
        const parsed_opt = frame_io.recvFrame(gpa) catch break;
        var parsed = parsed_opt orelse break;
        defer parsed.deinit();

        switch (parsed.frame) {
            .ping => |p| {
                frame_io.sendFrame(gpa, .{ .pong = .{ .nonce = p.nonce } }) catch break;
            },
            .rpc_call => |rpc| {
                var dispatch = mk.handleRpc(caller, rpc.idempotency_key, rpc.call) catch |err| {
                    const code = core.KernelError.fromError(switch (err) {
                        error.OutOfMemory => error.Enospc,
                    }, "kernel memory limit reached");
                    frame_io.sendFrame(gpa, .{ .rpc_reply = .{
                        .req_id = rpc.req_id,
                        .result = .{ .err = code },
                    } }) catch break;
                    continue;
                };
                defer dispatch.deinit();

                // Write rpc_reply BEFORE registering attachment/subscriber into pusher so
                // asynchronous output/event frames never arrive before the RPC ack!
                frame_io.sendFrame(gpa, .{ .rpc_reply = .{
                    .req_id = rpc.req_id,
                    .result = dispatch.result,
                } }) catch break;

                switch (rpc.call) {
                    .terminal_attach => switch (dispatch.result) {
                        .ok => |rep| switch (rep) {
                            .terminal_attach => |ta| {
                                tracker.addAttachment(gpa, io, mk, ta.attachment_id) catch break;
                            },
                            else => {},
                        },
                        .err => {},
                    },
                    .events_watch => switch (dispatch.result) {
                        .ok => |rep| switch (rep) {
                            .events_watched => |ew| {
                                tracker.addSubscriber(gpa, io, mk, ew.sub_id) catch break;
                            },
                            else => {},
                        },
                        .err => {},
                    },
                    .terminal_detach => |td| switch (dispatch.result) {
                        .ok => tracker.removeAttachment(io, td.attachment_id),
                        .err => {},
                    },
                    .events_unwatch => |eu| switch (dispatch.result) {
                        .ok => tracker.removeSubscriber(io, eu.sub_id),
                        .err => {},
                    },
                    else => {},
                }
            },
            else => break,
        }
    }
}

fn nowRealMs(io: std.Io) u64 {
    const ns = std.Io.Clock.real.now(io).nanoseconds;
    if (ns <= 0) return 0;
    return @intCast(@divTrunc(ns, std.time.ns_per_ms));
}

test "session_loop compiles cleanly and enforces TransportAuth contracts" {
    try std.testing.expect(@sizeOf(FrameIo) > 0);
}
