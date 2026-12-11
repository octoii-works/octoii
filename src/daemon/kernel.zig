//! RFC-0002: Ring 0 Microkernel core state machine (`Microkernel`).
//!
//! Coordinates capability/grant authorization (`Caps` + `GrantScope`), persistent `LocalStore`
//! state recovery, `Session` CAS lifecycle, sandboxed `PtyProc` / `PipeProc` runtime,
//! `SizeOwnerQueue` arbitration, `AskRecord` / `QueueItem` / `Artifact` quotas,
//! bounded idempotency replay, monotonic `KernelEvent` bus, `grant_revoke` hooks,
//! and `vault.proxy_request` execution.

const std = @import("std");
const builtin = @import("builtin");
const cbor = @import("../cbor/cbor.zig");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;
const osc = @import("../osc/root.zig");
const stream = @import("../stream/root.zig");
const protocol = @import("../protocol/root.zig");
const storage = @import("../storage/root.zig");
const sandbox = @import("../sandbox/root.zig");
const vault_proxy = @import("../vault_proxy/root.zig");
const pty_mod = @import("pty.zig");
const pipe_mod = @import("pipe.zig");
const pressure = @import("pressure.zig");

pub const MAX_IDEMPOTENCY_ENTRIES: usize = 1024;
pub const MAX_SUBSCRIBER_EVENTS: usize = 1024;
pub const MAX_ATTACH_OUTPUT_FRAMES: usize = 256;

pub const CallerContext = union(enum) {
    local_owner: core.ActorId,
    delegated: []const core.SignedGrant,
};

pub const RevokeHook = struct {
    ctx: ?*anyopaque = null,
    on_revoke: ?*const fn (ctx: ?*anyopaque, target: protocol.RevokeTarget) void = null,
};

pub const MicrokernelConfig = struct {
    node_id: core.NodeId,
    owner_actor: core.ActorId,
    node_name: []const u8,
    server_version: []const u8 = "0.1.0",
    root_dir: std.Io.Dir,
    vault_store: *const vault_proxy.VaultStore,
    transport: vault_proxy.Transport,
    pressure_probe: pressure.PressureProbe,
    host_env: []const sandbox.EnvPair = &.{},
    revoke_hook: RevokeHook = .{},
};

pub const DispatchResult = struct {
    arena: std.heap.ArenaAllocator,
    result: protocol.RpcResult,

    pub fn deinit(self: *DispatchResult) void {
        self.arena.deinit();
        self.* = undefined;
    }
};

pub const AttachmentOutputFrame = struct {
    seq: u64,
    encoding: stream.WireEncoding,
    payload: []u8,

    pub fn deinit(self: *AttachmentOutputFrame, gpa: std.mem.Allocator) void {
        gpa.free(self.payload);
        self.* = undefined;
    }
};

pub const AttachmentOscEvent = struct {
    seq: u64,
    kind: []u8,
    payload_json: []u8,

    pub fn deinit(self: *AttachmentOscEvent, gpa: std.mem.Allocator) void {
        gpa.free(self.kind);
        gpa.free(self.payload_json);
        self.* = undefined;
    }
};

pub const AttachmentExitEvent = struct {
    instance: core.ProcInstance,
    code: ?i32,
    reason: core.ExitReason,
};

pub const PushBatch = struct {
    arena: std.heap.ArenaAllocator,
    frames: []protocol.WireFrame,

    pub fn deinit(self: *PushBatch) void {
        self.arena.deinit();
        self.* = undefined;
    }
};

