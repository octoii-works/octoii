//! Versioned sync volume interface (`VolumeStore`) with EpochFenced multi-writer leases
//! and `MemVolumeStore` reference implementation (plug-compatible with `libsiphon`).

const std = @import("std");
const core = @import("../core/root.zig");
const envelope = @import("envelope.zig");
const keys = @import("keys.zig");
const local = @import("local.zig");

pub const VolumeError = error{
    EpochFenced,
    LeaseExpired,
    InvalidKey,
    NotFound,
    OutOfMemory,
};

pub const Lease = struct {
    holder: []const u8,
    epoch: u64,
    expires_ms: u64,
};

pub const WriteOp = union(enum) {
    put: struct {
        key: []const u8,
        value: []const u8,
    },
    delete: struct {
        key: []const u8,
    },
};

pub const VolumeEntry = struct {
    key: []const u8,
    value: []const u8,
    rev: u64,
};

pub const VolumeValue = struct {
    value: []u8,
    rev: u64,

    pub fn deinit(self: *VolumeValue, gpa: std.mem.Allocator) void {
        gpa.free(self.value);
        self.* = undefined;
    }
};

pub const ScanPage = struct {
    arena: std.heap.ArenaAllocator,
    items: []VolumeEntry,
    next_cursor: ?[]const u8,

    pub fn deinit(self: *ScanPage) void {
        self.arena.deinit();
        self.* = undefined;
    }
};

/// Vtable volume storage abstraction supporting fenced leases, atomic commits, point reads,
/// and lexicographical prefix scans.
pub const VolumeStore = struct {
    ptr: *anyopaque,
    vtable: *const VTable,

    pub const VTable = struct {
        acquireLease: *const fn (ptr: *anyopaque, holder: []const u8, now_ms: u64, ttl_ms: u64) VolumeError!Lease,
        renewLease: *const fn (ptr: *anyopaque, lease: Lease, now_ms: u64, ttl_ms: u64) VolumeError!Lease,
        commit: *const fn (ptr: *anyopaque, lease: Lease, ops: []const WriteOp, now_ms: u64) VolumeError!u64,
        get: *const fn (ptr: *anyopaque, gpa: std.mem.Allocator, key: []const u8) VolumeError!?VolumeValue,
        scan: *const fn (
            ptr: *anyopaque,
            gpa: std.mem.Allocator,
            prefix: []const u8,
            cursor: ?[]const u8,
            limit: usize,
        ) VolumeError!ScanPage,
    };

    pub fn acquireLease(self: VolumeStore, holder: []const u8, now_ms: u64, ttl_ms: u64) VolumeError!Lease {
        return self.vtable.acquireLease(self.ptr, holder, now_ms, ttl_ms);
    }

    pub fn renewLease(self: VolumeStore, lease: Lease, now_ms: u64, ttl_ms: u64) VolumeError!Lease {
        return self.vtable.renewLease(self.ptr, lease, now_ms, ttl_ms);
    }

    pub fn commit(self: VolumeStore, lease: Lease, ops: []const WriteOp, now_ms: u64) VolumeError!u64 {
        return self.vtable.commit(self.ptr, lease, ops, now_ms);
    }

    pub fn get(self: VolumeStore, gpa: std.mem.Allocator, key: []const u8) VolumeError!?VolumeValue {
        return self.vtable.get(self.ptr, gpa, key);
    }

    pub fn scan(
        self: VolumeStore,
        gpa: std.mem.Allocator,
        prefix: []const u8,
        cursor: ?[]const u8,
        limit: usize,
    ) VolumeError!ScanPage {
        return self.vtable.scan(self.ptr, gpa, prefix, cursor, limit);
    }

    /// Commits `ops`, automatically re-acquiring a lease once on `error.EpochFenced` up to `max_retries`.
    pub fn commitWithRetry(
        self: VolumeStore,
        holder: []const u8,
        lease_in_out: *?Lease,
        ops: []const WriteOp,
        now_ms: u64,
        ttl_ms: u64,
        max_retries: u8,
    ) VolumeError!u64 {
        var attempt: u8 = 0;
        while (true) {
            if (lease_in_out.* == null) {
                lease_in_out.* = try self.acquireLease(holder, now_ms, ttl_ms);
            }
            if (self.commit(lease_in_out.*.?, ops, now_ms)) |rev| {
                return rev;
            } else |err| switch (err) {
                error.EpochFenced, error.LeaseExpired => {
                    if (attempt >= max_retries) return err;
                    attempt += 1;
                    lease_in_out.* = try self.acquireLease(holder, now_ms, ttl_ms);
                },
                else => return err,
            }
        }
    }
};

