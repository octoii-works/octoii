//! Offline-first idempotent FIFO client `Outbox` persisted atomically (`0600`)
//! under `storage.envelope.FamilyId.outbox = 6` envelopes.
//!
//! Guarantees:
//! - Idempotent deduplication by `idempotency_key` before persistence
//! - Strict bounded capacity (`MAX_OUTBOX_ENTRIES = 1024`)
//! - Strict FIFO ordered replay across `queue_send` and `ask_reply` actions:
//!   drops permanent kernel rejections cleanly, halts immediately on transient
//!   transport errors to preserve causal ordering across reconnects.

const std = @import("std");
const client_mod = @import("client.zig");
const core = @import("../core/root.zig");
const daemon = @import("../daemon/root.zig");
const sandbox = @import("../sandbox/root.zig");
const storage = @import("../storage/root.zig");
const vault_proxy = @import("../vault_proxy/root.zig");

pub const MAX_OUTBOX_ENTRIES: usize = 1024;

pub const OutboxError = storage.local.StoreError || storage.envelope.DecodeError || storage.envelope.EncodeError || error{
    OutboxFull,
    InvalidArgument,
    InvalidUtf8,
};

pub const OutboxAction = union(enum) {
    queue_send: struct {
        session_id: core.SessionId,
        target: ?core.ProcInstance = null,
        text: []const u8,
        mode: core.DeliveryMode = .enqueue,
    },
    ask_reply: struct {
        id: core.AskId,
        digest: [32]u8,
        answer: []const u8,
    },
};

pub const OutboxEntry = struct {
    idempotency_key: []const u8,
    action: OutboxAction,
    queued_ms: u64,
    attempts: u32 = 0,
};

pub const OutboxSnapshot = struct {
    entries: []const OutboxEntry,
};

pub const OutboxSchema = storage.envelope.RecordSchema(OutboxSnapshot, storage.envelope.FamilyId.outbox, 1);

pub const FlushSummary = struct {
    delivered: usize = 0,
    failed_transient: usize = 0,
    dropped_permanent: usize = 0,
    remaining: usize = 0,
};

const OwnedEntry = struct {
    idempotency_key: []u8,
    action: OwnedAction,
    queued_ms: u64,
    attempts: u32,

    const OwnedAction = union(enum) {
        queue_send: struct {
            session_id: core.SessionId,
            target: ?core.ProcInstance,
            text: []u8,
            mode: core.DeliveryMode,
        },
        ask_reply: struct {
            id: core.AskId,
            digest: [32]u8,
            answer: []u8,
        },
    };

    fn cloneFrom(gpa: std.mem.Allocator, entry: OutboxEntry) error{OutOfMemory}!OwnedEntry {
        const key_copy = try gpa.dupe(u8, entry.idempotency_key);
        errdefer gpa.free(key_copy);

        const owned_act: OwnedAction = switch (entry.action) {
            .queue_send => |qs| .{ .queue_send = .{
                .session_id = qs.session_id,
                .target = qs.target,
                .text = try gpa.dupe(u8, qs.text),
                .mode = qs.mode,
            } },
            .ask_reply => |ar| .{ .ask_reply = .{
                .id = ar.id,
                .digest = ar.digest,
                .answer = try gpa.dupe(u8, ar.answer),
            } },
        };

        return .{
            .idempotency_key = key_copy,
            .action = owned_act,
            .queued_ms = entry.queued_ms,
            .attempts = entry.attempts,
        };
    }

    fn asView(self: OwnedEntry) OutboxEntry {
        return .{
            .idempotency_key = self.idempotency_key,
            .action = switch (self.action) {
                .queue_send => |qs| .{ .queue_send = .{
                    .session_id = qs.session_id,
                    .target = qs.target,
                    .text = qs.text,
                    .mode = qs.mode,
                } },
                .ask_reply => |ar| .{ .ask_reply = .{
                    .id = ar.id,
                    .digest = ar.digest,
                    .answer = ar.answer,
                } },
            },
            .queued_ms = self.queued_ms,
            .attempts = self.attempts,
        };
    }

    fn deinit(self: *OwnedEntry, gpa: std.mem.Allocator) void {
        gpa.free(self.idempotency_key);
        switch (self.action) {
            .queue_send => |qs| gpa.free(qs.text),
            .ask_reply => |ar| gpa.free(ar.answer),
        }
        self.* = undefined;
    }
};