pub const Microkernel = struct {
    const ProcBackend = union(enum) {
        pty: *pty_mod.PtyProc,
        pipe: *pipe_mod.PipeProc,
    };

    const ProcEntry = struct {
        kernel: *Microkernel,
        refcount: std.atomic.Value(usize) = .init(1),
        instance: core.ProcInstance,
        session_id: core.SessionId,
        io_kind: core.ProcIo,
        program: []u8,
        created_ms: u64,
        spawned_by: ?core.ProcId,
        parent_exit_policy: core.ParentExitPolicy,
        backend: ProcBackend,
        size_owner: core.SizeOwnerQueue,
        exited: bool = false,
        stopping: bool = false,
        exited_ms: ?u64 = null,
        exit_code: ?i32 = null,
        exit_reason: ?core.ExitReason = null,
        activity: core.ProcActivity = .idle,
        activity_summary: ?[]u8 = null,
        focused: bool = false,
        paused: bool = false,

        fn retain(self: *ProcEntry) void {
            _ = self.refcount.fetchAdd(1, .monotonic);
        }

        fn release(self: *ProcEntry, gpa: std.mem.Allocator) void {
            if (self.refcount.fetchSub(1, .acq_rel) == 1) {
                switch (self.backend) {
                    .pty => |p| p.deinit(),
                    .pipe => |p| p.deinit(),
                }
                self.size_owner.deinit(gpa);
                if (self.activity_summary) |s| gpa.free(s);
                gpa.free(self.program);
                gpa.destroy(self);
            }
        }
    };

    const AttachmentEntry = struct {
        id: core.TerminalAttachmentId,
        proc_instance: core.ProcInstance,
        session_id: core.SessionId,
        writable: bool,
        outputs: std.ArrayList(AttachmentOutputFrame) = .empty,
        osc_events: std.ArrayList(AttachmentOscEvent) = .empty,
        osc_seq: u64 = 0,
        size_owners: std.ArrayList(core.SizeOwnerSnapshot) = .empty,
        exit_events: std.ArrayList(AttachmentExitEvent) = .empty,

        fn deinit(self: *AttachmentEntry, gpa: std.mem.Allocator) void {
            for (self.outputs.items) |*o| o.deinit(gpa);
            self.outputs.deinit(gpa);
            for (self.osc_events.items) |*e| e.deinit(gpa);
            self.osc_events.deinit(gpa);
            self.size_owners.deinit(gpa);
            self.exit_events.deinit(gpa);
        }
    };

    const QueueEntry = struct {
        item: core.QueueItem,
        text_buf: []u8,

        fn deinit(self: *QueueEntry, gpa: std.mem.Allocator) void {
            gpa.free(self.text_buf);
        }
    };

    const AskEntry = struct {
        record: core.AskRecord,
        summary_buf: []u8,
        choice_bufs: [][]u8,
        approver_buf: []core.ActorId,

        fn deinit(self: *AskEntry, gpa: std.mem.Allocator) void {
            self.record.deinit(gpa);
            gpa.free(self.summary_buf);
            for (self.choice_bufs) |c| gpa.free(c);
            if (self.choice_bufs.len > 0) gpa.free(self.choice_bufs);
            if (self.approver_buf.len > 0) gpa.free(self.approver_buf);
        }
    };

    const ArtifactKey = struct {
        session_id: core.SessionId,
        hash: [64]u8,
    };

    const StoredArtifactEntry = struct {
        session_id: core.SessionId,
        hash: [64]u8,
        mime: []u8,
        name: ?[]u8,
        size_bytes: u64,
        created_ms: u64,

        fn deinit(self: *StoredArtifactEntry, gpa: std.mem.Allocator) void {
            gpa.free(self.mime);
            if (self.name) |n| gpa.free(n);
        }
    };

    const SubscriberEntry = struct {
        id: core.EventSubId,
        session_id: ?core.SessionId,
        allowed_sessions: ?[]core.SessionId = null,
        after_seq: u64,
        pending_cbor: std.ArrayList([]u8) = .empty,

        fn deinit(self: *SubscriberEntry, gpa: std.mem.Allocator) void {
            if (self.allowed_sessions) |allowed| gpa.free(allowed);
            for (self.pending_cbor.items) |b| gpa.free(b);
            self.pending_cbor.deinit(gpa);
        }

        fn permitsSession(self: *const SubscriberEntry, sid: ?core.SessionId) bool {
            if (self.session_id) |filter_sid| {
                if (sid == null or !sid.?.eql(filter_sid)) return false;
            }
            if (self.allowed_sessions) |allowed| {
                if (sid == null or !containsSessionId(allowed, sid.?)) return false;
            }
            return true;
        }
    };

    const RevocationRecord = struct {
        target: protocol.RevokeTarget,
        revoked_ms: u64,
        reason: ?[]u8,

        fn deinit(self: *RevocationRecord, gpa: std.mem.Allocator) void {
            if (self.reason) |r| gpa.free(r);
        }
    };

    const IdempotencyKey = struct {
        actor: core.ActorId,
        call_tag: []u8,
        key: []u8,
    };

    const IdempotencyEntry = struct {
        req_digest: [32]u8,
        result_cbor: []u8,
    };

    const IdempotencyKeyContext = struct {
        pub fn hash(_: @This(), k: IdempotencyKey) u64 {
            var h = std.hash.Wyhash.init(0);
            h.update(&k.actor.bytes);
            h.update(k.call_tag);
            h.update(&.{0});
            h.update(k.key);
            return h.final();
        }
        pub fn eql(_: @This(), a: IdempotencyKey, b: IdempotencyKey) bool {
            return a.actor.eql(b.actor) and std.mem.eql(u8, a.call_tag, b.call_tag) and std.mem.eql(u8, a.key, b.key);
        }
    };

    gpa: std.mem.Allocator,
    io: std.Io,
    mutex: std.Io.Mutex = .init,

    node_id: core.NodeId,
    owner_actor: core.ActorId,
    node_name: []u8,
    server_version: []u8,
    started_ms: u64,

    local_store: storage.LocalStore,
    revocations: core.RevocationTable = .empty,
    revocation_log: std.ArrayList(RevocationRecord) = .empty,
    wait_graph: core.WaitGraph = .empty,

    vault_store: *const vault_proxy.VaultStore,
    vault: vault_proxy.VaultProxy,
    pressure_probe: pressure.PressureProbe,
    host_env: []sandbox.EnvPair,
    revoke_hook: RevokeHook = .{},

    sessions: std.AutoHashMapUnmanaged(core.SessionId, core.Session) = .empty,
    procs: std.AutoHashMapUnmanaged(core.ProcId, *ProcEntry) = .empty,
    attachments: std.AutoHashMapUnmanaged(core.TerminalAttachmentId, *AttachmentEntry) = .empty,
    queues: std.AutoHashMapUnmanaged(core.SessionId, std.ArrayList(QueueEntry)) = .empty,
    asks: std.AutoHashMapUnmanaged(core.AskId, AskEntry) = .empty,
    artifacts: std.AutoHashMapUnmanaged(ArtifactKey, StoredArtifactEntry) = .empty,
    artifact_quota: std.AutoHashMapUnmanaged(core.SessionId, u64) = .empty,
    subscribers: std.AutoHashMapUnmanaged(core.EventSubId, *SubscriberEntry) = .empty,

    idempotency: std.HashMapUnmanaged(IdempotencyKey, IdempotencyEntry, IdempotencyKeyContext, 80) = .empty,
    idempotency_fifo: std.ArrayList(IdempotencyKey) = .empty,

    next_event_seq: u64 = 0,
    next_instance_gen: u64 = 1,
    tunnel_path: protocol.TunnelPathKind = .direct,
    tunnel_rtt_ms: ?u32 = null,
    sync_peers: std.ArrayList(protocol.PeerSyncState) = .empty,

    stream_cond: std.Io.Condition = .init,
    stream_epoch: u64 = 0,
    shutting_down: std.atomic.Value(bool) = .init(false),
    last_pressure: [3]core.PressureLevel = .{ .normal, .normal, .normal },
    non_critical_writes_paused: bool = false,

    pub fn init(io: std.Io, gpa: std.mem.Allocator, cfg: MicrokernelConfig) !*Microkernel {
        const self = try gpa.create(Microkernel);
        errdefer gpa.destroy(self);

        var local_store = try storage.LocalStore.init(io, gpa, cfg.root_dir);
        var revocations = try local_store.loadRevocations(io);
        errdefer revocations.deinit(gpa);

        const node_name_dup = try gpa.dupe(u8, cfg.node_name);
        errdefer gpa.free(node_name_dup);
        const ver_dup = try gpa.dupe(u8, cfg.server_version);
        errdefer gpa.free(ver_dup);

        const host_env_dup = try gpa.alloc(sandbox.EnvPair, cfg.host_env.len);
        var env_n: usize = 0;
        errdefer {
            for (host_env_dup[0..env_n]) |e| {
                gpa.free(e.key);
                gpa.free(e.value);
            }
            gpa.free(host_env_dup);
        }
        for (cfg.host_env, 0..) |e, i| {
            host_env_dup[i] = .{
                .key = try gpa.dupe(u8, e.key),
                .value = try gpa.dupe(u8, e.value),
            };
            env_n += 1;
        }

        self.* = .{
            .gpa = gpa,
            .io = io,
            .node_id = cfg.node_id,
            .owner_actor = cfg.owner_actor,
            .node_name = node_name_dup,
            .server_version = ver_dup,
            .started_ms = nowRealMs(io),
            .local_store = local_store,
            .revocations = revocations,
            .vault_store = cfg.vault_store,
            .vault = vault_proxy.VaultProxy.init(cfg.vault_store, cfg.transport),
            .pressure_probe = cfg.pressure_probe,
            .host_env = host_env_dup,
            .revoke_hook = cfg.revoke_hook,
            .next_event_seq = local_store.last_event_seq,
        };
        errdefer self.deinit();

        // Restore persisted Sessions from LocalStore on startup
        var loaded_sessions = try self.local_store.loadAllSessions(io);
        defer loaded_sessions.deinit();
        for (loaded_sessions.items) |s| {
            var cloned = try s.clone(gpa);
            errdefer cloned.deinit(gpa);
            if (self.sessions.fetchRemove(cloned.id)) |old| {
                var old_s = old.value;
                old_s.deinit(gpa);
            }
            try self.sessions.put(gpa, cloned.id, cloned);
        }

        // Restore persisted Artifacts and per-session quota accounting on startup
        var loaded_artifacts = try self.local_store.loadAllArtifacts(io);
        defer loaded_artifacts.deinit();
        for (loaded_artifacts.items) |meta| {
            const hash_arr: [64]u8 = meta.hash_hex[0..64].*;
            const akey: ArtifactKey = .{ .session_id = meta.session_id, .hash = hash_arr };
            if (self.artifacts.contains(akey)) continue;

            const mime_dup = try gpa.dupe(u8, meta.mime);
            errdefer gpa.free(mime_dup);
            const name_dup = if (meta.name) |n| try gpa.dupe(u8, n) else null;
            errdefer if (name_dup) |n| gpa.free(n);

            try self.artifacts.put(gpa, akey, .{
                .session_id = meta.session_id,
                .hash = hash_arr,
                .mime = mime_dup,
                .name = name_dup,
                .size_bytes = meta.size_bytes,
                .created_ms = meta.created_ms,
            });
            const cur_used = self.artifact_quota.get(meta.session_id) orelse 0;
            try self.artifact_quota.put(gpa, meta.session_id, cur_used +| meta.size_bytes);
        }

        // Seed revocation log from restored RevocationTable
        var rgit = self.revocations.revoked_grants.keyIterator();
        while (rgit.next()) |gid| {
            try self.revocation_log.append(gpa, .{
                .target = .{ .grant_id = gid.* },
                .revoked_ms = self.started_ms,
                .reason = null,
            });
        }
        var rait = self.revocations.revoked_actors.keyIterator();
        while (rait.next()) |aid| {
            try self.revocation_log.append(gpa, .{
                .target = .{ .actor_id = aid.* },
                .revoked_ms = self.started_ms,
                .reason = null,
            });
        }

        return self;
    }

    pub fn deinit(self: *Microkernel) void {
        const gpa = self.gpa;
        self.shutting_down.store(true, .release);
        self.notifyStreamWaiters();

        // First stop & join all live proc threads (prevents any async callback after teardown)
        var proc_it = self.procs.valueIterator();
        while (proc_it.next()) |entry_ptr| {
            entry_ptr.*.release(gpa);
        }
        self.procs.deinit(gpa);

        var att_it = self.attachments.valueIterator();
        while (att_it.next()) |att_ptr| {
            att_ptr.*.deinit(gpa);
            gpa.destroy(att_ptr.*);
        }
        self.attachments.deinit(gpa);

        var sess_it = self.sessions.valueIterator();
        while (sess_it.next()) |s| {
            var mut_s = s.*;
            mut_s.deinit(gpa);
        }
        self.sessions.deinit(gpa);

        var q_it = self.queues.valueIterator();
        while (q_it.next()) |q_list| {
            for (q_list.items) |*item| item.deinit(gpa);
            q_list.deinit(gpa);
        }
        self.queues.deinit(gpa);

        var a_it = self.asks.valueIterator();
        while (a_it.next()) |ask| ask.deinit(gpa);
        self.asks.deinit(gpa);

        var art_it = self.artifacts.valueIterator();
        while (art_it.next()) |art| art.deinit(gpa);
        self.artifacts.deinit(gpa);
        self.artifact_quota.deinit(gpa);

        var sub_it = self.subscribers.valueIterator();
        while (sub_it.next()) |sub_ptr| {
            sub_ptr.*.deinit(gpa);
            gpa.destroy(sub_ptr.*);
        }
        self.subscribers.deinit(gpa);

        var id_it = self.idempotency.iterator();
        while (id_it.next()) |kv| {
            gpa.free(kv.key_ptr.call_tag);
            gpa.free(kv.key_ptr.key);
            gpa.free(kv.value_ptr.result_cbor);
        }
        self.idempotency.deinit(gpa);
        self.idempotency_fifo.deinit(gpa);

        for (self.revocation_log.items) |*r| r.deinit(gpa);
        self.revocation_log.deinit(gpa);
        self.revocations.deinit(gpa);
        self.wait_graph.deinit(gpa);
        self.sync_peers.deinit(gpa);

        for (self.host_env) |e| {
            gpa.free(e.key);
            gpa.free(e.value);
        }
        if (self.host_env.len > 0) gpa.free(self.host_env);
        gpa.free(self.node_name);
        gpa.free(self.server_version);

        gpa.destroy(self);
    }

    pub fn effectiveCapsForCaller(
        self: *Microkernel,
        caller: CallerContext,
        now_ms: u64,
    ) kernel_error.Error!core.Caps {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        const auth = try self.authorizeLocked(caller, .{}, null, now_ms);
        return auth.caps;
    }

    pub fn notifyStreamWaiters(self: *Microkernel) void {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        self.signalStreamWaitersLocked();
    }

    pub fn setRevokeHook(self: *Microkernel, hook: RevokeHook) void {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        self.revoke_hook = hook;
    }

    pub fn isActorRevoked(self: *Microkernel, actor: core.ActorId) bool {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        return self.revocations.isActorRevoked(actor);
    }

    /// Authenticates an inbound `.hello` handshake under the kernel lock.
    /// If `expected_subject` is provided (e.g. QUIC verified PeerId), requires a valid
    /// delegated grant chain whose leaf subject equals `expected_subject`.
    pub fn authenticateHello(
        self: *Microkernel,
        caller: CallerContext,
        expected_subject: ?core.ActorId,
        now_ms: u64,
    ) kernel_error.Error!core.Caps {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        if (expected_subject != null and caller == .local_owner) return error.Eperm;
        const auth = try self.authorizeLocked(caller, .{}, null, now_ms);
        if (expected_subject) |expected| {
            const leaf = auth.leaf orelse return error.Eperm;
            if (!leaf.subject.eql(expected)) return error.Eperm;
        }
        return auth.caps;
    }

    pub fn setProcFocused(self: *Microkernel, target: core.ProcInstance, focused: bool) bool {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        const entry = self.procs.get(target.proc_id) orelse return false;
        if (!entry.instance.eql(target)) return false;
        entry.focused = focused;
        return true;
    }

    /// Atomically drains pending push frames (`.terminal_output`, `.terminal_osc`,
    /// `.terminal_size_owner`, `.terminal_exited`, `.kernel_event`) for a connection's
    /// tracked attachments and event subscribers, waiting up to `wait_timeout_ms` when empty.
    pub fn drainConnectionFrames(
        self: *Microkernel,
        gpa: std.mem.Allocator,
        att_ids: []const core.TerminalAttachmentId,
        sub_ids: []const core.EventSubId,
        seen_epoch: *u64,
        cancel_flag: *const std.atomic.Value(bool),
        wait_timeout_ms: u64,
    ) !PushBatch {
        var arena_state = std.heap.ArenaAllocator.init(gpa);
        errdefer arena_state.deinit();
        const arena = arena_state.allocator();

        var frames: std.ArrayList(protocol.WireFrame) = .empty;

        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        const deadline_ms: u64 = nowAwakeMs(self.io) +| wait_timeout_ms;
        while (!cancel_flag.load(.acquire) and !self.shutting_down.load(.acquire)) {
            for (att_ids) |att_id| {
                const att = self.attachments.get(att_id) orelse continue;

                const out_items = try att.outputs.toOwnedSlice(self.gpa);
                defer {
                    for (out_items) |*o| o.deinit(self.gpa);
                    self.gpa.free(out_items);
                }
                for (out_items) |o| {
                    try frames.append(arena, .{ .terminal_output = .{
                        .attachment_id = att_id,
                        .seq = o.seq,
                        .encoding = o.encoding,
                        .payload = protocol.Bytes.init(try arena.dupe(u8, o.payload)),
                    } });
                }

                const osc_items = try att.osc_events.toOwnedSlice(self.gpa);
                defer {
                    for (osc_items) |*e| e.deinit(self.gpa);
                    self.gpa.free(osc_items);
                }
                for (osc_items) |e| {
                    try frames.append(arena, .{ .terminal_osc = .{
                        .attachment_id = att_id,
                        .seq = e.seq,
                        .kind = try arena.dupe(u8, e.kind),
                        .payload_json = try arena.dupe(u8, e.payload_json),
                    } });
                }

                const sz_items = try att.size_owners.toOwnedSlice(self.gpa);
                defer self.gpa.free(sz_items);
                for (sz_items) |snap| {
                    try frames.append(arena, .{ .terminal_size_owner = .{
                        .attachment_id = att_id,
                        .snapshot = snap,
                    } });
                }

                const ex_items = try att.exit_events.toOwnedSlice(self.gpa);
                defer self.gpa.free(ex_items);
                for (ex_items) |ex| {
                    try frames.append(arena, .{ .terminal_exited = .{
                        .attachment_id = att_id,
                        .instance = ex.instance,
                        .code = ex.code,
                        .reason = ex.reason,
                    } });
                }
            }

            for (sub_ids) |sub_id| {
                const sub = self.subscribers.get(sub_id) orelse continue;
                const raw_list = try sub.pending_cbor.toOwnedSlice(self.gpa);
                defer {
                    for (raw_list) |b| self.gpa.free(b);
                    self.gpa.free(raw_list);
                }
                for (raw_list) |bytes| {
                    var dec = cbor.Decoder.init(bytes, protocol.wire.default_decode_options) catch return error.Einternal;
                    const ev = protocol.wire.ProtocolCodec.decodeAtDepth(core.KernelEvent, &dec, arena, 0) catch return error.Einternal;
                    try frames.append(arena, .{ .kernel_event = .{
                        .sub_id = sub_id,
                        .event = ev,
                    } });
                }
            }

            seen_epoch.* = self.stream_epoch;
            if (frames.items.len > 0 or wait_timeout_ms == 0) break;

            const now = nowAwakeMs(self.io);
            if (now >= deadline_ms) break;
            const rem_ns: i96 = @as(i96, deadline_ms - now) * std.time.ns_per_ms;
            self.stream_cond.waitTimeout(self.io, &self.mutex, .{
                .duration = .{ .raw = .{ .nanoseconds = rem_ns }, .clock = .awake },
            }) catch break;
        }

        return .{
            .arena = arena_state,
            .frames = try frames.toOwnedSlice(arena),
        };
    }

    /// Cleans up all attachments (including releasing `size_owner` & PTY resize) and
    /// event subscribers belonging to a disconnected transport client.
    pub fn cleanupConnection(
        self: *Microkernel,
        att_ids: []const core.TerminalAttachmentId,
        sub_ids: []const core.EventSubId,
    ) void {
        const DeferredResize = struct {
            entry: *ProcEntry,
            size: core.PtySize,
        };
        var resizes: std.ArrayList(DeferredResize) = .empty;
        defer {
            for (resizes.items) |item| item.entry.release(self.gpa);
            resizes.deinit(self.gpa);
        }

        self.mutex.lockUncancelable(self.io);
        for (sub_ids) |sub_id| {
            if (self.subscribers.fetchRemove(sub_id)) |kv| {
                kv.value.deinit(self.gpa);
                self.gpa.destroy(kv.value);
            }
        }
        var changed_any = false;
        for (att_ids) |att_id| {
            if (self.attachments.fetchRemove(att_id)) |kv| {
                const att = kv.value;
                const proc_inst = att.proc_instance;
                if (self.procs.get(proc_inst.proc_id)) |entry| {
                    const prev_snap = entry.size_owner.snapshot();
                    const rel = entry.size_owner.release(att_id);
                    if (sizeSnapshotChanged(prev_snap, rel.snapshot)) {
                        self.broadcastSizeOwnerLocked(proc_inst, rel.snapshot, null);
                        changed_any = true;
                    }
                    if (rel.resized and entry.backend == .pty) {
                        entry.retain();
                        resizes.append(self.gpa, .{
                            .entry = entry,
                            .size = rel.snapshot.size,
                        }) catch entry.release(self.gpa);
                    }
                }
                att.deinit(self.gpa);
                self.gpa.destroy(att);
            }
        }
        if (changed_any) self.signalStreamWaitersLocked();
        self.mutex.unlock(self.io);

        for (resizes.items) |item| {
            if (item.entry.backend == .pty) {
                item.entry.backend.pty.resize(item.size) catch {};
            }
        }
    }

    /// Applies a single Ring 0 `PressureAction` (pausing/killing target process outside `mutex`)
    /// and publishes `KernelEventKind.node_pressure` when the pressure level changes or an action runs.
    pub fn applyPressureAction(
        self: *Microkernel,
        action: core.PressureAction,
        resource: core.PressureResource,
        level: core.PressureLevel,
        now_ms: u64,
    ) !void {
        self.mutex.lockUncancelable(self.io);
        var levels = self.last_pressure;
        levels[@backingInt(resource)] = level;
        self.mutex.unlock(self.io);
        try self.executePressureOutcome(action, .{
            .disk = levels[@backingInt(core.PressureResource.disk)],
            .memory = levels[@backingInt(core.PressureResource.memory)],
            .cpu_io = levels[@backingInt(core.PressureResource.cpu_io)],
        }, now_ms);
    }

    /// Samples `pressure_probe`, decides defenses via `core.decidePressureAction`,
    /// executes process pause/kill strictly outside `mutex`, and emits `.node_pressure`
    /// only when levels change or an enforcement action triggers.
    pub fn tickPressureGuard(self: *Microkernel, now_ms: u64, notify_only: bool) !void {
        const snap = self.pressure_probe.sample(self.io, now_ms);
        const snap_levels: [3]core.PressureLevel = .{
            snap.pressure_cpu_io,
            snap.pressure_memory,
            snap.pressure_disk,
        };

        var usages: std.ArrayList(core.ProcResourceUsage) = .empty;
        defer usages.deinit(self.gpa);

        self.mutex.lockUncancelable(self.io);
        var locked = true;
        defer if (locked) self.mutex.unlock(self.io);
        const level_changed = !std.mem.eql(core.PressureLevel, &self.last_pressure, &snap_levels);
        const any_pressure = snap.pressure_memory != .normal or
            snap.pressure_cpu_io != .normal or
            snap.pressure_disk != .normal;

        if (any_pressure) {
            var it = self.procs.valueIterator();
            while (it.next()) |ep| {
                const entry = ep.*;
                if (entry.exited or entry.stopping) continue;
                try usages.append(self.gpa, .{
                    .proc_id = entry.instance.proc_id,
                    .rss_bytes = if (entry.io_kind == .pipe) 2 else 1,
                    .cpu_permille = 100,
                    .focused = entry.focused,
                    .paused = entry.paused,
                });
            }
        }
        self.mutex.unlock(self.io);
        locked = false;

        if (!any_pressure and !level_changed) return;

        var chosen_action: core.PressureAction = .none;
        const order = [_]struct { res: core.PressureResource, lvl: core.PressureLevel }{
            .{ .res = .memory, .lvl = snap.pressure_memory },
            .{ .res = .cpu_io, .lvl = snap.pressure_cpu_io },
            .{ .res = .disk, .lvl = snap.pressure_disk },
        };
        for (order) |item| {
            if (item.lvl == .normal) continue;
            const act = core.decidePressureAction(item.lvl, item.res, notify_only, usages.items);
            switch (act) {
                .kill, .freeze, .pause_non_critical_writes => {
                    chosen_action = act;
                    break;
                },
                .notify_and_backoff => if (chosen_action == .none) {
                    chosen_action = act;
                },
                .none => {},
            }
        }

        try self.executePressureOutcome(chosen_action, .{
            .disk = snap.pressure_disk,
            .memory = snap.pressure_memory,
            .cpu_io = snap.pressure_cpu_io,
        }, now_ms);
    }

    const NodePressureTuple = struct {
        disk: core.PressureLevel,
        memory: core.PressureLevel,
        cpu_io: core.PressureLevel,
    };

    fn executePressureOutcome(
        self: *Microkernel,
        action: core.PressureAction,
        new_levels: NodePressureTuple,
        now_ms: u64,
    ) !void {
        var target_entry: ?*ProcEntry = null;
        defer if (target_entry) |e| e.release(self.gpa);

        self.mutex.lockUncancelable(self.io);
        switch (action) {
            .freeze => |pid| {
                if (self.procs.get(pid)) |entry| {
                    if (!entry.exited and !entry.stopping and !entry.paused) {
                        entry.retain();
                        target_entry = entry;
                    }
                }
            },
            .kill => |pid| {
                if (self.procs.get(pid)) |entry| {
                    if (!entry.exited and !entry.stopping) {
                        entry.stopping = true;
                        entry.retain();
                        target_entry = entry;
                    }
                }
            },
            else => {},
        }
        self.mutex.unlock(self.io);

        var enforced = false;
        switch (action) {
            .freeze => {
                if (target_entry) |entry| {
                    switch (entry.backend) {
                        .pty => |p| p.pause() catch {},
                        .pipe => |p| p.pause() catch {},
                    }
                    self.mutex.lockUncancelable(self.io);
                    entry.paused = true;
                    self.mutex.unlock(self.io);
                    enforced = true;
                }
            },
            .kill => {
                if (target_entry) |entry| {
                    switch (entry.backend) {
                        .pty => |p| p.signal(.kill) catch {},
                        .pipe => |p| p.signal(.kill) catch {},
                    }
                    enforced = true;
                }
            },
            .pause_non_critical_writes => {
                self.mutex.lockUncancelable(self.io);
                if (!self.non_critical_writes_paused) {
                    self.non_critical_writes_paused = true;
                    enforced = true;
                }
                self.mutex.unlock(self.io);
            },
            .none, .notify_and_backoff => {},
        }

        const next_arr: [3]core.PressureLevel = .{
            new_levels.cpu_io,
            new_levels.memory,
            new_levels.disk,
        };
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        if (new_levels.disk != .critical) self.non_critical_writes_paused = false;
        const level_changed = !std.mem.eql(core.PressureLevel, &self.last_pressure, &next_arr);
        if (level_changed or enforced) {
            self.last_pressure = next_arr;
            try self.emitEventLocked(self.owner_actor, null, now_ms, .{ .node_pressure = .{
                .disk = new_levels.disk,
                .memory = new_levels.memory,
                .cpu_io = new_levels.cpu_io,
            } });
        }
    }

    /// Unified RPC dispatch covering all 11 RFC-0002 primitive families.
    pub fn handleRpc(
        self: *Microkernel,
        caller: CallerContext,
        idempotency_key: ?[]const u8,
        call: protocol.RpcCall,
    ) std.mem.Allocator.Error!DispatchResult {
        var arena_state = std.heap.ArenaAllocator.init(self.gpa);
        errdefer arena_state.deinit();
        const arena = arena_state.allocator();

        const res = self.dispatchInner(arena, caller, idempotency_key, call) catch |err| switch (err) {
            error.OutOfMemory => return error.OutOfMemory,
        };

        return .{
            .arena = arena_state,
            .result = res,
        };
    }

    /// Drains queued terminal output frames for `attachment_id` (used by Phase 3B transports).
    pub fn drainAttachmentOutputs(
        self: *Microkernel,
        gpa: std.mem.Allocator,
        attachment_id: core.TerminalAttachmentId,
    ) ![]AttachmentOutputFrame {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        const att = self.attachments.get(attachment_id) orelse return error.Enoent;
        const out = try att.outputs.toOwnedSlice(self.gpa);
        if (gpa.ptr == self.gpa.ptr) return out;
        defer {
            for (out) |*f| f.deinit(self.gpa);
            self.gpa.free(out);
        }
        const copy = try gpa.alloc(AttachmentOutputFrame, out.len);
        var n: usize = 0;
        errdefer {
            for (copy[0..n]) |*f| f.deinit(gpa);
            gpa.free(copy);
        }
        for (out, 0..) |f, i| {
            copy[i] = .{
                .seq = f.seq,
                .encoding = f.encoding,
                .payload = try gpa.dupe(u8, f.payload),
            };
            n += 1;
        }
        return copy;
    }

    pub const SubscribedEvents = struct {
        arena: std.heap.ArenaAllocator,
        events: []core.KernelEvent,

        pub fn deinit(self: *SubscribedEvents) void {
            self.arena.deinit();
            self.* = undefined;
        }
    };

    /// Drains pending real-time events for `sub_id` (used by Phase 3B event streaming).
    pub fn drainSubscriptionEvents(
        self: *Microkernel,
        sub_id: core.EventSubId,
    ) !SubscribedEvents {
        var arena_state = std.heap.ArenaAllocator.init(self.gpa);
        errdefer arena_state.deinit();
        const arena = arena_state.allocator();

        self.mutex.lockUncancelable(self.io);
        const sub = self.subscribers.get(sub_id) orelse {
            self.mutex.unlock(self.io);
            return error.Enoent;
        };
        const raw_list = try sub.pending_cbor.toOwnedSlice(self.gpa);
        self.mutex.unlock(self.io);

        defer {
            for (raw_list) |b| self.gpa.free(b);
            self.gpa.free(raw_list);
        }

        const out = try arena.alloc(core.KernelEvent, raw_list.len);
        for (raw_list, 0..) |bytes, i| {
            var dec = cbor.Decoder.init(bytes, protocol.wire.default_decode_options) catch return error.Einternal;
            out[i] = protocol.wire.ProtocolCodec.decodeAtDepth(core.KernelEvent, &dec, arena, 0) catch return error.Einternal;
        }
        return .{
            .arena = arena_state,
            .events = out,
        };
    }

    // -------------------------------------------------------------------------
    // Core Authorization, Idempotency & Dispatch Internals
    // -------------------------------------------------------------------------

    const AuthInfo = struct {
        actor: core.ActorId,
        caps: core.Caps,
        leaf: ?*const core.GrantClaims,
    };

    fn authorizeLocked(
        self: *Microkernel,
        caller: CallerContext,
        required_caps: core.Caps,
        session_id: ?core.SessionId,
        now_ms: u64,
    ) kernel_error.Error!AuthInfo {
        switch (caller) {
            .local_owner => |actor| {
                if (self.revocations.isActorRevoked(actor)) return error.Eperm;
                return .{
                    .actor = actor,
                    .caps = core.Caps.ALL,
                    .leaf = null,
                };
            },
            .delegated => |chain| {
                const leaf = core.verifyGrantChain(
                    self.gpa,
                    self.owner_actor,
                    chain,
                    &self.revocations,
                    now_ms,
                    required_caps,
                    session_id,
                    self.node_id,
                ) catch return error.Eperm;
                return .{
                    .actor = leaf.subject,
                    .caps = leaf.caps,
                    .leaf = leaf,
                };
            },
        }
    }

    fn dispatchInner(
        self: *Microkernel,
        arena: std.mem.Allocator,
        caller: CallerContext,
        idempotency_key: ?[]const u8,
        call: protocol.RpcCall,
    ) std.mem.Allocator.Error!protocol.RpcResult {
        const now_ms = nowRealMs(self.io);
        const call_tag = @tagName(call);

        var actor_for_idemp: ?core.ActorId = null;
        var req_digest: [32]u8 = undefined;
        if (idempotency_key) |ikey| {
            if (ikey.len == 0 or ikey.len > 128) {
                return errResult(arena, .eperm, "invalid idempotency_key length");
            }
            const call_bytes = protocol.wire.ProtocolCodec.encodeAlloc(self.gpa, call) catch |err| switch (err) {
                error.OutOfMemory => return error.OutOfMemory,
                else => return errResult(arena, .einternal, "failed to encode rpc call"),
            };
            defer self.gpa.free(call_bytes);
            std.crypto.hash.Blake3.hash(call_bytes, &req_digest, .{});

            self.mutex.lockUncancelable(self.io);
            defer self.mutex.unlock(self.io);
            const pre_auth = self.authorizeLocked(caller, .{}, null, now_ms) catch |err| {
                return .{ .err = core.KernelError.fromError(err, "unauthorized") };
            };
            actor_for_idemp = pre_auth.actor;
            const lookup_key: IdempotencyKey = .{
                .actor = pre_auth.actor,
                .call_tag = @constCast(call_tag),
                .key = @constCast(ikey),
            };
            if (self.idempotency.get(lookup_key)) |cached| {
                if (!std.crypto.timing_safe.eql([32]u8, cached.req_digest, req_digest)) {
                    return errResult(arena, .eexist, "idempotency_key reused with conflicting arguments");
                }
                var dec = cbor.Decoder.init(cached.result_cbor, protocol.wire.default_decode_options) catch {
                    return errResult(arena, .einternal, "corrupt idempotency record");
                };
                return protocol.wire.ProtocolCodec.decodeAtDepth(protocol.RpcResult, &dec, arena, 0) catch {
                    return errResult(arena, .einternal, "corrupt idempotency record");
                };
            }
        }

        const result = self.executeCall(arena, caller, call, now_ms) catch |err| switch (err) {
            error.OutOfMemory => return error.OutOfMemory,
            else => |other| errResult(arena, mapAnyErrorCode(other), kernelErrorMessage(other)),
        };

        if (idempotency_key) |ikey| {
            if (actor_for_idemp) |actor| {
                // Only cache settled `ok` or terminal conflict outcomes cleanly
                const cached_bytes = protocol.wire.ProtocolCodec.encodeAlloc(self.gpa, result) catch |err| switch (err) {
                    error.OutOfMemory => return error.OutOfMemory,
                    else => return result,
                };
                errdefer self.gpa.free(cached_bytes);

                self.mutex.lockUncancelable(self.io);
                defer self.mutex.unlock(self.io);
                try self.storeIdempotencyLocked(actor, call_tag, ikey, req_digest, cached_bytes);
            }
        }

        return result;
    }

    fn executeCall(
        self: *Microkernel,
        arena: std.mem.Allocator,
        caller: CallerContext,
        call: protocol.RpcCall,
        now_ms: u64,
    ) anyerror!protocol.RpcResult {
        switch (call) {
            .node_info => {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.READ, null, now_ms);
                return okResult(.{ .node_info = .{
                    .node_id = self.node_id,
                    .name = try arena.dupe(u8, self.node_name),
                    .version = try arena.dupe(u8, self.server_version),
                    .platform = @tagName(builtin.os.tag),
                    .arch = @tagName(builtin.cpu.arch),
                    .started_ms = self.started_ms,
                    .capabilities = auth.caps,
                } });
            },
            .node_metrics => {
                try self.mutex.lock(self.io);
                var locked = true;
                defer if (locked) self.mutex.unlock(self.io);
                _ = try self.authorizeLocked(caller, core.Caps.READ, null, now_ms);
                const t_path = self.tunnel_path;
                const t_rtt = self.tunnel_rtt_ms;
                self.mutex.unlock(self.io);
                locked = false;

                const snap = self.pressure_probe.sample(self.io, now_ms);
                return okResult(.{ .node_metrics = snap.toNodeMetrics(t_path, t_rtt, &.{}, &.{}) });
            },
            .node_sync_status => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                _ = try self.authorizeLocked(caller, core.Caps.READ, req.session_id, now_ms);
                const peers = try arena.alloc(protocol.PeerSyncState, self.sync_peers.items.len);
                @memcpy(peers, self.sync_peers.items);
                return okResult(.{ .node_sync_status = .{
                    .local_node = self.node_id,
                    .latest_seq = self.next_event_seq,
                    .peers = peers,
                } });
            },
            .node_sync => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.REMOTE, req.session_id, now_ms);
                const peer = req.peer orelse self.node_id;
                var found = false;
                for (self.sync_peers.items) |*p| {
                    if (p.peer.eql(peer)) {
                        p.last_synced_seq = self.next_event_seq;
                        p.last_sync_ms = now_ms;
                        p.pending_events = 0;
                        found = true;
                        break;
                    }
                }
                if (!found) {
                    try self.sync_peers.append(self.gpa, .{
                        .peer = peer,
                        .last_synced_seq = self.next_event_seq,
                        .last_sync_ms = now_ms,
                    });
                }
                try self.emitEventLocked(auth.actor, req.session_id, now_ms, .{ .node_synced = .{
                    .peer = peer,
                    .session_id = req.session_id,
                    .latest_seq = self.next_event_seq,
                } });
                const peers = try arena.alloc(protocol.PeerSyncState, self.sync_peers.items.len);
                @memcpy(peers, self.sync_peers.items);
                return okResult(.{ .node_sync_status = .{
                    .local_node = self.node_id,
                    .latest_seq = self.next_event_seq,
                    .peers = peers,
                } });
            },

            // -----------------------------------------------------------------
            // session.*
            // -----------------------------------------------------------------
            .session_create => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.SPAWN, null, now_ms);
                if (req.home_node) |hn| {
                    if (!hn.eql(self.node_id)) return errResult(arena, .eperm, "home_node mismatch");
                }
                if (auth.leaf) |leaf| {
                    if (leaf.scope.fs_scope) |ceiling_fs| {
                        var attenuated = try ceiling_fs.attenuate(self.gpa, req.fs_scope, leaf.scope.max_access);
                        defer attenuated.deinit(self.gpa);
                    }
                }
                var sid_bytes: [16]u8 = undefined;
                self.io.random(&sid_bytes);
                const sid = core.SessionId.fromBytes(sid_bytes);

                var sess = try core.Session.open(self.gpa, sid, self.node_id, req.fs_scope, now_ms);
                errdefer sess.deinit(self.gpa);
                try sess.setTitleAndTags(self.gpa, req.title, req.tags);
                if (req.metadata.data.len > 0) {
                    _ = try sess.updateMetadata(self.gpa, sess.rev, req.metadata.data, now_ms);
                    sess.rev = 1;
                }
                try self.local_store.saveSession(self.io, sess);
                try self.sessions.put(self.gpa, sid, sess);
                try self.emitEventLocked(auth.actor, sid, now_ms, .{ .session_updated = .{
                    .session_id = sid,
                    .rev = sess.rev,
                    .status = sess.status,
                } });
                return okResult(.{ .session = try sess.clone(arena) });
            },
            .session_get => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                _ = try self.authorizeLocked(caller, core.Caps.READ, req.session_id, now_ms);
                const sess = self.sessions.get(req.session_id) orelse return error.Enoent;
                if (sess.status == .deleted) return error.Enoent;
                return okResult(.{ .session = try sess.clone(arena) });
            },
            .session_list => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.READ, null, now_ms);
                var list: std.ArrayList(core.Session) = .empty;
                var it = self.sessions.valueIterator();
                while (it.next()) |s| {
                    if (s.status == .archived and !req.include_archived) continue;
                    if (s.status == .deleted and !req.include_deleted) continue;
                    if (auth.leaf) |leaf| {
                        if (leaf.scope.sessions) |allowed| {
                            if (!containsSessionId(allowed, s.id)) continue;
                        }
                    }
                    try list.append(arena, try s.clone(arena));
                }
                return okResult(.{ .session_list = try list.toOwnedSlice(arena) });
            },
            .session_update_status => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.SPAWN, req.session_id, now_ms);
                const sess = self.sessions.getPtr(req.session_id) orelse return error.Enoent;
                if (sess.status == .deleted) return error.Enoent;
                if (req.expected_rev) |exp| {
                    if (sess.rev != exp) return error.ErevConflict;
                }
                switch (req.status) {
                    .active => try sess.reopen(now_ms),
                    .archived => try sess.archive(now_ms),
                    .deleted => sess.delete(now_ms),
                }
                try self.local_store.saveSession(self.io, sess.*);
                try self.emitEventLocked(auth.actor, req.session_id, now_ms, .{ .session_updated = .{
                    .session_id = sess.id,
                    .rev = sess.rev,
                    .status = sess.status,
                } });
                return okResult(.{ .session = try sess.clone(arena) });
            },
            .session_update_metadata => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.SEND, req.session_id, now_ms);
                const sess = self.sessions.getPtr(req.session_id) orelse return error.Enoent;
                if (sess.status == .deleted) return error.Enoent;
                if (sess.rev != req.expected_rev) return error.ErevConflict;

                const next_title = req.title orelse sess.title;
                const next_tags = req.tags orelse sess.tags;
                const title_dup = try arena.dupe(u8, next_title);
                const tags_dup = try arena.alloc([]const u8, next_tags.len);
                for (next_tags, 0..) |t, i| tags_dup[i] = try arena.dupe(u8, t);
                try sess.setTitleAndTags(self.gpa, title_dup, tags_dup);

                if (req.metadata) |meta| {
                    _ = try sess.updateMetadata(self.gpa, req.expected_rev, meta.data, now_ms);
                } else {
                    sess.rev = std.math.add(u64, sess.rev, 1) catch return error.ErevConflict;
                    sess.updated_ms = now_ms;
                }
                try self.local_store.saveSession(self.io, sess.*);
                try self.emitEventLocked(auth.actor, req.session_id, now_ms, .{ .session_updated = .{
                    .session_id = sess.id,
                    .rev = sess.rev,
                    .status = sess.status,
                } });
                return okResult(.{ .session = try sess.clone(arena) });
            },
            .session_update_fs_scope => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.SPAWN, req.session_id, now_ms);
                const sess = self.sessions.getPtr(req.session_id) orelse return error.Enoent;
                if (auth.leaf) |leaf| {
                    if (leaf.scope.fs_scope) |ceiling_fs| {
                        var checked = try ceiling_fs.attenuate(self.gpa, req.fs_scope, leaf.scope.max_access);
                        defer checked.deinit(self.gpa);
                    }
                }
                _ = try sess.updateFsScope(self.gpa, req.expected_rev, req.fs_scope, now_ms);
                try self.local_store.saveSession(self.io, sess.*);
                try self.emitEventLocked(auth.actor, req.session_id, now_ms, .{ .session_updated = .{
                    .session_id = sess.id,
                    .rev = sess.rev,
                    .status = sess.status,
                } });
                return okResult(.{ .session = try sess.clone(arena) });
            },
            .session_delete => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.ADMIN, req.session_id, now_ms);
                const sess = self.sessions.getPtr(req.session_id) orelse return error.Enoent;
                if (req.expected_rev) |exp| {
                    if (sess.rev != exp) return error.ErevConflict;
                }
                sess.delete(now_ms);
                try self.local_store.saveSession(self.io, sess.*);
                try self.emitEventLocked(auth.actor, req.session_id, now_ms, .{ .session_updated = .{
                    .session_id = sess.id,
                    .rev = sess.rev,
                    .status = sess.status,
                } });
                return okResult(.ok);
            },

            // -----------------------------------------------------------------
            // fs.read
            // -----------------------------------------------------------------
            .fs_read => |req| {
                try self.mutex.lock(self.io);
                var locked = true;
                defer if (locked) self.mutex.unlock(self.io);
                _ = try self.authorizeLocked(caller, core.Caps.READ, req.session_id, now_ms);
                const sess = self.sessions.get(req.session_id) orelse return error.Enoent;
                if (sess.status == .deleted) return error.Enoent;
                var cloned_scope = try sess.fs_scope.clone(arena);
                _ = &cloned_scope;
                self.mutex.unlock(self.io);
                locked = false;

                var slice = try sandbox.safeReadSlice(self.io, self.gpa, cloned_scope, req.path, req.offset, req.max_bytes);
                defer slice.deinit(self.gpa);

                return okResult(.{ .fs_slice = .{
                    .path = try arena.dupe(u8, slice.resolved_path),
                    .offset = req.offset,
                    .total_bytes = slice.total_bytes,
                    .eof = slice.eof,
                    .data = protocol.Bytes.init(try arena.dupe(u8, slice.data)),
                } });
            },

            // -----------------------------------------------------------------
            // proc.*
            // -----------------------------------------------------------------
            .proc_spawn => |req| {
                return try self.handleProcSpawn(arena, caller, req, now_ms);
            },
            .proc_get => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const entry = self.procs.get(req.target.proc_id) orelse return error.Enoent;
                if (!entry.instance.eql(req.target)) return error.Enoent;
                _ = try self.authorizeLocked(caller, core.Caps.READ, entry.session_id, now_ms);
                return okResult(.{ .proc = try self.buildProcViewLocked(arena, entry) });
            },
            .proc_list => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.READ, req.session_id, now_ms);
                var list: std.ArrayList(protocol.ProcView) = .empty;
                var it = self.procs.valueIterator();
                while (it.next()) |ep| {
                    const entry = ep.*;
                    if (req.session_id) |sid| {
                        if (!entry.session_id.eql(sid)) continue;
                    }
                    if (!req.include_exited and entry.exited) continue;
                    if (auth.leaf) |leaf| {
                        if (leaf.scope.sessions) |allowed| {
                            if (!containsSessionId(allowed, entry.session_id)) continue;
                        }
                    }
                    try list.append(arena, try self.buildProcViewLocked(arena, entry));
                }
                return okResult(.{ .proc_list = try list.toOwnedSlice(arena) });
            },
            .proc_stop => |req| {
                try self.mutex.lock(self.io);
                var locked = true;
                defer if (locked) self.mutex.unlock(self.io);
                const entry = self.procs.get(req.target.proc_id) orelse return error.Enoent;
                if (!entry.instance.eql(req.target)) return error.Enoent;
                _ = try self.authorizeLocked(caller, core.Caps.SEND, entry.session_id, now_ms);
                entry.retain();
                var children: std.ArrayList(*ProcEntry) = .empty;
                defer {
                    for (children.items) |c| c.release(self.gpa);
                    children.deinit(self.gpa);
                }
                if (req.cascade) {
                    var it = self.procs.valueIterator();
                    while (it.next()) |cp| {
                        const child = cp.*;
                        if (child.spawned_by) |parent_id| {
                            if (parent_id.eql(entry.instance.proc_id) and child.parent_exit_policy == .cascade_stop and !child.exited) {
                                child.retain();
                                children.append(self.gpa, child) catch {
                                    child.release(self.gpa);
                                };
                            }
                        }
                    }
                }
                self.mutex.unlock(self.io);
                locked = false;
                defer entry.release(self.gpa);

                switch (entry.backend) {
                    .pty => |p| try p.signal(req.signal),
                    .pipe => |p| try p.signal(req.signal),
                }
                for (children.items) |c| {
                    switch (c.backend) {
                        .pty => |p| p.signal(req.signal) catch {},
                        .pipe => |p| p.signal(req.signal) catch {},
                    }
                }
                return okResult(.ok);
            },
            .proc_pause => |req| {
                const entry = try self.retainProcAuthorized(caller, req.target, core.Caps.SEND, now_ms);
                defer entry.release(self.gpa);

                switch (entry.backend) {
                    .pty => |p| try p.pause(),
                    .pipe => |p| try p.pause(),
                }
                self.mutex.lockUncancelable(self.io);
                entry.paused = true;
                self.mutex.unlock(self.io);
                return okResult(.ok);
            },
            .proc_resume => |req| {
                const entry = try self.retainProcAuthorized(caller, req.target, core.Caps.SEND, now_ms);
                defer entry.release(self.gpa);

                switch (entry.backend) {
                    .pty => |p| try p.resumeProc(),
                    .pipe => |p| try p.resumeProc(),
                }
                self.mutex.lockUncancelable(self.io);
                entry.paused = false;
                self.mutex.unlock(self.io);
                return okResult(.ok);
            },
            .proc_wait => |req| {
                const entry = try self.retainProcAuthorized(caller, req.target, core.Caps.READ, now_ms);
                defer entry.release(self.gpa);

                const outcome: pty_mod.PtyProc.WaitOutcome = switch (entry.backend) {
                    .pty => |p| try p.waitExit(req.timeout_ms),
                    .pipe => |p| blk: {
                        const o = try p.waitExit(req.timeout_ms);
                        break :blk .{ .timed_out = o.timed_out, .code = o.code, .reason = o.reason };
                    },
                };
                return okResult(.{ .proc_wait = .{
                    .target = req.target,
                    .timed_out = outcome.timed_out,
                    .code = outcome.code,
                    .reason = outcome.reason,
                } });
            },
            .proc_read => |req| {
                const entry = try self.retainProcAuthorized(caller, req.target, core.Caps.READ, now_ms);
                defer entry.release(self.gpa);

                const pty = switch (entry.backend) {
                    .pty => |p| p,
                    .pipe => return error.Eperm,
                };
                var snap = try pty.readSnapshot(self.gpa, req.include_history_tail, req.history_lines);
                defer snap.deinit();

                return okResult(.{ .proc_read = .{
                    .target = snap.snapshot.target,
                    .cols = snap.snapshot.cols,
                    .rows = snap.snapshot.rows,
                    .in_alt_screen = snap.snapshot.in_alt_screen,
                    .visible_text = try arena.dupe(u8, snap.snapshot.visible_text),
                    .history_tail = if (snap.snapshot.history_tail) |h| try arena.dupe(u8, h) else null,
                    .last_resume_tool = if (snap.snapshot.last_resume_tool) |t| try arena.dupe(u8, t) else null,
                    .last_resume_id = if (snap.snapshot.last_resume_id) |r| try arena.dupe(u8, r) else null,
                    .last_command_output = if (snap.snapshot.last_command_output) |o| try arena.dupe(u8, o) else null,
                    .last_command_exit_code = snap.snapshot.last_command_exit_code,
                    .last_region_output = if (snap.snapshot.last_region_output) |r| try arena.dupe(u8, r) else null,
                } });
            },
            .proc_grep => |req| {
                const entry = try self.retainProcAuthorized(caller, req.target, core.Caps.READ, now_ms);
                defer entry.release(self.gpa);

                const pty = switch (entry.backend) {
                    .pty => |p| p,
                    .pipe => return error.Eperm,
                };
                var res = pty.grepScrollback(self.gpa, req.query) catch |err| switch (err) {
                    error.OutOfMemory => return error.OutOfMemory,
                    else => return error.Eperm,
                };
                defer res.deinit();

                const matches = try arena.alloc(core.GrepMatch, res.matches.len);
                for (res.matches, 0..) |m, i| {
                    const spans = try arena.alloc(core.GrepSpan, m.spans.len);
                    @memcpy(spans, m.spans);
                    matches[i] = .{
                        .line = m.line,
                        .text = try arena.dupe(u8, m.text),
                        .is_match = m.is_match,
                        .spans = spans,
                    };
                }
                return okResult(.{ .proc_grep = .{
                    .target = req.target,
                    .total_matches = res.total_matches,
                    .matches = matches,
                } });
            },
            .proc_pipe_write => |req| {
                const entry = try self.retainProcAuthorized(caller, req.target, core.Caps.SEND, now_ms);
                defer entry.release(self.gpa);

                const pipe = switch (entry.backend) {
                    .pipe => |p| p,
                    .pty => return error.Eperm,
                };
                const n = try pipe.writeStdin(req.data.data, req.close_stdin);
                return okResult(.{ .proc_pipe_written = n });
            },
            .proc_pipe_read => |req| {
                const entry = try self.retainProcAuthorized(caller, req.target, core.Caps.READ, now_ms);
                defer entry.release(self.gpa);

                const pipe = switch (entry.backend) {
                    .pipe => |p| p,
                    .pty => return error.Eperm,
                };
                const chunk = try pipe.readChunk(self.gpa, req.stream, req.max_bytes, req.timeout_ms);
                defer self.gpa.free(chunk.data);

                return okResult(.{ .proc_pipe_chunk = .{
                    .target = req.target,
                    .stream = req.stream,
                    .data = protocol.Bytes.init(try arena.dupe(u8, chunk.data)),
                    .eof = chunk.eof,
                } });
            },

            // -----------------------------------------------------------------
            // terminal.* (PTY-only!)
            // -----------------------------------------------------------------
            .terminal_attach => |req| {
                const entry = try self.retainProcAuthorized(caller, req.target, core.Caps.READ, now_ms);
                defer entry.release(self.gpa);

                const pty = switch (entry.backend) {
                    .pty => |p| p,
                    .pipe => return error.Eperm,
                };

                try self.mutex.lock(self.io);
                var locked = true;
                defer if (locked) self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.READ, entry.session_id, now_ms);
                if (req.role == .controller and !auth.caps.contains(core.Caps.SEND)) return error.Eperm;

                var att_bytes: [16]u8 = undefined;
                self.io.random(&att_bytes);
                const att_id = core.TerminalAttachmentId.fromBytes(att_bytes);
                const att = try self.gpa.create(AttachmentEntry);
                att.* = .{
                    .id = att_id,
                    .proc_instance = entry.instance,
                    .session_id = entry.session_id,
                    .writable = (req.role == .controller),
                };
                errdefer self.gpa.destroy(att);
                try self.attachments.put(self.gpa, att_id, att);

                var resize_to: ?core.PtySize = null;
                const prev_owner = entry.size_owner.snapshot();
                if (req.role == .controller) {
                    if (req.initial_size) |sz| {
                        const res = try entry.size_owner.claim(self.gpa, att_id, true, .request, sz);
                        if (res.resized) resize_to = res.snapshot.size;
                    }
                }
                const snap_owner = entry.size_owner.snapshot();
                if (sizeSnapshotChanged(prev_owner, snap_owner)) {
                    self.broadcastSizeOwnerLocked(entry.instance, snap_owner, att_id);
                }
                self.mutex.unlock(self.io);
                locked = false;

                if (resize_to) |sz| {
                    try pty.resize(sz);
                }

                var cp = try pty.buildCheckpoint(self.gpa);
                defer cp.deinit(self.gpa);

                return okResult(.{ .terminal_attach = .{
                    .attachment_id = att_id,
                    .checkpoint = .{
                        .cols = cp.cols,
                        .rows = cp.rows,
                        .cursor_col = cp.cursor_col,
                        .cursor_row = cp.cursor_row,
                        .modes = cp.modes,
                        .scrollback_total_lines = cp.scrollback_total_lines,
                        .encoding = cp.encoding,
                        .payload = try arena.dupe(u8, cp.payload),
                    },
                    .size_owner = snap_owner,
                } });
            },
            .terminal_detach => |req| {
                try self.mutex.lock(self.io);
                var locked = true;
                defer if (locked) self.mutex.unlock(self.io);
                const att = self.attachments.get(req.attachment_id) orelse return error.Enoent;
                _ = try self.authorizeLocked(caller, core.Caps.READ, att.session_id, now_ms);

                var resize_to: ?core.PtySize = null;
                var proc_opt: ?*ProcEntry = null;
                if (self.procs.get(att.proc_instance.proc_id)) |entry| {
                    const prev_owner = entry.size_owner.snapshot();
                    const rel = entry.size_owner.release(req.attachment_id);
                    if (sizeSnapshotChanged(prev_owner, rel.snapshot)) {
                        self.broadcastSizeOwnerLocked(att.proc_instance, rel.snapshot, req.attachment_id);
                    }
                    if (rel.resized) {
                        resize_to = rel.snapshot.size;
                        entry.retain();
                        proc_opt = entry;
                    }
                }
                _ = self.attachments.remove(req.attachment_id);
                att.deinit(self.gpa);
                self.gpa.destroy(att);
                self.mutex.unlock(self.io);
                locked = false;

                if (proc_opt) |entry| {
                    defer entry.release(self.gpa);
                    if (resize_to) |sz| {
                        if (entry.backend == .pty) entry.backend.pty.resize(sz) catch {};
                    }
                }
                return okResult(.ok);
            },
            .terminal_send_bytes => |req| {
                try self.mutex.lock(self.io);
                var locked = true;
                defer if (locked) self.mutex.unlock(self.io);
                const att = self.attachments.get(req.attachment_id) orelse return error.Enoent;
                _ = try self.authorizeLocked(caller, core.Caps.SEND, att.session_id, now_ms);
                if (!att.writable) return error.Eperm;
                const entry = self.procs.get(att.proc_instance.proc_id) orelse return error.Enoent;
                entry.retain();
                self.mutex.unlock(self.io);
                locked = false;
                defer entry.release(self.gpa);

                const pty = switch (entry.backend) {
                    .pty => |p| p,
                    .pipe => return error.Eperm,
                };
                try pty.writeInput(req.bytes.data, req.expected_prompt_id);
                return okResult(.ok);
            },
            .terminal_claim_size => |req| {
                try self.mutex.lock(self.io);
                var locked = true;
                defer if (locked) self.mutex.unlock(self.io);
                const att = self.attachments.get(req.attachment_id) orelse return error.Enoent;
                _ = try self.authorizeLocked(caller, core.Caps.SEND, att.session_id, now_ms);
                const entry = self.procs.get(att.proc_instance.proc_id) orelse return error.Enoent;
                if (entry.io_kind != .pty) return error.Eperm;
                const prev_owner = entry.size_owner.snapshot();
                const claim_res = try entry.size_owner.claim(self.gpa, req.attachment_id, att.writable, req.mode, req.size);
                if (sizeSnapshotChanged(prev_owner, claim_res.snapshot)) {
                    self.broadcastSizeOwnerLocked(entry.instance, claim_res.snapshot, null);
                }
                entry.retain();
                self.mutex.unlock(self.io);
                locked = false;
                defer entry.release(self.gpa);

                if (claim_res.resized) {
                    try entry.backend.pty.resize(claim_res.snapshot.size);
                }
                return okResult(.{ .terminal_size_owner = claim_res.snapshot });
            },
            .terminal_release_size => |req| {
                try self.mutex.lock(self.io);
                var locked = true;
                defer if (locked) self.mutex.unlock(self.io);
                const att = self.attachments.get(req.attachment_id) orelse return error.Enoent;
                _ = try self.authorizeLocked(caller, core.Caps.SEND, att.session_id, now_ms);
                const entry = self.procs.get(att.proc_instance.proc_id) orelse return error.Enoent;
                const prev_owner = entry.size_owner.snapshot();
                const rel_res = entry.size_owner.release(req.attachment_id);
                if (sizeSnapshotChanged(prev_owner, rel_res.snapshot)) {
                    self.broadcastSizeOwnerLocked(entry.instance, rel_res.snapshot, null);
                }
                entry.retain();
                self.mutex.unlock(self.io);
                locked = false;
                defer entry.release(self.gpa);

                if (rel_res.resized and entry.backend == .pty) {
                    entry.backend.pty.resize(rel_res.snapshot.size) catch {};
                }
                return okResult(.{ .terminal_size_owner = rel_res.snapshot });
            },
            .terminal_fetch_history => |req| {
                try self.mutex.lock(self.io);
                var locked = true;
                defer if (locked) self.mutex.unlock(self.io);
                const att = self.attachments.get(req.attachment_id) orelse return error.Enoent;
                _ = try self.authorizeLocked(caller, core.Caps.READ, att.session_id, now_ms);
                const entry = self.procs.get(att.proc_instance.proc_id) orelse return error.Enoent;
                entry.retain();
                self.mutex.unlock(self.io);
                locked = false;
                defer entry.release(self.gpa);

                const pty = switch (entry.backend) {
                    .pty => |p| p,
                    .pipe => return error.Eperm,
                };
                var page = try pty.fetchHistory(self.gpa, req.offset_from_bottom, req.page_lines);
                defer page.deinit(self.gpa);

                return okResult(.{ .terminal_history = .{
                    .start_line = page.start_line,
                    .line_count = page.line_count,
                    .total_lines = page.total_lines,
                    .has_more = page.has_more,
                    .encoding = page.encoding,
                    .payload = try arena.dupe(u8, page.payload),
                } });
            },

            // -----------------------------------------------------------------
            // queue.*
            // -----------------------------------------------------------------
            .queue_send => |req| {
                return try self.handleQueueSend(arena, caller, req, now_ms);
            },
            .queue_list => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                _ = try self.authorizeLocked(caller, core.Caps.READ, req.session_id, now_ms);
                const q_list = self.queues.get(req.session_id);
                var out: std.ArrayList(core.QueueItem) = .empty;
                if (q_list) |ql| {
                    for (ql.items) |q| {
                        if (req.target) |t| {
                            if (q.item.target == null or !q.item.target.?.eql(t)) continue;
                        }
                        if (req.status) |st| {
                            if (q.item.status != st) continue;
                        }
                        var cloned = q.item;
                        cloned.text = try arena.dupe(u8, q.item.text);
                        try out.append(arena, cloned);
                    }
                }
                return okResult(.{ .queue_list = try out.toOwnedSlice(arena) });
            },
            .queue_cancel => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                _ = try self.authorizeLocked(caller, core.Caps.SEND, req.session_id, now_ms);
                const ql = self.queues.getPtr(req.session_id) orelse return error.Enoent;
                for (ql.items) |*q| {
                    if (q.item.id.eql(req.item_id)) {
                        if (q.item.status != .queued) return error.Ebusy;
                        q.item.status = .cancelled;
                        return okResult(.ok);
                    }
                }
                return error.Enoent;
            },

            // -----------------------------------------------------------------
            // ask.*
            // -----------------------------------------------------------------
            .ask_open => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.SEND, req.request.session_id, now_ms);
                if (self.asks.contains(req.request.id)) return error.Eexist;

                const sum_buf = try self.gpa.dupe(u8, req.request.summary);
                errdefer self.gpa.free(sum_buf);
                const cbufs = try self.gpa.alloc([]u8, req.request.choices.len);
                var cn: usize = 0;
                errdefer {
                    for (cbufs[0..cn]) |c| self.gpa.free(c);
                    self.gpa.free(cbufs);
                }
                for (req.request.choices, 0..) |c, i| {
                    cbufs[i] = try self.gpa.dupe(u8, c);
                    cn += 1;
                }
                const abuf = try self.gpa.dupe(core.ActorId, req.request.allowed_approvers);
                errdefer self.gpa.free(abuf);

                const stored_req: core.AskRequest = .{
                    .id = req.request.id,
                    .session_id = req.request.session_id,
                    .proc = req.request.proc,
                    .kind = req.request.kind,
                    .summary = sum_buf,
                    .choices = cbufs,
                    .digest = req.request.digest,
                    .allowed_approvers = abuf,
                    .created_ms = if (req.request.created_ms == 0) now_ms else req.request.created_ms,
                };
                const record = try core.AskRecord.open(stored_req);
                try self.asks.put(self.gpa, stored_req.id, .{
                    .record = record,
                    .summary_buf = sum_buf,
                    .choice_bufs = cbufs,
                    .approver_buf = abuf,
                });
                try self.emitEventLocked(auth.actor, stored_req.session_id, now_ms, .{ .ask_opened = .{
                    .ask = stored_req,
                } });
                return okResult(.{ .ask_record = try cloneAskRecord(arena, record) });
            },
            .ask_reply => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const entry = self.asks.getPtr(req.ask_id) orelse return error.Enoent;
                const auth = try self.authorizeLocked(caller, core.Caps.APPROVE, entry.record.request.session_id, now_ms);
                try entry.record.applyReply(self.gpa, auth.actor, req.expected_digest, req.answer, now_ms);

                try self.emitEventLocked(auth.actor, entry.record.request.session_id, now_ms, .{ .ask_replied = .{
                    .id = entry.record.request.id,
                    .session_id = entry.record.request.session_id,
                    .status = entry.record.status,
                    .approver = auth.actor,
                } });
                return okResult(.{ .ask_record = try cloneAskRecord(arena, entry.record) });
            },
            .ask_cancel => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const entry = self.asks.getPtr(req.ask_id) orelse return error.Enoent;
                _ = try self.authorizeLocked(caller, core.Caps.APPROVE, entry.record.request.session_id, now_ms);
                try entry.record.cancel();
                return okResult(.{ .ask_record = try cloneAskRecord(arena, entry.record) });
            },
            .ask_list => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.READ, req.session_id, now_ms);
                var list: std.ArrayList(core.AskRecord) = .empty;
                var it = self.asks.valueIterator();
                while (it.next()) |e| {
                    if (req.session_id) |sid| {
                        if (!e.record.request.session_id.eql(sid)) continue;
                    }
                    if (req.status) |st| {
                        if (e.record.status != st) continue;
                    }
                    if (auth.leaf) |leaf| {
                        if (leaf.scope.sessions) |allowed| {
                            if (!containsSessionId(allowed, e.record.request.session_id)) continue;
                        }
                    }
                    try list.append(arena, try cloneAskRecord(arena, e.record));
                }
                return okResult(.{ .ask_list = try list.toOwnedSlice(arena) });
            },

            // -----------------------------------------------------------------
            // artifact.*
            // -----------------------------------------------------------------
            .artifact_put => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.SEND, req.session_id, now_ms);
                const sess = self.sessions.get(req.session_id) orelse return error.Enoent;
                if (sess.status == .deleted) return error.Enoent;

                if (req.data.data.len > core.artifact.MAX_ARTIFACT_BYTES) return error.Enospc;
                const hash_hex = core.artifact.computeBlake3Hex(req.data.data);
                const akey: ArtifactKey = .{ .session_id = req.session_id, .hash = hash_hex };

                if (self.artifacts.get(akey)) |existing| {
                    return okResult(.{ .artifact_meta = .{
                        .hash_hex = try arena.dupe(u8, &existing.hash),
                        .session_id = existing.session_id,
                        .size_bytes = existing.size_bytes,
                        .mime = try arena.dupe(u8, existing.mime),
                        .name = if (existing.name) |n| try arena.dupe(u8, n) else null,
                        .created_ms = existing.created_ms,
                    } });
                }

                const cur_used = self.artifact_quota.get(req.session_id) orelse 0;
                if (cur_used +| req.data.data.len > core.artifact.MAX_SESSION_ARTIFACT_BYTES) {
                    return error.Enospc;
                }

                _ = try self.local_store.putArtifact(
                    self.io,
                    req.session_id,
                    req.mime,
                    req.name,
                    req.data.data,
                    now_ms,
                );

                const mime_dup = try self.gpa.dupe(u8, req.mime);
                errdefer self.gpa.free(mime_dup);
                const name_dup = if (req.name) |n| try self.gpa.dupe(u8, n) else null;
                errdefer if (name_dup) |n| self.gpa.free(n);

                try self.artifacts.put(self.gpa, akey, .{
                    .session_id = req.session_id,
                    .hash = hash_hex,
                    .mime = mime_dup,
                    .name = name_dup,
                    .size_bytes = req.data.data.len,
                    .created_ms = now_ms,
                });
                try self.artifact_quota.put(self.gpa, req.session_id, cur_used + req.data.data.len);

                try self.emitEventLocked(auth.actor, req.session_id, now_ms, .{ .artifact_stored = .{
                    .session_id = req.session_id,
                    .hash_hex = &hash_hex,
                    .size_bytes = req.data.data.len,
                    .mime = req.mime,
                } });

                return okResult(.{ .artifact_meta = .{
                    .hash_hex = try arena.dupe(u8, &hash_hex),
                    .session_id = req.session_id,
                    .size_bytes = req.data.data.len,
                    .mime = try arena.dupe(u8, req.mime),
                    .name = if (req.name) |n| try arena.dupe(u8, n) else null,
                    .created_ms = now_ms,
                } });
            },
            .artifact_get => |req| {
                try core.artifact.validateArtifactHash(req.hash_hex);
                try self.mutex.lock(self.io);
                var locked = true;
                defer if (locked) self.mutex.unlock(self.io);
                _ = try self.authorizeLocked(caller, core.Caps.READ, req.session_id, now_ms);
                const akey: ArtifactKey = .{ .session_id = req.session_id, .hash = req.hash_hex[0..64].* };
                if (!self.artifacts.contains(akey)) return error.Enoent;
                self.mutex.unlock(self.io);
                locked = false;

                var loaded = self.local_store.getArtifact(self.io, req.session_id, req.hash_hex) catch |err| switch (err) {
                    error.FileNotFound => return error.Enoent,
                    error.OutOfMemory => return error.OutOfMemory,
                    else => return error.Einternal,
                };
                defer loaded.deinit();

                return okResult(.{ .artifact_blob = .{
                    .meta = .{
                        .hash_hex = try arena.dupe(u8, loaded.blob.meta.hash_hex),
                        .session_id = loaded.blob.meta.session_id,
                        .size_bytes = loaded.blob.meta.size_bytes,
                        .mime = try arena.dupe(u8, loaded.blob.meta.mime),
                        .name = if (loaded.blob.meta.name) |n| try arena.dupe(u8, n) else null,
                        .created_ms = loaded.blob.meta.created_ms,
                    },
                    .bytes = try arena.dupe(u8, loaded.blob.bytes),
                } });
            },
            .artifact_stat => |req| {
                try core.artifact.validateArtifactHash(req.hash_hex);
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                _ = try self.authorizeLocked(caller, core.Caps.READ, req.session_id, now_ms);
                const akey: ArtifactKey = .{ .session_id = req.session_id, .hash = req.hash_hex[0..64].* };
                const entry = self.artifacts.get(akey) orelse return error.Enoent;
                return okResult(.{ .artifact_meta = .{
                    .hash_hex = try arena.dupe(u8, &entry.hash),
                    .session_id = entry.session_id,
                    .size_bytes = entry.size_bytes,
                    .mime = try arena.dupe(u8, entry.mime),
                    .name = if (entry.name) |n| try arena.dupe(u8, n) else null,
                    .created_ms = entry.created_ms,
                } });
            },
            .artifact_list => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                _ = try self.authorizeLocked(caller, core.Caps.READ, req.session_id, now_ms);
                var list: std.ArrayList(core.ArtifactMeta) = .empty;
                var it = self.artifacts.valueIterator();
                while (it.next()) |e| {
                    if (!e.session_id.eql(req.session_id)) continue;
                    try list.append(arena, .{
                        .hash_hex = try arena.dupe(u8, &e.hash),
                        .session_id = e.session_id,
                        .size_bytes = e.size_bytes,
                        .mime = try arena.dupe(u8, e.mime),
                        .name = if (e.name) |n| try arena.dupe(u8, n) else null,
                        .created_ms = e.created_ms,
                    });
                }
                return okResult(.{ .artifact_list = try list.toOwnedSlice(arena) });
            },

            // -----------------------------------------------------------------
            // events.*
            // -----------------------------------------------------------------
            .events_watch => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.READ, req.session_id, now_ms);

                var sub_bytes: [16]u8 = undefined;
                self.io.random(&sub_bytes);
                const sub_id = core.EventSubId.fromBytes(sub_bytes);

                const allowed_sessions: ?[]core.SessionId = if (auth.leaf) |leaf|
                    if (leaf.scope.sessions) |allowed| try self.gpa.dupe(core.SessionId, allowed) else null
                else
                    null;
                errdefer if (allowed_sessions) |a| self.gpa.free(a);

                const sub = try self.gpa.create(SubscriberEntry);
                sub.* = .{
                    .id = sub_id,
                    .session_id = req.session_id,
                    .allowed_sessions = allowed_sessions,
                    .after_seq = req.after_seq,
                };
                errdefer {
                    sub.allowed_sessions = null; // owned by outer errdefer until committed
                    sub.deinit(self.gpa);
                    self.gpa.destroy(sub);
                }

                // Backfill matching persisted historical events from LocalStore (enforcing GrantScope isolation)
                var hist = try self.local_store.replayEvents(self.io, req.after_seq, req.session_id);
                defer hist.deinit();
                for (hist.items) |ev| {
                    if (!sub.permitsSession(ev.session_id)) continue;
                    if (sub.pending_cbor.items.len >= MAX_SUBSCRIBER_EVENTS) break;
                    const encoded = try protocol.wire.ProtocolCodec.encodeAlloc(self.gpa, ev);
                    errdefer self.gpa.free(encoded);
                    try sub.pending_cbor.append(self.gpa, encoded);
                }

                try self.subscribers.put(self.gpa, sub_id, sub);
                return okResult(.{ .events_watched = .{
                    .sub_id = sub_id,
                    .start_seq = self.next_event_seq,
                } });
            },
            .events_unwatch => |req| {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                const existing = self.subscribers.get(req.sub_id) orelse return error.Enoent;
                _ = try self.authorizeLocked(caller, core.Caps.READ, existing.session_id, now_ms);
                const sub = self.subscribers.fetchRemove(req.sub_id) orelse return error.Enoent;
                sub.value.deinit(self.gpa);
                self.gpa.destroy(sub.value);
                return okResult(.ok);
            },

            // -----------------------------------------------------------------
            // grant.*
            // -----------------------------------------------------------------
            .grant_revoke => |req| {
                try self.mutex.lock(self.io);
                var locked = true;
                defer if (locked) self.mutex.unlock(self.io);
                _ = try self.authorizeLocked(caller, core.Caps.ADMIN, null, now_ms);
                switch (req.target) {
                    .grant_id => |gid| try self.revocations.revokeGrant(self.gpa, gid),
                    .actor_id => |aid| try self.revocations.revokeActor(self.gpa, aid),
                }
                try self.local_store.saveRevocations(self.io, &self.revocations);
                const reason_copy = if (req.reason) |r| try self.gpa.dupe(u8, r) else null;
                errdefer if (reason_copy) |r| self.gpa.free(r);
                try self.revocation_log.append(self.gpa, .{
                    .target = req.target,
                    .revoked_ms = now_ms,
                    .reason = reason_copy,
                });
                const hook = self.revoke_hook;
                self.mutex.unlock(self.io);
                locked = false;

                if (hook.on_revoke) |f| {
                    f(hook.ctx, req.target);
                }
                return okResult(.{ .grant_revoked = .{
                    .target = req.target,
                    .revoked_ms = now_ms,
                    .reason = if (req.reason) |r| try arena.dupe(u8, r) else null,
                } });
            },
            .grant_list_revocations => {
                try self.mutex.lock(self.io);
                defer self.mutex.unlock(self.io);
                _ = try self.authorizeLocked(caller, core.Caps.READ, null, now_ms);
                const items = try arena.alloc(protocol.RevocationEntry, self.revocation_log.items.len);
                for (self.revocation_log.items, 0..) |r, i| {
                    items[i] = .{
                        .target = r.target,
                        .revoked_ms = r.revoked_ms,
                        .reason = if (r.reason) |rs| try arena.dupe(u8, rs) else null,
                    };
                }
                return okResult(.{ .grant_revocations = items });
            },

            // -----------------------------------------------------------------
            // vault.proxy_request
            // -----------------------------------------------------------------
            .vault_proxy_request => |req| {
                try self.mutex.lock(self.io);
                var locked = true;
                defer if (locked) self.mutex.unlock(self.io);
                const auth = try self.authorizeLocked(caller, core.Caps.VAULT, req.session_id, now_ms);
                if (auth.leaf) |leaf| {
                    if (!stringInSlice(leaf.scope.allowed_secrets, req.secret_ref.name)) return error.Eperm;
                }
                const sess = self.sessions.get(req.session_id) orelse return error.Enoent;
                if (sess.status == .deleted) return error.Enoent;
                self.mutex.unlock(self.io);
                locked = false;

                const hdrs = try self.gpa.alloc(vault_proxy.HttpHeader, req.headers.len);
                defer self.gpa.free(hdrs);
                for (req.headers, 0..) |h, i| {
                    hdrs[i] = .{ .name = h.name, .value = h.value };
                }

                var resp = try self.vault.execute(self.io, self.gpa, .{
                    .secret_ref = req.secret_ref.name,
                    .method = mapHttpMethod(req.method),
                    .url = req.url,
                    .headers = hdrs,
                    .body = if (req.body) |b| b.data else null,
                    .timeout_ms = req.timeout_ms,
                });
                defer resp.deinit(self.gpa);

                const out_hdrs = try arena.alloc(protocol.HttpHeader, resp.headers.len);
                for (resp.headers, 0..) |h, i| {
                    out_hdrs[i] = .{
                        .name = try arena.dupe(u8, h.name),
                        .value = try arena.dupe(u8, h.value),
                    };
                }
                return okResult(.{ .vault_proxy_reply = .{
                    .status_code = resp.status_code,
                    .headers = out_hdrs,
                    .body = protocol.Bytes.init(try arena.dupe(u8, resp.body)),
                } });
            },
        }
    }

    fn handleProcSpawn(
        self: *Microkernel,
        arena: std.mem.Allocator,
        caller: CallerContext,
        req: protocol.SpawnProcRequest,
        now_ms: u64,
    ) !protocol.RpcResult {
        try self.mutex.lock(self.io);
        var locked = true;
        defer if (locked) self.mutex.unlock(self.io);

        const need_vault = req.secret_refs.len > 0;
        const required = if (need_vault) core.Caps.SPAWN.unionWith(core.Caps.VAULT) else core.Caps.SPAWN;
        const auth = try self.authorizeLocked(caller, required, req.session_id, now_ms);
        if (req.node_id) |nid| {
            if (!nid.eql(self.node_id)) return error.Eperm;
        }
        const sess = self.sessions.get(req.session_id) orelse return error.Enoent;
        if (sess.status != .active) return error.Ebusy;

        // Enforce monotonic Scope/Access/Net/Secrets attenuation
        var eff_net = req.net_scope;
        var eff_access = req.access_mode;
        if (auth.leaf) |leaf| {
            if (!eff_net.isAtMost(leaf.scope.net_scope)) return error.Eperm;
            if (!eff_access.isAtMost(leaf.scope.max_access)) return error.Eperm;
            eff_net = core.NetScope.min(eff_net, leaf.scope.net_scope);
            eff_access = core.AccessMode.min(eff_access, leaf.scope.max_access);
            for (req.secret_refs) |sref| {
                if (!stringInSlice(leaf.scope.allowed_secrets, sref.name)) return error.Eperm;
            }
        }

        const requested_fs = req.fs_scope orelse sess.fs_scope;
        var attenuated_fs = try sess.fs_scope.attenuate(self.gpa, requested_fs, eff_access);
        defer attenuated_fs.deinit(self.gpa);

        if (auth.leaf) |leaf| {
            if (leaf.scope.fs_scope) |grant_fs| {
                var double_checked = try grant_fs.attenuate(self.gpa, attenuated_fs, eff_access);
                double_checked.deinit(self.gpa);
            }
        }

        // Resolve vault secrets for spawn injection boundary (scrubbed before exit)
        var inj_arena = std.heap.ArenaAllocator.init(self.gpa);
        defer inj_arena.deinit();
        const ia = inj_arena.allocator();
        const injected_secrets = try ia.alloc(sandbox.EnvPair, req.secret_refs.len);
        var injected_secret_bufs = try ia.alloc([]u8, req.secret_refs.len);
        var injected_n: usize = 0;
        defer {
            for (injected_secret_bufs[0..injected_n]) |buf| std.crypto.secureZero(u8, buf);
        }
        for (req.secret_refs, 0..) |sref, i| {
            _ = core.SecretRef.parse(sref.name) catch return error.Eperm;
            const v_entry = self.vault_store.entries.get(sref.name) orelse return error.Enoent;
            const val_buf = try ia.dupe(u8, v_entry.secret.expose());
            injected_secret_bufs[i] = val_buf;
            injected_n += 1;
            injected_secrets[i] = .{
                .key = try sref.toEnvName(ia),
                .value = val_buf,
            };
        }

        const extra_env = try ia.alloc(sandbox.EnvPair, req.env.len);
        for (req.env, 0..) |ev, i| {
            extra_env[i] = .{ .key = ev.key, .value = ev.value };
        }

        const cwd_opt: ?[]const u8 = if (attenuated_fs.cwd.len > 0) try ia.dupe(u8, attenuated_fs.cwd) else null;

        var pid_bytes: [16]u8 = undefined;
        self.io.random(&pid_bytes);
        const proc_id = core.ProcId.fromBytes(pid_bytes);
        const inst_gen = self.next_instance_gen;
        self.next_instance_gen += 1;
        const instance: core.ProcInstance = .{ .proc_id = proc_id, .instance_gen = inst_gen };

        const entry = try self.gpa.create(ProcEntry);
        errdefer self.gpa.destroy(entry);
        const prog_dup = try self.gpa.dupe(u8, req.program);
        errdefer self.gpa.free(prog_dup);
        const pty_sz = req.pty_size orelse core.PtySize.default;

        self.mutex.unlock(self.io);
        locked = false;

        // Spawn OS child outside kernel mutex!
        const backend: ProcBackend = switch (req.io) {
            .pty => .{ .pty = try pty_mod.PtyProc.spawn(self.io, self.gpa, .{
                .instance = instance,
                .session_id = req.session_id,
                .program = req.program,
                .args = req.args,
                .cwd = cwd_opt,
                .pty_size = pty_sz,
                .net_scope = eff_net,
                .host_env = self.host_env,
                .injected_secrets = injected_secrets,
                .extra_env = extra_env,
                .callbacks = .{
                    .ctx = @ptrCast(self),
                    .on_output = onPtyOutput,
                    .on_activity = onPtyActivity,
                    .on_resume = onPtyResume,
                    .on_osc = onPtyOsc,
                    .on_exit = onProcExit,
                },
            }) },
            .pipe => .{ .pipe = try pipe_mod.PipeProc.spawn(self.io, self.gpa, .{
                .instance = instance,
                .session_id = req.session_id,
                .program = req.program,
                .args = req.args,
                .cwd = cwd_opt,
                .net_scope = eff_net,
                .host_env = self.host_env,
                .injected_secrets = injected_secrets,
                .extra_env = extra_env,
            }, .{
                .ctx = @ptrCast(self),
                .on_exit = onProcExit,
            }) },
        };

        entry.* = .{
            .kernel = self,
            .instance = instance,
            .session_id = req.session_id,
            .io_kind = req.io,
            .program = prog_dup,
            .created_ms = now_ms,
            .spawned_by = req.spawned_by,
            .parent_exit_policy = req.parent_exit_policy,
            .backend = backend,
            .size_owner = core.SizeOwnerQueue.init(pty_sz),
        };

        try self.mutex.lock(self.io);
        locked = true;
        try self.procs.put(self.gpa, proc_id, entry);
        try self.emitEventLocked(auth.actor, req.session_id, now_ms, .{ .proc_started = .{
            .instance = instance,
            .session_id = req.session_id,
            .program = entry.program,
        } });
        _ = arena;
        return okResult(.{ .proc_spawned = instance });
    }

    fn handleQueueSend(
        self: *Microkernel,
        arena: std.mem.Allocator,
        caller: CallerContext,
        req: anytype,
        now_ms: u64,
    ) !protocol.RpcResult {
        if (req.text.len > core.queue.MAX_QUEUE_TEXT_BYTES) return error.Enospc;

        try self.mutex.lock(self.io);
        var locked = true;
        defer if (locked) self.mutex.unlock(self.io);

        const auth = try self.authorizeLocked(caller, core.Caps.SEND, req.session_id, now_ms);
        const sess = self.sessions.get(req.session_id) orelse return error.Enoent;
        if (sess.status != .active) return error.Ebusy;

        const formatted_text = if (req.attribute_sender)
            try core.queue.formatAttributedText(self.gpa, auth.actor, req.text)
        else
            try core.queue.sanitizeUntrustedText(self.gpa, req.text);
        var owns_formatted = true;
        errdefer if (owns_formatted) self.gpa.free(formatted_text);

        const q_gop = try self.queues.getOrPut(self.gpa, req.session_id);
        if (!q_gop.found_existing) q_gop.value_ptr.* = .empty;
        const ql = q_gop.value_ptr;

        if (req.mode == .coalesce) {
            for (ql.items) |*existing| {
                if (existing.item.status != .queued) continue;
                if (!existing.item.sender.eql(auth.actor)) continue;
                const same_target = (existing.item.target == null and req.target == null) or
                    (existing.item.target != null and req.target != null and existing.item.target.?.eql(req.target.?));
                if (!same_target) continue;

                const merged = try std.fmt.allocPrint(self.gpa, "{s}\n{s}", .{ existing.item.text, formatted_text });
                if (merged.len > core.queue.MAX_QUEUE_TEXT_BYTES) {
                    self.gpa.free(merged);
                    return error.Enospc;
                }
                self.gpa.free(formatted_text);
                owns_formatted = false;
                self.gpa.free(existing.text_buf);
                existing.text_buf = merged;
                existing.item.text = merged;

                var cloned = existing.item;
                cloned.text = try arena.dupe(u8, merged);
                return okResult(.{ .queue_item = cloned });
            }
        }

        var pending_count: usize = 0;
        for (ql.items) |q| {
            if (q.item.status == .queued) pending_count += 1;
        }
        if (pending_count >= core.queue.MAX_SESSION_QUEUE_ITEMS) return error.Enospc;

        var item_bytes: [16]u8 = undefined;
        self.io.random(&item_bytes);
        const item_id = core.QueueItemId.fromBytes(item_bytes);

        var q_item: core.QueueItem = .{
            .id = item_id,
            .session_id = req.session_id,
            .target = req.target,
            .sender = auth.actor,
            .text = formatted_text,
            .mode = req.mode,
            .status = .queued,
            .created_ms = now_ms,
            .delivered_ms = null,
            .attribute_sender = req.attribute_sender,
        };

        try self.emitEventLocked(auth.actor, req.session_id, now_ms, .{ .queue_enqueued = .{
            .session_id = req.session_id,
            .target = req.target,
            .item_id = item_id,
        } });

        // Commit queued item before releasing kernel mutex for potential PTY delivery
        try ql.append(self.gpa, .{ .item = q_item, .text_buf = formatted_text });
        owns_formatted = false;

        const text_copy_for_inject = try arena.dupe(u8, q_item.text);

        var target_pty: ?*ProcEntry = null;
        if (req.target) |tgt| {
            if (self.procs.get(tgt.proc_id)) |entry| {
                if (entry.instance.eql(tgt) and !entry.exited and entry.backend == .pty) {
                    entry.retain();
                    target_pty = entry;
                }
            }
        }

        // Perform PTY delivery strictly outside `kernel.mutex` (no blocking I/O or lock-order inversion)
        if (target_pty) |entry| {
            self.mutex.unlock(self.io);
            locked = false;
            defer entry.release(self.gpa);

            const pty = entry.backend.pty;
            var delivered = false;
            if (!pty.inAltScreen() and !pty.isPaused()) {
                const inj = try core.queue.formatPtyInjection(self.gpa, text_copy_for_inject, pty.isBracketedPaste());
                defer self.gpa.free(inj);
                if (pty.writeInput(inj, null)) |_| {
                    delivered = true;
                } else |_| {}
            }

            if (delivered) {
                try self.mutex.lock(self.io);
                locked = true;
                if (self.queues.getPtr(req.session_id)) |q_list| {
                    for (q_list.items) |*it_entry| {
                        if (it_entry.item.id.eql(item_id)) {
                            it_entry.item.status = .delivered;
                            it_entry.item.delivered_ms = now_ms;
                            break;
                        }
                    }
                }
                q_item.status = .delivered;
                q_item.delivered_ms = now_ms;
                try self.emitEventLocked(auth.actor, req.session_id, now_ms, .{ .queue_delivered = .{
                    .session_id = req.session_id,
                    .target = entry.instance,
                    .item_id = item_id,
                } });
            }
        }

        var cloned_reply = q_item;
        cloned_reply.text = text_copy_for_inject;
        return okResult(.{ .queue_item = cloned_reply });
    }

    fn retainProcAuthorized(
        self: *Microkernel,
        caller: CallerContext,
        target: core.ProcInstance,
        required_caps: core.Caps,
        now_ms: u64,
    ) kernel_error.Error!*ProcEntry {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        const entry = self.procs.get(target.proc_id) orelse return error.Enoent;
        if (!entry.instance.eql(target)) return error.Enoent;
        _ = try self.authorizeLocked(caller, required_caps, entry.session_id, now_ms);
        entry.retain();
        return entry;
    }

    fn buildProcViewLocked(self: *Microkernel, arena: std.mem.Allocator, entry: *const ProcEntry) !protocol.ProcView {
        _ = self;
        const lifecycle: protocol.ProcLifecycle = if (entry.exited)
            .{ .exited = .{
                .code = entry.exit_code,
                .reason = entry.exit_reason orelse .lost,
            } }
        else
            .running;
        const act: core.ProcActivity = switch (entry.activity) {
            .idle => .idle,
            .done => .done,
            .working => |w| .{ .working = w },
            .blocked => |b| .{ .blocked = .{
                .kind = b.kind,
                .summary = try arena.dupe(u8, b.summary),
            } },
            .@"error" => |e| .{ .@"error" = .{
                .summary = try arena.dupe(u8, e.summary),
            } },
        };
        return .{
            .instance = entry.instance,
            .session_id = entry.session_id,
            .io = entry.io_kind,
            .program = try arena.dupe(u8, entry.program),
            .lifecycle = lifecycle,
            .activity = act,
            .created_ms = entry.created_ms,
            .exited_ms = entry.exited_ms,
            .size_owner = if (entry.io_kind == .pty) entry.size_owner.snapshot() else null,
        };
    }

    fn emitEventLocked(
        self: *Microkernel,
        actor: core.ActorId,
        session_id: ?core.SessionId,
        now_ms: u64,
        kind: core.KernelEventKind,
    ) !void {
        self.next_event_seq += 1;
        const ev: core.KernelEvent = .{
            .seq = self.next_event_seq,
            .timestamp_ms = now_ms,
            .actor = actor,
            .session_id = session_id,
            .kind = kind,
        };
        try self.local_store.appendEvent(self.io, ev);

        var encoded_opt: ?[]u8 = null;
        defer if (encoded_opt) |b| self.gpa.free(b);

        var sub_it = self.subscribers.valueIterator();
        while (sub_it.next()) |sub_ptr| {
            const sub = sub_ptr.*;
            if (ev.seq <= sub.after_seq) continue;
            if (!sub.permitsSession(session_id)) continue;
            if (sub.pending_cbor.items.len >= MAX_SUBSCRIBER_EVENTS) continue;
            if (encoded_opt == null) {
                encoded_opt = try protocol.wire.ProtocolCodec.encodeAlloc(self.gpa, ev);
            }
            const copy = try self.gpa.dupe(u8, encoded_opt.?);
            errdefer self.gpa.free(copy);
            try sub.pending_cbor.append(self.gpa, copy);
        }
        self.signalStreamWaitersLocked();
    }

    fn storeIdempotencyLocked(
        self: *Microkernel,
        actor: core.ActorId,
        call_tag: []const u8,
        key: []const u8,
        req_digest: [32]u8,
        result_cbor: []u8,
    ) !void {
        const lookup: IdempotencyKey = .{
            .actor = actor,
            .call_tag = @constCast(call_tag),
            .key = @constCast(key),
        };
        if (self.idempotency.contains(lookup)) {
            self.gpa.free(result_cbor);
            return;
        }
        if (self.idempotency_fifo.items.len >= MAX_IDEMPOTENCY_ENTRIES) {
            const oldest = self.idempotency_fifo.orderedRemove(0);
            if (self.idempotency.fetchRemove(oldest)) |kv| {
                self.gpa.free(kv.key.call_tag);
                self.gpa.free(kv.key.key);
                self.gpa.free(kv.value.result_cbor);
            }
        }
        const owned_key: IdempotencyKey = .{
            .actor = actor,
            .call_tag = try self.gpa.dupe(u8, call_tag),
            .key = try self.gpa.dupe(u8, key),
        };
        errdefer {
            self.gpa.free(owned_key.call_tag);
            self.gpa.free(owned_key.key);
        }
        try self.idempotency.put(self.gpa, owned_key, .{
            .req_digest = req_digest,
            .result_cbor = result_cbor,
        });
        try self.idempotency_fifo.append(self.gpa, owned_key);
    }

    // -------------------------------------------------------------------------
    // Async Pty / Pipe Callbacks -> Microkernel State & Subscriber Dispatch
    // -------------------------------------------------------------------------

    fn signalStreamWaitersLocked(self: *Microkernel) void {
        self.stream_epoch +%= 1;
        self.stream_cond.broadcast(self.io);
    }

    fn broadcastSizeOwnerLocked(
        self: *Microkernel,
        instance: core.ProcInstance,
        snap: core.SizeOwnerSnapshot,
        exclude_att: ?core.TerminalAttachmentId,
    ) void {
        var queued_any = false;
        var it = self.attachments.valueIterator();
        while (it.next()) |att_ptr| {
            const att = att_ptr.*;
            if (!att.proc_instance.eql(instance)) continue;
            if (exclude_att) |ex| {
                if (att.id.eql(ex)) continue;
            }
            if (att.size_owners.items.len >= MAX_ATTACH_OUTPUT_FRAMES) continue;
            att.size_owners.append(self.gpa, snap) catch continue;
            queued_any = true;
        }
        if (queued_any) self.signalStreamWaitersLocked();
    }

    fn onPtyOutput(ctx: ?*anyopaque, instance: core.ProcInstance, frame: pty_mod.OutputFrame) void {
        const self: *Microkernel = @ptrCast(@alignCast(ctx.?));
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        var pushed_any = false;
        var it = self.attachments.valueIterator();
        while (it.next()) |att_ptr| {
            const att = att_ptr.*;
            if (!att.proc_instance.eql(instance)) continue;
            if (att.outputs.items.len >= MAX_ATTACH_OUTPUT_FRAMES) continue;
            const copy = self.gpa.dupe(u8, frame.payload) catch continue;
            att.outputs.append(self.gpa, .{
                .seq = frame.seq,
                .encoding = frame.encoding,
                .payload = copy,
            }) catch {
                self.gpa.free(copy);
                continue;
            };
            pushed_any = true;
        }
        if (pushed_any) self.signalStreamWaitersLocked();
    }

    fn onPtyActivity(
        ctx: ?*anyopaque,
        instance: core.ProcInstance,
        session_id: core.SessionId,
        activity: core.ProcActivity,
    ) void {
        const self: *Microkernel = @ptrCast(@alignCast(ctx.?));
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        if (self.procs.get(instance.proc_id)) |entry| {
            if (entry.instance.eql(instance)) {
                if (entry.activity_summary) |old| {
                    self.gpa.free(old);
                    entry.activity_summary = null;
                }
                switch (activity) {
                    .blocked => |b| {
                        const s = self.gpa.dupe(u8, b.summary) catch return;
                        entry.activity_summary = s;
                        entry.activity = .{ .blocked = .{ .kind = b.kind, .summary = s } };
                    },
                    .@"error" => |e| {
                        const s = self.gpa.dupe(u8, e.summary) catch return;
                        entry.activity_summary = s;
                        entry.activity = .{ .@"error" = .{ .summary = s } };
                    },
                    else => entry.activity = activity,
                }
            }
        }
        self.emitEventLocked(self.owner_actor, session_id, nowRealMs(self.io), .{ .proc_activity = .{
            .instance = instance,
            .session_id = session_id,
            .activity = activity,
        } }) catch {};
    }

    fn onPtyResume(
        ctx: ?*anyopaque,
        instance: core.ProcInstance,
        session_id: core.SessionId,
        tool: []const u8,
        resume_id: []const u8,
    ) void {
        const self: *Microkernel = @ptrCast(@alignCast(ctx.?));
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        self.emitEventLocked(self.owner_actor, session_id, nowRealMs(self.io), .{ .proc_resume_updated = .{
            .instance = instance,
            .session_id = session_id,
            .tool = tool,
            .resume_id = resume_id,
        } }) catch {};
    }

    fn onPtyOsc(
        ctx: ?*anyopaque,
        instance: core.ProcInstance,
        session_id: core.SessionId,
        ev: osc.StreamEvent,
    ) void {
        const self: *Microkernel = @ptrCast(@alignCast(ctx.?));
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        var pushed_osc = false;
        if (serializeOscEvent(self.gpa, ev)) |serialized| {
            defer serialized.deinit(self.gpa);
            var it = self.attachments.valueIterator();
            while (it.next()) |att_ptr| {
                const att = att_ptr.*;
                if (!att.proc_instance.eql(instance)) continue;
                if (att.osc_events.items.len >= MAX_ATTACH_OUTPUT_FRAMES) continue;
                const kind_dup = self.gpa.dupe(u8, serialized.kind) catch continue;
                const json_dup = self.gpa.dupe(u8, serialized.payload_json) catch {
                    self.gpa.free(kind_dup);
                    continue;
                };
                att.osc_seq += 1;
                att.osc_events.append(self.gpa, .{
                    .seq = att.osc_seq,
                    .kind = kind_dup,
                    .payload_json = json_dup,
                }) catch {
                    self.gpa.free(kind_dup);
                    self.gpa.free(json_dup);
                    continue;
                };
                pushed_osc = true;
            }
        }
        if (pushed_osc) self.signalStreamWaitersLocked();

        switch (ev) {
            .osc7901 => |msg| {
                if (msg.authenticated) {
                    self.emitEventLocked(self.owner_actor, session_id, nowRealMs(self.io), .{ .osc7901_message = .{
                        .instance = instance,
                        .session_id = session_id,
                        .message_id = msg.id,
                        .op = @tagName(msg.op),
                        .to = msg.to,
                        .body = msg.body,
                        .body_ref = msg.body_ref,
                    } }) catch {};
                }
            },
            else => {},
        }
    }

    fn onProcExit(
        ctx: ?*anyopaque,
        instance: core.ProcInstance,
        session_id: core.SessionId,
        code: ?i32,
        reason: core.ExitReason,
    ) void {
        const self: *Microkernel = @ptrCast(@alignCast(ctx.?));
        var cascade_children: std.ArrayList(*ProcEntry) = .empty;
        defer {
            for (cascade_children.items) |c| c.release(self.gpa);
            cascade_children.deinit(self.gpa);
        }

        self.mutex.lockUncancelable(self.io);
        const now_ms = nowRealMs(self.io);
        self.wait_graph.removeProc(self.gpa, instance.proc_id);
        if (self.procs.get(instance.proc_id)) |entry| {
            if (entry.instance.eql(instance)) {
                entry.exited = true;
                entry.paused = false;
                entry.exited_ms = now_ms;
                entry.exit_code = code;
                entry.exit_reason = reason;
            }
        }
        var pushed_exit = false;
        var att_it = self.attachments.valueIterator();
        while (att_it.next()) |att_ptr| {
            const att = att_ptr.*;
            if (!att.proc_instance.eql(instance)) continue;
            if (att.exit_events.items.len >= MAX_ATTACH_OUTPUT_FRAMES) continue;
            att.exit_events.append(self.gpa, .{
                .instance = instance,
                .code = code,
                .reason = reason,
            }) catch continue;
            pushed_exit = true;
        }
        if (pushed_exit) self.signalStreamWaitersLocked();

        var proc_it = self.procs.valueIterator();
        while (proc_it.next()) |cp| {
            const child = cp.*;
            if (child.spawned_by) |parent_id| {
                if (parent_id.eql(instance.proc_id) and child.parent_exit_policy == .cascade_stop and !child.exited) {
                    child.retain();
                    cascade_children.append(self.gpa, child) catch {
                        child.release(self.gpa);
                    };
                }
            }
        }
        self.emitEventLocked(self.owner_actor, session_id, now_ms, .{ .proc_exited = .{
            .instance = instance,
            .session_id = session_id,
            .code = code,
            .reason = reason,
        } }) catch {};
        self.mutex.unlock(self.io);

        // Cascade-stop dependent child processes strictly outside kernel mutex
        for (cascade_children.items) |child| {
            switch (child.backend) {
                .pty => |p| p.signal(.terminate) catch {},
                .pipe => |p| p.signal(.terminate) catch {},
            }
        }
    }
};