/// In-memory reference implementation of `VolumeStore` enforcing strict fencing epochs.
pub const MemVolumeStore = struct {
    const Entry = struct {
        value: []u8,
        rev: u64,
    };

    gpa: std.mem.Allocator,
    entries: std.StringHashMapUnmanaged(Entry) = .empty,
    active_holder: ?[]u8 = null,
    epoch: u64 = 0,
    lease_expires_ms: u64 = 0,
    rev: u64 = 0,

    pub fn init(gpa: std.mem.Allocator) MemVolumeStore {
        return .{ .gpa = gpa };
    }

    pub fn deinit(self: *MemVolumeStore) void {
        var it = self.entries.iterator();
        while (it.next()) |kv| {
            self.gpa.free(kv.key_ptr.*);
            self.gpa.free(kv.value_ptr.value);
        }
        self.entries.deinit(self.gpa);
        if (self.active_holder) |h| self.gpa.free(h);
        self.* = undefined;
    }

    pub fn volume(self: *MemVolumeStore) VolumeStore {
        return .{
            .ptr = @ptrCast(self),
            .vtable = &vtable_impl,
        };
    }

    const vtable_impl: VolumeStore.VTable = .{
        .acquireLease = acquireLeaseImpl,
        .renewLease = renewLeaseImpl,
        .commit = commitImpl,
        .get = getImpl,
        .scan = scanImpl,
    };

    fn acquireLeaseImpl(ptr: *anyopaque, holder: []const u8, now_ms: u64, ttl_ms: u64) VolumeError!Lease {
        const self: *MemVolumeStore = @ptrCast(@alignCast(ptr));
        const dup_holder = try self.gpa.dupe(u8, holder);
        if (self.active_holder) |old| self.gpa.free(old);
        self.active_holder = dup_holder;
        self.epoch += 1;
        self.lease_expires_ms = now_ms +| ttl_ms;
        return .{
            .holder = dup_holder,
            .epoch = self.epoch,
            .expires_ms = self.lease_expires_ms,
        };
    }

    fn checkLease(self: *const MemVolumeStore, lease: Lease, now_ms: u64) VolumeError!void {
        if (lease.epoch == 0 or lease.epoch != self.epoch) return error.EpochFenced;
        const active = self.active_holder orelse return error.EpochFenced;
        if (!std.mem.eql(u8, active, lease.holder)) return error.EpochFenced;
        if (now_ms >= self.lease_expires_ms) return error.LeaseExpired;
    }

    fn renewLeaseImpl(ptr: *anyopaque, lease: Lease, now_ms: u64, ttl_ms: u64) VolumeError!Lease {
        const self: *MemVolumeStore = @ptrCast(@alignCast(ptr));
        try self.checkLease(lease, now_ms);
        self.lease_expires_ms = now_ms +| ttl_ms;
        return .{
            .holder = self.active_holder.?,
            .epoch = self.epoch,
            .expires_ms = self.lease_expires_ms,
        };
    }

    fn commitImpl(ptr: *anyopaque, lease: Lease, ops: []const WriteOp, now_ms: u64) VolumeError!u64 {
        const self: *MemVolumeStore = @ptrCast(@alignCast(ptr));
        try self.checkLease(lease, now_ms);

        for (ops) |op| {
            switch (op) {
                .put => |p| keys.validateVolumeKey(p.key) catch return error.InvalidKey,
                .delete => |d| keys.validateVolumeKey(d.key) catch return error.InvalidKey,
            }
        }

        const next_rev = self.rev + 1;
        for (ops) |op| {
            switch (op) {
                .put => |p| {
                    const gop = try self.entries.getOrPut(self.gpa, p.key);
                    if (gop.found_existing) {
                        const new_val = try self.gpa.dupe(u8, p.value);
                        self.gpa.free(gop.value_ptr.value);
                        gop.value_ptr.* = .{ .value = new_val, .rev = next_rev };
                    } else {
                        const key_copy = try self.gpa.dupe(u8, p.key);
                        errdefer self.gpa.free(key_copy);
                        const val_copy = try self.gpa.dupe(u8, p.value);
                        gop.key_ptr.* = key_copy;
                        gop.value_ptr.* = .{ .value = val_copy, .rev = next_rev };
                    }
                },
                .delete => |d| {
                    if (self.entries.fetchRemove(d.key)) |kv| {
                        self.gpa.free(kv.key);
                        self.gpa.free(kv.value.value);
                    }
                },
            }
        }
        self.rev = next_rev;
        return next_rev;
    }

    fn getImpl(ptr: *anyopaque, gpa: std.mem.Allocator, key: []const u8) VolumeError!?VolumeValue {
        const self: *const MemVolumeStore = @ptrCast(@alignCast(ptr));
        keys.validateVolumeKey(key) catch return error.InvalidKey;
        const entry = self.entries.get(key) orelse return null;
        return .{
            .value = try gpa.dupe(u8, entry.value),
            .rev = entry.rev,
        };
    }

    fn scanImpl(
        ptr: *anyopaque,
        gpa: std.mem.Allocator,
        prefix: []const u8,
        cursor: ?[]const u8,
        limit: usize,
    ) VolumeError!ScanPage {
        const self: *const MemVolumeStore = @ptrCast(@alignCast(ptr));
        var arena_state = std.heap.ArenaAllocator.init(gpa);
        errdefer arena_state.deinit();
        const arena = arena_state.allocator();

        var matches: std.ArrayList(VolumeEntry) = .empty;
        var it = self.entries.iterator();
        while (it.next()) |kv| {
            const k = kv.key_ptr.*;
            if (!std.mem.startsWith(u8, k, prefix)) continue;
            if (cursor) |c| {
                if (std.mem.order(u8, k, c) != .gt) continue;
            }
            try matches.append(self.gpa, .{
                .key = k,
                .value = kv.value_ptr.value,
                .rev = kv.value_ptr.rev,
            });
        }
        defer matches.deinit(self.gpa);

        std.mem.sort(VolumeEntry, matches.items, {}, struct {
            fn lessThan(_: void, a: VolumeEntry, b: VolumeEntry) bool {
                return std.mem.order(u8, a.key, b.key) == .lt;
            }
        }.lessThan);

        const cap = if (limit == 0) matches.items.len else @min(limit, matches.items.len);
        const page_items = try arena.alloc(VolumeEntry, cap);
        for (matches.items[0..cap], 0..) |m, i| {
            page_items[i] = .{
                .key = try arena.dupe(u8, m.key),
                .value = try arena.dupe(u8, m.value),
                .rev = m.rev,
            };
        }

        const next_cursor: ?[]const u8 = if (cap < matches.items.len and cap > 0)
            page_items[cap - 1].key
        else
            null;

        return .{
            .arena = arena_state,
            .items = page_items,
            .next_cursor = next_cursor,
        };
    }
};