pub const Outbox = struct {
    gpa: std.mem.Allocator,
    dir: std.Io.Dir,
    file_name: []u8,
    entries: std.ArrayList(OwnedEntry) = .empty,

    pub fn open(
        io: std.Io,
        gpa: std.mem.Allocator,
        dir: std.Io.Dir,
        file_name: []const u8,
    ) !Outbox {
        storage.keys.validateVolumeKey(file_name) catch return error.InvalidKey;
        const name_copy = try gpa.dupe(u8, file_name);
        errdefer gpa.free(name_copy);

        var ob: Outbox = .{
            .gpa = gpa,
            .dir = dir,
            .file_name = name_copy,
            .entries = .empty,
        };
        errdefer ob.deinit();

        const raw = storage.local.readFileAllocBounded(
            io,
            gpa,
            dir,
            file_name,
            storage.envelope.MAX_ENVELOPE_BYTES,
        ) catch |err| switch (err) {
            error.FileNotFound => return ob,
            else => return err,
        };
        defer gpa.free(raw);

        var parsed = try OutboxSchema.decode(gpa, raw);
        defer parsed.deinit();

        if (parsed.value.entries.len > MAX_OUTBOX_ENTRIES) {
            return error.OutboxFull;
        }
        try ob.entries.ensureTotalCapacity(gpa, parsed.value.entries.len);
        for (parsed.value.entries) |item| {
            const owned = try OwnedEntry.cloneFrom(gpa, item);
            ob.entries.appendAssumeCapacity(owned);
        }
        return ob;
    }

    pub fn deinit(self: *Outbox) void {
        for (self.entries.items) |*e| e.deinit(self.gpa);
        self.entries.deinit(self.gpa);
        self.gpa.free(self.file_name);
        self.* = undefined;
    }

    pub fn len(self: *const Outbox) usize {
        return self.entries.items.len;
    }

    pub fn peek(self: *const Outbox) ?OutboxEntry {
        if (self.entries.items.len == 0) return null;
        return self.entries.items[0].asView();
    }

    pub fn removeByKey(self: *Outbox, io: std.Io, key: []const u8) !bool {
        for (self.entries.items, 0..) |item, i| {
            if (std.mem.eql(u8, item.idempotency_key, key)) {
                var removed = self.entries.orderedRemove(i);
                removed.deinit(self.gpa);
                try self.persist(io);
                return true;
            }
        }
        return false;
    }

    /// Enqueues `entry` if `idempotency_key` is not already present (idempotent dedup).
    /// Atomically persists the updated queue with POSIX `0600` permissions.
    pub fn enqueue(self: *Outbox, io: std.Io, entry: OutboxEntry) !void {
        if (entry.idempotency_key.len == 0 or !std.unicode.utf8ValidateSlice(entry.idempotency_key)) {
            return error.InvalidArgument;
        }
        switch (entry.action) {
            .queue_send => |qs| if (!std.unicode.utf8ValidateSlice(qs.text)) return error.InvalidUtf8,
            .ask_reply => |ar| if (!std.unicode.utf8ValidateSlice(ar.answer)) return error.InvalidUtf8,
        }

        for (self.entries.items) |existing| {
            if (std.mem.eql(u8, existing.idempotency_key, entry.idempotency_key)) {
                return;
            }
        }

        if (self.entries.items.len >= MAX_OUTBOX_ENTRIES) {
            return error.OutboxFull;
        }

        const owned = try OwnedEntry.cloneFrom(self.gpa, entry);
        var appended = false;
        errdefer if (!appended) {
            var mut = owned;
            mut.deinit(self.gpa);
        };
        try self.entries.append(self.gpa, owned);
        appended = true;
        errdefer {
            var popped = self.entries.pop().?;
            popped.deinit(self.gpa);
        }

        try self.persist(io);
    }

    /// Replays queued operations strictly FIFO through `cl`.
    /// - Success: removes head entry, persists, increments `delivered`.
    /// - Permanent kernel rejection (`Eperm`/`Enoent`/`ErevConflict`/`Edeadlk`/`Enospc`/`Eexist`):
    ///   drops head entry, persists, increments `dropped_permanent`, continues FIFO.
    /// - Transient transport/busy failure: increments head `attempts`, persists,
    ///   increments `failed_transient`, and immediately stops replay to preserve FIFO ordering.
    pub fn flush(self: *Outbox, io: std.Io, cl: *client_mod.OctoiiClient) !FlushSummary {
        var summary: FlushSummary = .{};

        while (self.entries.items.len > 0) {
            const head = &self.entries.items[0];
            const res = switch (head.action) {
                .queue_send => |qs| blk: {
                    if (cl.queueSend(.{
                        .session_id = qs.session_id,
                        .target = qs.target,
                        .text = qs.text,
                        .mode = qs.mode,
                    }, head.idempotency_key)) |owned_const| {
                        var owned = owned_const;
                        owned.deinit();
                        break :blk true;
                    } else |err| switch (classifyFlushError(err)) {
                        .permanent => {
                            var popped = self.entries.orderedRemove(0);
                            popped.deinit(self.gpa);
                            try self.persist(io);
                            summary.dropped_permanent += 1;
                            break :blk null;
                        },
                        .transient => {
                            head.attempts +|= 1;
                            try self.persist(io);
                            summary.failed_transient += 1;
                            summary.remaining = self.entries.items.len;
                            return summary;
                        },
                    }
                },
                .ask_reply => |ar| blk: {
                    if (cl.askReply(ar.id, ar.digest, ar.answer)) |owned_const| {
                        var owned = owned_const;
                        owned.deinit();
                        break :blk true;
                    } else |err| switch (classifyFlushError(err)) {
                        .permanent => {
                            var popped = self.entries.orderedRemove(0);
                            popped.deinit(self.gpa);
                            try self.persist(io);
                            summary.dropped_permanent += 1;
                            break :blk null;
                        },
                        .transient => {
                            head.attempts +|= 1;
                            try self.persist(io);
                            summary.failed_transient += 1;
                            summary.remaining = self.entries.items.len;
                            return summary;
                        },
                    }
                },
            };

            if (res == true) {
                var popped = self.entries.orderedRemove(0);
                popped.deinit(self.gpa);
                try self.persist(io);
                summary.delivered += 1;
            }
        }

        summary.remaining = self.entries.items.len;
        return summary;
    }

    const ErrorClass = enum { permanent, transient };

    fn classifyFlushError(err: client_mod.ClientError) ErrorClass {
        return switch (err) {
            error.Eperm,
            error.Enoent,
            error.Eexist,
            error.ErevConflict,
            error.Edeadlk,
            error.Enospc,
            error.ProtocolError,
            => .permanent,
            else => .transient,
        };
    }

    fn persist(self: *const Outbox, io: std.Io) !void {
        const views = try self.gpa.alloc(OutboxEntry, self.entries.items.len);
        defer self.gpa.free(views);
        for (self.entries.items, 0..) |item, i| {
            views[i] = item.asView();
        }
        const encoded = try OutboxSchema.encode(self.gpa, .{ .entries = views });
        defer self.gpa.free(encoded);

        try storage.local.writeFileAtomic0600(io, self.gpa, self.dir, self.file_name, encoded);
    }
};