fn okResult(reply: protocol.RpcReply) protocol.RpcResult {
    return .{ .ok = reply };
}

fn errResult(arena: std.mem.Allocator, code: core.KernelErrorCode, msg: []const u8) protocol.RpcResult {
    const dup_msg = arena.dupe(u8, msg) catch msg;
    return .{ .err = core.KernelError.init(code, dup_msg) };
}

fn mapAnyErrorCode(err: anyerror) core.KernelErrorCode {
    return switch (err) {
        error.Eperm => .eperm,
        error.Enoent => .enoent,
        error.Eexist => .eexist,
        error.Ebusy => .ebusy,
        error.Edeadlk => .edeadlk,
        error.Enospc => .enospc,
        error.Etimedout => .etimedout,
        error.ErevConflict => .erev_conflict,
        else => .einternal,
    };
}

fn kernelErrorMessage(err: anyerror) []const u8 {
    return switch (err) {
        error.Eperm => "permission denied",
        error.Enoent => "entity not found",
        error.Eexist => "already exists or idempotency conflict",
        error.Ebusy => "resource is busy",
        error.Edeadlk => "wait cycle deadlock prevented",
        error.Enospc => "quota or storage budget exceeded",
        error.Etimedout => "operation timed out",
        error.ErevConflict => "optimistic revision conflict",
        else => "internal kernel error",
    };
}