/// Pushes a complete `LocalStore` snapshot into `volume_store` (used for sync/backup).
pub fn pushLocalToVolume(
    io: std.Io,
    gpa: std.mem.Allocator,
    store: *const local.LocalStore,
    vol: VolumeStore,
    holder: []const u8,
    now_ms: u64,
    ttl_ms: u64,
) !u64 {
    var arena_state = std.heap.ArenaAllocator.init(gpa);
    defer arena_state.deinit();
    const arena = arena_state.allocator();

    var ops: std.ArrayList(WriteOp) = .empty;
    var walker = try store.root_dir.walk(gpa);
    defer walker.deinit();

    while (try walker.next(io)) |entry| {
        if (entry.kind != .file) continue;
        // Never sync scratch atomic temp files
        if (std.mem.startsWith(u8, entry.basename, ".octoii.tmp.")) continue;
        keys.validateVolumeKey(entry.path) catch continue;

        const data = try local.readFileAllocBounded(io, arena, store.root_dir, entry.path, envelope.MAX_ENVELOPE_BYTES);
        try ops.append(arena, .{ .put = .{
            .key = try arena.dupe(u8, entry.path),
            .value = data,
        } });
    }

    var lease: ?Lease = try vol.acquireLease(holder, now_ms, ttl_ms);
    return try vol.commitWithRetry(holder, &lease, ops.items, now_ms, ttl_ms, 2);
}