// -------------------------------------------------------------------------
// Tests: Persistence/Dedup/Permanent-Drop + Real Daemon E2E Flush
// -------------------------------------------------------------------------

test "Outbox persists 0600 across reopen, deduplicates by idempotency_key, and supports removeByKey" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();

    const sid = core.SessionId.fromBytes(@splat(0x11));
    const ask_id = core.AskId.fromBytes(@splat(0x22));

    {
        var ob = try Outbox.open(io, gpa, tmp.dir, "client/outbox.o1");
        defer ob.deinit();
        try std.testing.expectEqual(@as(usize, 0), ob.len());
        try std.testing.expectEqual(@as(?OutboxEntry, null), ob.peek());

        try ob.enqueue(io, .{
            .idempotency_key = "k-1",
            .action = .{ .queue_send = .{ .session_id = sid, .text = "first" } },
            .queued_ms = 100,
        });
        // Duplicate idempotency_key must be silently deduplicated
        try ob.enqueue(io, .{
            .idempotency_key = "k-1",
            .action = .{ .queue_send = .{ .session_id = sid, .text = "duplicate-ignored" } },
            .queued_ms = 200,
        });
        try ob.enqueue(io, .{
            .idempotency_key = "k-2",
            .action = .{ .ask_reply = .{ .id = ask_id, .digest = @splat(0x33), .answer = "yes" } },
            .queued_ms = 300,
        });
        try std.testing.expectEqual(@as(usize, 2), ob.len());
    }

    // Check POSIX 0600 mode
    var f = try tmp.dir.openFile(io, "client/outbox.o1", .{ .mode = .read_only });
    defer f.close(io);
    const st = try f.stat(io);
    try std.testing.expectEqual(@as(u64, 0o600), st.permissions.toMode() & 0o777);

    // Reopen from disk and verify FIFO order preserved + removeByKey works
    {
        var ob2 = try Outbox.open(io, gpa, tmp.dir, "client/outbox.o1");
        defer ob2.deinit();
        try std.testing.expectEqual(@as(usize, 2), ob2.len());
        try std.testing.expectEqualStrings("k-1", ob2.peek().?.idempotency_key);
        try std.testing.expectEqualStrings("first", ob2.peek().?.action.queue_send.text);

        try std.testing.expect(try ob2.removeByKey(io, "k-1"));
        try std.testing.expect(!(try ob2.removeByKey(io, "missing")));
        try std.testing.expectEqual(@as(usize, 1), ob2.len());
        try std.testing.expectEqualStrings("k-2", ob2.peek().?.idempotency_key);
    }
}