fn containsSessionId(list: []const core.SessionId, target: core.SessionId) bool {
    for (list) |item| {
        if (item.eql(target)) return true;
    }
    return false;
}

fn stringInSlice(list: []const []const u8, needle: []const u8) bool {
    for (list) |item| {
        if (std.mem.eql(u8, item, needle)) return true;
    }
    return false;
}

fn mapHttpMethod(m: protocol.HttpMethod) vault_proxy.HttpMethod {
    return switch (m) {
        .get => .get,
        .post => .post,
        .put => .put,
        .patch => .patch,
        .delete => .delete,
        .head => .head,
    };
}

fn cloneAskRecord(arena: std.mem.Allocator, rec: core.AskRecord) !core.AskRecord {
    const choices = try arena.alloc([]const u8, rec.request.choices.len);
    for (rec.request.choices, 0..) |c, i| choices[i] = try arena.dupe(u8, c);

    const approvers = try arena.dupe(core.ActorId, rec.request.allowed_approvers);
    const res: ?core.AskResolution = if (rec.resolution) |r| .{
        .approver = r.approver,
        .answer = if (r.answer) |a| try arena.dupe(u8, a) else null,
        .replied_ms = r.replied_ms,
    } else null;

    return .{
        .request = .{
            .id = rec.request.id,
            .session_id = rec.request.session_id,
            .proc = rec.request.proc,
            .kind = rec.request.kind,
            .summary = try arena.dupe(u8, rec.request.summary),
            .choices = choices,
            .digest = rec.request.digest,
            .allowed_approvers = approvers,
            .created_ms = rec.request.created_ms,
        },
        .status = rec.status,
        .resolution = res,
    };
}