/// Restores all keys under `prefix` from `vol` back into a destination directory
/// using paginated cursor scans and returns a fresh `LocalStore`.
pub fn restorePrefixToLocal(
    io: std.Io,
    gpa: std.mem.Allocator,
    vol: VolumeStore,
    prefix: []const u8,
    dest_dir: std.Io.Dir,
) !local.LocalStore {
    var cursor_buf: ?[]u8 = null;
    defer if (cursor_buf) |c| gpa.free(c);

    while (true) {
        var page = try vol.scan(gpa, prefix, cursor_buf, 16);
        defer page.deinit();

        for (page.items) |item| {
            try local.writeFileAtomic0600(io, gpa, dest_dir, item.key, item.value);
        }

        const next = page.next_cursor orelse break;
        const next_copy = try gpa.dupe(u8, next);
        if (cursor_buf) |old| gpa.free(old);
        cursor_buf = next_copy;
    }

    return try local.LocalStore.init(io, gpa, dest_dir);
}

test "MemVolumeStore enforces EpochFenced leases, commitWithRetry, paginated scan, and full local wipe/restore" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var mem = MemVolumeStore.init(gpa);
    defer mem.deinit();
    const vol = mem.volume();

    // Writer A acquires epoch 1
    var lease_a: ?Lease = try vol.acquireLease("writer-a", 1000, 5000);
    _ = try vol.commit(lease_a.?, &.{.{ .put = .{ .key = "user/files/a.txt", .value = "v1" } }}, 1100);

    // Writer B preempts lease (epoch 2)
    const lease_b = try vol.acquireLease("writer-b", 1200, 5000);
    _ = try vol.commit(lease_b, &.{.{ .put = .{ .key = "user/files/b.txt", .value = "v2" } }}, 1250);

    // Writer A is now fenced (`EpochFenced`) on stale lease
    try std.testing.expectError(
        error.EpochFenced,
        vol.commit(lease_a.?, &.{.{ .put = .{ .key = "user/files/c.txt", .value = "v3" } }}, 1300),
    );

    // `commitWithRetry` reacquires epoch 3 and commits cleanly
    const rev3 = try vol.commitWithRetry(
        "writer-a",
        &lease_a,
        &.{.{ .put = .{ .key = "user/files/c.txt", .value = "v3" } }},
        1350,
        5000,
        1,
    );
    try std.testing.expectEqual(@as(u64, 3), rev3);

    // Seed LocalStore, push to Volume, wipe local dir, and restore 100% into fresh dir
    var tmp1 = std.testing.tmpDir(.{ .iterate = true });
    defer tmp1.cleanup();
    var store1 = try local.LocalStore.init(io, gpa, tmp1.dir);

    const sid = core.SessionId.fromBytes(@splat(0x71));
    const nid = core.NodeId.fromBytes(@splat(0x72));
    const aid = core.ActorId.fromBytes(@splat(0x73));

    var scope = try core.FsScope.empty(gpa, "/tmp");
    defer scope.deinit(gpa);
    var sess = try core.Session.open(gpa, sid, nid, scope, 50);
    defer sess.deinit(gpa);
    try sess.setTitleAndTags(gpa, "synced", &.{"ok"});
    try store1.saveSession(io, sess);

    const art_hash = try store1.putArtifact(io, sid, "text/plain", "hello.txt", "sync-artifact", 60);
    try store1.appendEvent(io, .{
        .seq = 1,
        .timestamp_ms = 70,
        .actor = aid,
        .session_id = sid,
        .kind = .{ .session_updated = .{ .session_id = sid, .rev = 1, .status = .active } },
    });

    _ = try pushLocalToVolume(io, gpa, &store1, vol, "sync-push", 1400, 5000);

    // Restore into a completely fresh empty directory
    var tmp2 = std.testing.tmpDir(.{ .iterate = true });
    defer tmp2.cleanup();
    const store2 = try restorePrefixToLocal(io, gpa, vol, "ring0/", tmp2.dir);
    try std.testing.expectEqual(@as(u64, 1), store2.last_event_seq);

    var restored_sess = try store2.loadSession(io, sid);
    defer restored_sess.deinit();
    try std.testing.expectEqualStrings("synced", restored_sess.value.title);

    var restored_art = try store2.getArtifact(io, sid, &art_hash);
    defer restored_art.deinit();
    try std.testing.expectEqualStrings("sync-artifact", restored_art.blob.bytes);

    var restored_events = try store2.replayEvents(io, 0, null);
    defer restored_events.deinit();
    try std.testing.expectEqual(@as(usize, 1), restored_events.items.len);
}