test "Outbox E2E with real Daemon: offline enqueue -> reopen -> FIFO flush & permanent drop" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "store");
    try tmp.dir.createDirPath(io, "work");
    try tmp.dir.createDirPath(io, "client_state");

    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);
    var client_dir = try tmp.dir.openDir(io, "client_state", .{ .iterate = true });
    defer client_dir.close(io);

    const work_abs = try tmp.dir.realPathFileAlloc(io, "work", gpa);
    defer gpa.free(work_abs);
    var work_mount = try sandbox.verifyMountDir(io, gpa, work_abs, .read_write);
    defer work_mount.deinit(gpa);

    var rand_b: [8]u8 = undefined;
    io.random(&rand_b);
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-outbox-{s}.sock", .{std.fmt.bytesToHex(rand_b, .lower)});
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
            .node_name = "outbox-node",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .uds_path = sock_path,
        .guard_interval_ms = 0,
    });
    defer srv.deinit();

    var cl = try client_mod.OctoiiClient.connectUnix(io, gpa, sock_path, .{ .client_name = "outbox-e2e" });
    defer cl.deinit();

    var scope = try core.FsScope.init(gpa, work_abs, (&work_mount)[0..1]);
    defer scope.deinit(gpa);
    var sess = try cl.sessionCreate(.{ .title = "outbox-sess", .fs_scope = scope }, null);
    defer sess.deinit();
    const sid = sess.value.id;

    // 1. Offline enqueue 2 valid messages + 1 permanent ENOENT message while "offline"
    const missing_sid = core.SessionId.fromBytes(@splat(0xee));
    {
        var offline = try Outbox.open(io, gpa, client_dir, "queue.o1");
        defer offline.deinit();
        try offline.enqueue(io, .{
            .idempotency_key = "msg-1",
            .action = .{ .queue_send = .{ .session_id = sid, .text = "alpha" } },
            .queued_ms = 10,
        });
        try offline.enqueue(io, .{
            .idempotency_key = "msg-bad",
            .action = .{ .queue_send = .{ .session_id = missing_sid, .text = "should-drop" } },
            .queued_ms = 11,
        });
        try offline.enqueue(io, .{
            .idempotency_key = "msg-2",
            .action = .{ .queue_send = .{ .session_id = sid, .text = "beta" } },
            .queued_ms = 12,
        });
    }

    // 2. Reopen from disk and flush over live client
    var reopened = try Outbox.open(io, gpa, client_dir, "queue.o1");
    defer reopened.deinit();
    const sum = try reopened.flush(io, cl);
    try std.testing.expectEqual(@as(usize, 2), sum.delivered);
    try std.testing.expectEqual(@as(usize, 1), sum.dropped_permanent);
    try std.testing.expectEqual(@as(usize, 0), sum.failed_transient);
    try std.testing.expectEqual(@as(usize, 0), sum.remaining);

    // Confirm FIFO arrival on daemon Session
    var q_res = try cl.queueList(.{ .session_id = sid });
    defer q_res.deinit();
    try std.testing.expectEqual(@as(usize, 2), q_res.value.len);
    try std.testing.expect(std.mem.endsWith(u8, q_res.value[0].text, "alpha"));
    try std.testing.expect(std.mem.endsWith(u8, q_res.value[1].text, "beta"));

    // 3. Reconnect/disconnect checks transient failure increments attempts & preserves FIFO head
    {
        var transient_ob = try Outbox.open(io, gpa, client_dir, "transient.o1");
        defer transient_ob.deinit();
        try transient_ob.enqueue(io, .{
            .idempotency_key = "t-1",
            .action = .{ .queue_send = .{ .session_id = sid, .text = "wait-1" } },
            .queued_ms = 20,
        });
        try transient_ob.enqueue(io, .{
            .idempotency_key = "t-2",
            .action = .{ .queue_send = .{ .session_id = sid, .text = "wait-2" } },
            .queued_ms = 21,
        });

        cl.close();
        const t_sum = try transient_ob.flush(io, cl);
        try std.testing.expectEqual(@as(usize, 0), t_sum.delivered);
        try std.testing.expectEqual(@as(usize, 1), t_sum.failed_transient);
        try std.testing.expectEqual(@as(usize, 2), t_sum.remaining);
        try std.testing.expectEqual(@as(u32, 1), transient_ob.peek().?.attempts);
        try std.testing.expectEqualStrings("t-1", transient_ob.peek().?.idempotency_key);
    }
}