fn sizeSnapshotChanged(a: core.SizeOwnerSnapshot, b: core.SizeOwnerSnapshot) bool {
    const same_owner = (a.owner == null and b.owner == null) or
        (a.owner != null and b.owner != null and a.owner.?.eql(b.owner.?));
    return !same_owner or a.size_epoch != b.size_epoch or !a.size.eql(b.size);
}

const SerializedOsc = struct {
    kind: []const u8,
    payload_json: []u8,

    fn deinit(self: SerializedOsc, gpa: std.mem.Allocator) void {
        gpa.free(self.payload_json);
    }
};

fn serializeOscEvent(gpa: std.mem.Allocator, ev: osc.StreamEvent) ?SerializedOsc {
    const json_bytes = switch (ev) {
        .osc133 => |v| std.json.Stringify.valueAlloc(gpa, v, .{}),
        .osc7 => |v| std.json.Stringify.valueAlloc(gpa, v, .{}),
        .osc8 => |v| std.json.Stringify.valueAlloc(gpa, v, .{}),
        .osc52 => |v| std.json.Stringify.valueAlloc(gpa, v, .{}),
        .osc9_4 => |v| std.json.Stringify.valueAlloc(gpa, v, .{}),
        .osc7501 => |v| std.json.Stringify.valueAlloc(gpa, v, .{}),
        .osc7577 => |v| blk: {
            if (!v.authenticated) return null;
            break :blk std.json.Stringify.valueAlloc(gpa, v, .{});
        },
        .osc7900 => |v| std.json.Stringify.valueAlloc(gpa, v, .{}),
        .osc7901 => |v| blk: {
            if (!v.authenticated) return null;
            break :blk std.json.Stringify.valueAlloc(gpa, v, .{});
        },
    } catch return null;
    return .{
        .kind = @tagName(ev),
        .payload_json = json_bytes,
    };
}

fn nowRealMs(io: std.Io) u64 {
    const ns = std.Io.Clock.real.now(io).nanoseconds;
    if (ns <= 0) return 0;
    return @intCast(@divTrunc(ns, std.time.ns_per_ms));
}

fn nowAwakeMs(io: std.Io) u64 {
    const ns = std.Io.Clock.awake.now(io).nanoseconds;
    if (ns <= 0) return 0;
    return @intCast(@divTrunc(ns, std.time.ns_per_ms));
}

// =============================================================================
// End-to-End Microkernel Integration Tests
// =============================================================================

test "Microkernel end-to-end: Session CAS + fs.read symlink defense + real PTY & Pipe + Ask/Artifact/Grant/Vault" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();

    try tmp.dir.createDirPath(io, "store");
    try tmp.dir.createDirPath(io, "work");
    try tmp.dir.createDirPath(io, "outside");
    try tmp.dir.writeFile(io, .{ .sub_path = "work/hello.txt", .data = "sandbox-ok-slice" });
    try tmp.dir.writeFile(io, .{ .sub_path = "outside/secret.txt", .data = "OUTSIDE_SECRET" });

    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);

    const work_abs = try tmp.dir.realPathFileAlloc(io, "work", gpa);
    defer gpa.free(work_abs);
    const outside_file_abs = try tmp.dir.realPathFileAlloc(io, "outside/secret.txt", gpa);
    defer gpa.free(outside_file_abs);
    try tmp.dir.symLink(io, outside_file_abs, "work/escape_link", .{});

    var work_mount = try sandbox.verifyMountDir(io, gpa, work_abs, .read_write);
    defer work_mount.deinit(gpa);

    const owner_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core.NodeId.fromPublicKey(owner_kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);

    const guest_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const guest_actor = core.ActorId.fromPublicKey(guest_kp.public_key);

    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    try vault_store.putSecret(.{
        .secret_ref = "openai",
        .hosts = &.{"api.openai.com"},
        .injection = .bearer,
        .allow_private = false,
    }, "sk-kernel-vault-999");

    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    mock_http.response_chunks = &.{ "ok:", "sk-kernel-", "vault-999" };

    var mock_probe: pressure.MockPressureProbe = .{};
    const RevokeFlag = struct { calls: usize = 0 };
    var revoke_flag: RevokeFlag = .{};

    var mk = try Microkernel.init(io, gpa, .{
        .node_id = node_id,
        .owner_actor = owner_actor,
        .node_name = "kernel-test-node",
        .root_dir = store_dir,
        .vault_store = &vault_store,
        .transport = mock_http.transport(),
        .pressure_probe = mock_probe.probe(),
        .revoke_hook = .{
            .ctx = @ptrCast(&revoke_flag),
            .on_revoke = struct {
                fn cb(ctx: ?*anyopaque, _: protocol.RevokeTarget) void {
                    const rf: *RevokeFlag = @ptrCast(@alignCast(ctx.?));
                    rf.calls += 1;
                }
            }.cb,
        },
    });
    defer mk.deinit();

    const owner: CallerContext = .{ .local_owner = owner_actor };

    // 1. Session create, CAS update, restart recovery & fs.read symlink defense
    var scope = try core.FsScope.init(gpa, work_abs, (&work_mount)[0..1]);
    defer scope.deinit(gpa);

    var s_res = try mk.handleRpc(owner, "sess-1", .{ .session_create = .{
        .title = "main",
        .fs_scope = scope,
    } });
    defer s_res.deinit();
    const sid = s_res.result.ok.session.id;

    // Stale rev rejected with EREV_CONFLICT
    var bad_cas = try mk.handleRpc(owner, null, .{ .session_update_metadata = .{
        .session_id = sid,
        .expected_rev = 999,
        .title = "stale",
    } });
    defer bad_cas.deinit();
    try std.testing.expectEqual(core.KernelErrorCode.erev_conflict, bad_cas.result.err.code);

    // Valid fs.read succeeds, symlink escape rejected with EPERM
    var fread_ok = try mk.handleRpc(owner, null, .{ .fs_read = .{
        .session_id = sid,
        .path = "hello.txt",
        .offset = 0,
        .max_bytes = 64,
    } });
    defer fread_ok.deinit();
    try std.testing.expectEqualStrings("sandbox-ok-slice", fread_ok.result.ok.fs_slice.data.data);

    var fread_esc = try mk.handleRpc(owner, null, .{ .fs_read = .{
        .session_id = sid,
        .path = "escape_link",
    } });
    defer fread_esc.deinit();
    try std.testing.expectEqual(core.KernelErrorCode.eperm, fread_esc.result.err.code);

    // 2. Real /bin/sh PTY: spawn, attach, size owner, OSC 7901 HMAC, proc.read, proc.grep, stop
    var spawn_pty = try mk.handleRpc(owner, "spawn-pty-1", .{ .proc_spawn = .{
        .session_id = sid,
        .io = .pty,
        .program = "/bin/sh",
        .args = &.{"-s"},
        .fs_scope = scope,
        .pty_size = .{ .cols = 80, .rows = 24 },
    } });
    defer spawn_pty.deinit();
    const pty_inst = spawn_pty.result.ok.proc_spawned;

    // Calling Pipe RPC on a PTY proc must fail EPERM
    var wrong_pipe = try mk.handleRpc(owner, null, .{ .proc_pipe_write = .{
        .target = pty_inst,
        .data = protocol.Bytes.init("x"),
    } });
    defer wrong_pipe.deinit();
    try std.testing.expectEqual(core.KernelErrorCode.eperm, wrong_pipe.result.err.code);

    var attach_res = try mk.handleRpc(owner, null, .{ .terminal_attach = .{
        .target = pty_inst,
        .role = .controller,
        .initial_size = .{ .cols = 90, .rows = 28 },
    } });
    defer attach_res.deinit();
    const att_id = attach_res.result.ok.terminal_attach.attachment_id;
    try std.testing.expect(attach_res.result.ok.terminal_attach.size_owner.owner.?.eql(att_id));

    var watch_res = try mk.handleRpc(owner, null, .{ .events_watch = .{ .after_seq = 0, .session_id = sid } });
    defer watch_res.deinit();
    const sub_id = watch_res.result.ok.events_watched.sub_id;

    // Emit valid HMAC OSC 7901 + forged MAC + plain line + exit cleanly
    mk.mutex.lockUncancelable(io);
    const tok7901 = mk.procs.get(pty_inst.proc_id).?.backend.pty.osc7901_token;
    mk.mutex.unlock(io);
    const m_body = "v=1:op=upsert:id=k1:body=aGVsbG8";
    const m_mac = osc.open_osc.computeHmacHex(osc.osc7901.OSC7901_DOMAIN, &tok7901, m_body);
    const pty_cmd = try std.fmt.allocPrint(
        gpa,
        "printf 'kernel-pty-line\\n'\n" ++
            "printf '\\033]7901;{s}:t={s}\\007'\n" ++
            "printf '\\033]7901;v=1:op=upsert:id=forged:body=YmFk:t={s}\\007'\n" ++
            "exit 0\n",
        .{ m_body, m_mac, @as([64]u8, @splat('f')) },
    );
    defer gpa.free(pty_cmd);

    var send_b = try mk.handleRpc(owner, null, .{ .terminal_send_bytes = .{
        .attachment_id = att_id,
        .bytes = protocol.Bytes.init(pty_cmd),
    } });
    defer send_b.deinit();
    try std.testing.expect(send_b.result == .ok);

    var wait_pty = try mk.handleRpc(owner, null, .{ .proc_wait = .{
        .target = pty_inst,
        .timeout_ms = 5_000,
    } });
    defer wait_pty.deinit();
    try std.testing.expect(!wait_pty.result.ok.proc_wait.timed_out);
    try std.testing.expectEqual(@as(?i32, 0), wait_pty.result.ok.proc_wait.code);

    var pread = try mk.handleRpc(owner, null, .{ .proc_read = .{
        .target = pty_inst,
        .include_history_tail = true,
        .history_lines = 20,
    } });
    defer pread.deinit();
    try std.testing.expect(std.mem.indexOf(u8, pread.result.ok.proc_read.visible_text, "kernel-pty-line") != null);

    var pgrep = try mk.handleRpc(owner, null, .{ .proc_grep = .{
        .target = pty_inst,
        .query = core.GrepQuery.literal("kernel-pty-line"),
    } });
    defer pgrep.deinit();
    try std.testing.expect(pgrep.result.ok.proc_grep.total_matches >= 1);

    // Confirm valid OSC 7901 event landed and forged one did NOT
    var sub_evs = try mk.drainSubscriptionEvents(sub_id);
    defer sub_evs.deinit();
    var saw_k1 = false;
    var saw_forged = false;
    for (sub_evs.events) |ev| {
        if (ev.kind == .osc7901_message) {
            if (std.mem.eql(u8, ev.kind.osc7901_message.message_id, "k1")) saw_k1 = true;
            if (std.mem.eql(u8, ev.kind.osc7901_message.message_id, "forged")) saw_forged = true;
        }
    }
    try std.testing.expect(saw_k1);
    try std.testing.expect(!saw_forged);

    // 3. Real /bin/sh Pipe: pipe_write/read & reject terminal_attach EPERM
    var spawn_pipe = try mk.handleRpc(owner, "spawn-pipe-1", .{ .proc_spawn = .{
        .session_id = sid,
        .io = .pipe,
        .program = "/bin/sh",
        .args = &.{ "-c", "read v; printf 'pipe:%s\\n' \"$v\"" },
        .fs_scope = scope,
    } });
    defer spawn_pipe.deinit();
    const pipe_inst = spawn_pipe.result.ok.proc_spawned;

    var bad_att = try mk.handleRpc(owner, null, .{ .terminal_attach = .{ .target = pipe_inst } });
    defer bad_att.deinit();
    try std.testing.expectEqual(core.KernelErrorCode.eperm, bad_att.result.err.code);

    var pw = try mk.handleRpc(owner, null, .{ .proc_pipe_write = .{
        .target = pipe_inst,
        .data = protocol.Bytes.init("data42\n"),
        .close_stdin = true,
    } });
    defer pw.deinit();
    try std.testing.expectEqual(@as(u64, 7), pw.result.ok.proc_pipe_written);

    var pr = try mk.handleRpc(owner, null, .{ .proc_pipe_read = .{
        .target = pipe_inst,
        .stream = .stdout,
        .timeout_ms = 2_000,
    } });
    defer pr.deinit();
    try std.testing.expectEqualStrings("pipe:data42\n", pr.result.ok.proc_pipe_chunk.data.data);

    // 4. Ask (with secret redaction) + Artifact deduplication/isolation
    const ask_id = core.AskId.fromBytes(@splat(0x88));
    var ask_open_res = try mk.handleRpc(owner, null, .{ .ask_open = .{ .request = .{
        .id = ask_id,
        .session_id = sid,
        .kind = .secret,
        .summary = "Need token",
        .digest = @splat(0x5a),
        .created_ms = 1,
    } } });
    defer ask_open_res.deinit();
    var ask_reply_res = try mk.handleRpc(owner, null, .{ .ask_reply = .{
        .ask_id = ask_id,
        .expected_digest = @splat(0x5a),
        .answer = "plaintext-secret",
    } });
    defer ask_reply_res.deinit();
    try std.testing.expectEqual(@as(?[]const u8, null), ask_reply_res.result.ok.ask_record.resolution.?.answer);

    var art1 = try mk.handleRpc(owner, null, .{ .artifact_put = .{
        .session_id = sid,
        .mime = "text/plain",
        .name = "a.txt",
        .data = protocol.Bytes.init("same-content"),
    } });
    defer art1.deinit();
    var art2 = try mk.handleRpc(owner, null, .{ .artifact_put = .{
        .session_id = sid,
        .mime = "text/plain",
        .name = "a.txt",
        .data = protocol.Bytes.init("same-content"),
    } });
    defer art2.deinit();
    try std.testing.expectEqualStrings(art1.result.ok.artifact_meta.hash_hex, art2.result.ok.artifact_meta.hash_hex);
    try std.testing.expectEqual(@as(u64, 12), mk.artifact_quota.get(sid).?);

    // 5. Delegated Grant: vault.proxy_request (allowed_secrets check + redaction) & instant grant.revoke
    const grant_id = core.GrantId.fromBytes(@splat(0x91));
    const g_claims: core.GrantClaims = .{
        .id = grant_id,
        .parent_grant_id = null,
        .issuer = owner_actor,
        .subject = guest_actor,
        .caps = core.Caps.READ.unionWith(core.Caps.VAULT),
        .scope = .{
            .sessions = &.{sid},
            .allowed_secrets = &.{"openai"},
            .allowed_nodes = &.{node_id},
        },
        .budget = .{},
        .issued_ms = 0,
        .expires_ms = null,
    };
    var signed_g = try core.SignedGrant.sign(gpa, g_claims, owner_kp);
    defer signed_g.deinit(gpa);
    const guest_ctx: CallerContext = .{ .delegated = (&signed_g)[0..1] };

    var v_ok = try mk.handleRpc(guest_ctx, null, .{ .vault_proxy_request = .{
        .session_id = sid,
        .secret_ref = try core.SecretRef.parse("openai"),
        .url = "https://api.openai.com/v1/responses",
    } });
    defer v_ok.deinit();
    try std.testing.expectEqualStrings("ok:[REDACTED]", v_ok.result.ok.vault_proxy_reply.body.data);

    var rev_res = try mk.handleRpc(owner, null, .{ .grant_revoke = .{
        .target = .{ .grant_id = grant_id },
        .reason = "done",
    } });
    defer rev_res.deinit();
    try std.testing.expectEqual(@as(usize, 1), revoke_flag.calls);

    // Revoked grant rejected immediately!
    var v_revoked = try mk.handleRpc(guest_ctx, null, .{ .vault_proxy_request = .{
        .session_id = sid,
        .secret_ref = try core.SecretRef.parse("openai"),
        .url = "https://api.openai.com/v1/responses",
    } });
    defer v_revoked.deinit();
    try std.testing.expectEqual(core.KernelErrorCode.eperm, v_revoked.result.err.code);

    // Regression: kernel mutex MUST NOT deadlock after a rejected vault_proxy_request!
    var info_after = try mk.handleRpc(owner, null, .{ .node_info = .{} });
    defer info_after.deinit();
    try std.testing.expectEqualStrings("kernel-test-node", info_after.result.ok.node_info.name);

    // Regression: delegated events_watch(session_id = null) MUST enforce GrantScope session isolation!
    var s2_res = try mk.handleRpc(owner, null, .{ .session_create = .{
        .title = "isolated-second",
        .fs_scope = scope,
    } });
    defer s2_res.deinit();
    const sid2 = s2_res.result.ok.session.id;

    const reader_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const reader_actor = core.ActorId.fromPublicKey(reader_kp.public_key);
    var scoped_read_grant = try core.SignedGrant.sign(gpa, .{
        .id = core.GrantId.fromBytes(@splat(0x92)),
        .parent_grant_id = null,
        .issuer = owner_actor,
        .subject = reader_actor,
        .caps = core.Caps.READ,
        .scope = .{
            .sessions = &.{sid},
            .allowed_nodes = &.{node_id},
        },
        .budget = .{},
        .issued_ms = 0,
        .expires_ms = null,
    }, owner_kp);
    defer scoped_read_grant.deinit(gpa);
    const scoped_reader: CallerContext = .{ .delegated = (&scoped_read_grant)[0..1] };

    var w_scoped = try mk.handleRpc(scoped_reader, null, .{ .events_watch = .{ .after_seq = 0, .session_id = null } });
    defer w_scoped.deinit();
    var scoped_evs = try mk.drainSubscriptionEvents(w_scoped.result.ok.events_watched.sub_id);
    defer scoped_evs.deinit();
    try std.testing.expect(scoped_evs.events.len > 0);
    for (scoped_evs.events) |ev| {
        try std.testing.expect(ev.session_id != null and ev.session_id.?.eql(sid));
    }

    // Regression: restart recovery restores Sessions AND Artifacts + per-session quotas from LocalStore!
    var mk_restarted = try Microkernel.init(io, gpa, .{
        .node_id = node_id,
        .owner_actor = owner_actor,
        .node_name = "kernel-test-node",
        .root_dir = store_dir,
        .vault_store = &vault_store,
        .transport = mock_http.transport(),
        .pressure_probe = mock_probe.probe(),
    });
    defer mk_restarted.deinit();

    var s_reloaded = try mk_restarted.handleRpc(owner, null, .{ .session_get = .{ .session_id = sid } });
    defer s_reloaded.deinit();
    try std.testing.expectEqualStrings("main", s_reloaded.result.ok.session.title);

    var art_reloaded = try mk_restarted.handleRpc(owner, null, .{ .artifact_get = .{
        .session_id = sid,
        .hash_hex = art1.result.ok.artifact_meta.hash_hex,
    } });
    defer art_reloaded.deinit();
    try std.testing.expectEqualStrings("same-content", art_reloaded.result.ok.artifact_blob.bytes);
    try std.testing.expectEqual(@as(u64, 12), mk_restarted.artifact_quota.get(sid).?);
    _ = sid2;
}
