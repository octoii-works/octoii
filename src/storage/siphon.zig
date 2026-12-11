//! Safe Zig 0.17.1 wrapper around `libsiphon` C ABI (`include/siphon.h`, dynamically linked
//! via `@import("siphon_c")`) and `VolumeStore` vtable adapter.
//!
//! Features:
//! - Explicit C resource `deinit()` ownership (`Engine`, `HeadView`, `ReadView`, `VolumeWriter`,
//!   `StagedBlob`, `OwnedBytes`)
//! - Thread-safe `std.Io.Mutex` + `std.Io.Condition.waitUncancelable` callback bridge (`WaitSlot`)
//!   with monotonic atomic request IDs (`>= 1`, reserving `0` for `siphon_engine_close`)
//! - Strict little-endian unpadded decoders for `WireLease` (72B), `WireCursor` (68B),
//!   `WireBlobRef` (76B), `EpochFencedDetail`, and `DecodedScanPage` with allocation caps
//! - `SiphonVolumeStore` implementing `storage.volume.VolumeStore`.

const std = @import("std");
pub const c = @import("siphon_c");
const keys = @import("keys.zig");
const volume_mod = @import("volume.zig");

pub const LEASE_WIRE_BYTES: usize = 72;
pub const CURSOR_WIRE_BYTES: usize = 68;
pub const BLOB_REF_WIRE_BYTES: usize = 76;
pub const MAX_SCAN_PAGE_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_LEASE_TTL_MS: u64 = 15_000;

pub const Cap = struct {
    pub const signed_head: u64 = @intCast(c.SIPHON_CAP_SIGNED_HEAD);
    pub const ref_watch: u64 = @intCast(c.SIPHON_CAP_REF_WATCH);
    pub const head_view: u64 = @intCast(c.SIPHON_CAP_HEAD_VIEW);
    pub const read_only_head: u64 = @intCast(c.SIPHON_CAP_READ_ONLY_HEAD);
    pub const volume_point_read: u64 = @intCast(c.SIPHON_CAP_VOLUME_POINT_READ);
    pub const volume_fenced_write: u64 = @intCast(c.SIPHON_CAP_VOLUME_FENCED_WRITE);
    pub const volume_scan: u64 = @intCast(c.SIPHON_CAP_VOLUME_SCAN);
    pub const volume_watch: u64 = @intCast(c.SIPHON_CAP_VOLUME_WATCH);
    pub const volume_inbox: u64 = @intCast(c.SIPHON_CAP_VOLUME_INBOX);
    pub const volume_local_admin: u64 = @intCast(c.SIPHON_CAP_VOLUME_LOCAL_ADMIN);
    pub const volume_sync: u64 = @intCast(c.SIPHON_CAP_VOLUME_SYNC);
    pub const volume_operations: u64 = @intCast(c.SIPHON_CAP_VOLUME_OPERATIONS);
    pub const volume_async_open: u64 = @intCast(c.SIPHON_CAP_VOLUME_ASYNC_OPEN);
    pub const volume_archive: u64 = @intCast(c.SIPHON_CAP_VOLUME_ARCHIVE);
    pub const volume_replica_pull: u64 = @intCast(c.SIPHON_CAP_VOLUME_REPLICA_PULL);
    pub const volume_material_chain: u64 = @intCast(c.SIPHON_CAP_VOLUME_MATERIAL_CHAIN);
    pub const volume_hub_write: u64 = @intCast(c.SIPHON_CAP_VOLUME_HUB_WRITE);
};

pub const SiphonError = error{
    InvalidArgument,
    EngineClosed,
    StorageError,
    WatchClosed,
    ResyncRequired,
    VolumeTombstoned,
    Unauthorized,
    IntegrityViolation,
    EpochFenced,
    HeadConflict,
    PreconditionFailed,
    ArchivedKeyImmutable,
    ColdSegmentUnavailable,
    Expired,
    GcPublicationFenced,
    GcMarkStale,
    SyncUnavailable,
    UnknownStatus,
    OpenFailed,
    InvalidEncoding,
    OutOfMemory,
};

pub fn abiVersion() u32 {
    return c.siphon_abi_version();
}

pub fn capabilities() u64 {
    return c.siphon_capabilities();
}

pub fn hasCapability(mask: u64) bool {
    return (capabilities() & mask) == mask;
}

pub fn statusToError(status: c.SiphonStatus) SiphonError!void {
    return switch (status) {
        c.SIPHON_OK => {},
        c.SIPHON_INVALID_ARGUMENT => error.InvalidArgument,
        c.SIPHON_ENGINE_CLOSED => error.EngineClosed,
        c.SIPHON_STORAGE_ERROR => error.StorageError,
        c.SIPHON_WATCH_CLOSED => error.WatchClosed,
        c.SIPHON_RESYNC_REQUIRED => error.ResyncRequired,
        c.SIPHON_VOLUME_TOMBSTONED => error.VolumeTombstoned,
        c.SIPHON_UNAUTHORIZED => error.Unauthorized,
        c.SIPHON_INTEGRITY_VIOLATION => error.IntegrityViolation,
        c.SIPHON_EPOCH_FENCED => error.EpochFenced,
        c.SIPHON_HEAD_CONFLICT => error.HeadConflict,
        c.SIPHON_PRECONDITION_FAILED => error.PreconditionFailed,
        c.SIPHON_ARCHIVED_KEY_IMMUTABLE => error.ArchivedKeyImmutable,
        c.SIPHON_COLD_SEGMENT_UNAVAILABLE => error.ColdSegmentUnavailable,
        c.SIPHON_EXPIRED => error.Expired,
        c.SIPHON_GC_PUBLICATION_FENCED => error.GcPublicationFenced,
        c.SIPHON_GC_MARK_STALE => error.GcMarkStale,
        c.SIPHON_SYNC_UNAVAILABLE => error.SyncUnavailable,
        else => error.UnknownStatus,
    };
}

pub fn statusToVolumeError(status: c.SiphonStatus) volume_mod.VolumeError {
    return switch (status) {
        c.SIPHON_EPOCH_FENCED, c.SIPHON_HEAD_CONFLICT => error.EpochFenced,
        c.SIPHON_EXPIRED => error.LeaseExpired,
        c.SIPHON_COLD_SEGMENT_UNAVAILABLE, c.SIPHON_VOLUME_TOMBSTONED => error.NotFound,
        else => error.InvalidKey,
    };
}

pub fn errorToVolumeError(err: SiphonError) volume_mod.VolumeError {
    return switch (err) {
        error.EpochFenced, error.HeadConflict => error.EpochFenced,
        error.Expired => error.LeaseExpired,
        error.ColdSegmentUnavailable, error.VolumeTombstoned => error.NotFound,
        error.OutOfMemory => error.OutOfMemory,
        else => error.InvalidKey,
    };
}

/// Owned byte buffer allocated by `libsiphon` (`siphon_bytes_free` on `deinit`).
pub const OwnedBytes = struct {
    ptr: ?*c.SiphonBytes = null,

    pub const empty: OwnedBytes = .{ .ptr = null };

    pub fn isNull(self: OwnedBytes) bool {
        return self.ptr == null;
    }

    pub fn slice(self: OwnedBytes) []const u8 {
        const p = self.ptr orelse return &.{};
        var len: usize = 0;
        const raw = c.siphon_bytes_data(p, &len);
        if (raw == null or len == 0) return &.{};
        return raw[0..len];
    }

    pub fn deinit(self: *OwnedBytes) void {
        if (self.ptr) |p| {
            c.siphon_bytes_free(p);
            self.ptr = null;
        }
    }
};

/// Single-shot callback synchronization bridge between `libsiphon` worker threads and Zig callers.
/// Callers MUST keep `WaitSlot` alive on their stack/heap until `wait()` returns when submission
/// returned `SIPHON_OK`.
pub const WaitSlot = struct {
    io: std.Io,
    expected_id: u64 = 0,
    mutex: std.Io.Mutex = .init,
    cond: std.Io.Condition = .init,
    done: bool = false,
    status: c.SiphonStatus = c.SIPHON_OK,
    result: ?*c.SiphonBytes = null,

    pub const Completion = struct {
        status: c.SiphonStatus,
        bytes: OwnedBytes,

        pub fn deinit(self: *Completion) void {
            self.bytes.deinit();
        }
    };

    pub fn init(io: std.Io, expected_id: u64) WaitSlot {
        return .{
            .io = io,
            .expected_id = expected_id,
        };
    }

    pub fn deinit(self: *WaitSlot) void {
        if (self.result) |r| {
            c.siphon_bytes_free(r);
            self.result = null;
        }
    }

    pub fn callback(
        context: ?*anyopaque,
        id: u64,
        status: c.SiphonStatus,
        result: ?*c.SiphonBytes,
    ) callconv(.c) void {
        const ctx_ptr = context orelse {
            if (result) |r| c.siphon_bytes_free(r);
            return;
        };
        const self: *WaitSlot = @ptrCast(@alignCast(ctx_ptr));

        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        if (self.done or (self.expected_id != 0 and id != self.expected_id)) {
            if (result) |r| c.siphon_bytes_free(r);
            return;
        }
        self.status = status;
        self.result = result;
        self.done = true;
        self.cond.signal(self.io);
    }

    pub fn wait(self: *WaitSlot) Completion {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        while (!self.done) {
            self.cond.waitUncancelable(self.io, &self.mutex);
        }

        const out_ptr = self.result;
        self.result = null;
        return .{
            .status = self.status,
            .bytes = .{ .ptr = out_ptr },
        };
    }
};

// -------------------------------------------------------------------------
// Little-endian unpadded binary decoders matching `include/siphon.h`
// -------------------------------------------------------------------------

pub const WireLease = struct {
    volume: [16]u8,
    holder: [32]u8,
    epoch: u64,
    expires_ms: u64,
    expires_logical: u32,
    expires_node_id: u32,

    pub fn toCStruct(self: WireLease) c.SiphonLease {
        return .{
            .volume = self.volume,
            .holder = self.holder,
            .epoch = self.epoch,
            .expires_ms = self.expires_ms,
            .expires_logical = self.expires_logical,
            .expires_node_id = self.expires_node_id,
        };
    }

    pub fn fromCStruct(raw: c.SiphonLease) WireLease {
        return .{
            .volume = raw.volume,
            .holder = raw.holder,
            .epoch = raw.epoch,
            .expires_ms = raw.expires_ms,
            .expires_logical = raw.expires_logical,
            .expires_node_id = raw.expires_node_id,
        };
    }
};

pub const WireCursor = struct {
    volume: [16]u8,
    epoch: u64,
    sequence: u64,
    key_epoch: u32,
    head_hash: [32]u8,

    pub fn toCStruct(self: WireCursor) c.SiphonVolumeCursor {
        return .{
            .volume = self.volume,
            .epoch = self.epoch,
            .sequence = self.sequence,
            .key_epoch = self.key_epoch,
            .head_hash = self.head_hash,
        };
    }

    pub fn fromCStruct(raw: c.SiphonVolumeCursor) WireCursor {
        return .{
            .volume = raw.volume,
            .epoch = raw.epoch,
            .sequence = raw.sequence,
            .key_epoch = raw.key_epoch,
            .head_hash = raw.head_hash,
        };
    }
};

pub const WireBlobRef = struct {
    id: [32]u8,
    key: [32]u8,
    key_epoch: u32,
    size: u64,

    pub fn toCStruct(self: WireBlobRef) c.SiphonBlobRef {
        return .{
            .id = self.id,
            .key = self.key,
            .key_epoch = self.key_epoch,
            .size = self.size,
        };
    }
};

pub const EpochFencedDetail = union(enum) {
    unobserved,
    observed_epoch: u64,
    held_lease: WireLease,
};

pub const ScanRow = struct {
    key: []const u8,
    value: []const u8,
};

pub const DecodedScanPage = struct {
    arena: std.heap.ArenaAllocator,
    rows: []ScanRow,
    continuation: ?[]const u8,
    cold_gap: ?WireBlobRef,

    pub fn deinit(self: *DecodedScanPage) void {
        self.arena.deinit();
        self.* = undefined;
    }
};

pub fn decodeLease(bytes: []const u8) error{InvalidEncoding}!WireLease {
    if (bytes.len != LEASE_WIRE_BYTES) return error.InvalidEncoding;
    return .{
        .volume = bytes[0..16].*,
        .holder = bytes[16..48].*,
        .epoch = std.mem.readInt(u64, bytes[48..56], .little),
        .expires_ms = std.mem.readInt(u64, bytes[56..64], .little),
        .expires_logical = std.mem.readInt(u32, bytes[64..68], .little),
        .expires_node_id = std.mem.readInt(u32, bytes[68..72], .little),
    };
}

pub fn decodeCursor(bytes: []const u8) error{InvalidEncoding}!WireCursor {
    if (bytes.len != CURSOR_WIRE_BYTES) return error.InvalidEncoding;
    return .{
        .volume = bytes[0..16].*,
        .epoch = std.mem.readInt(u64, bytes[16..24], .little),
        .sequence = std.mem.readInt(u64, bytes[24..32], .little),
        .key_epoch = std.mem.readInt(u32, bytes[32..36], .little),
        .head_hash = bytes[36..68].*,
    };
}

pub fn decodeBlobRef(bytes: []const u8) error{InvalidEncoding}!WireBlobRef {
    if (bytes.len != BLOB_REF_WIRE_BYTES) return error.InvalidEncoding;
    return .{
        .id = bytes[0..32].*,
        .key = bytes[32..64].*,
        .key_epoch = std.mem.readInt(u32, bytes[64..68], .little),
        .size = std.mem.readInt(u64, bytes[68..76], .little),
    };
}

pub fn decodeEpochFenced(bytes: []const u8) error{InvalidEncoding}!EpochFencedDetail {
    if (bytes.len == 0) return error.InvalidEncoding;
    return switch (bytes[0]) {
        0 => if (bytes.len == 1) .unobserved else error.InvalidEncoding,
        1 => if (bytes.len == 9) .{ .observed_epoch = std.mem.readInt(u64, bytes[1..9], .little) } else error.InvalidEncoding,
        2 => if (bytes.len == 1 + LEASE_WIRE_BYTES) .{ .held_lease = try decodeLease(bytes[1 .. 1 + LEASE_WIRE_BYTES]) } else error.InvalidEncoding,
        else => error.InvalidEncoding,
    };
}

const BinaryReader = struct {
    data: []const u8,
    pos: usize = 0,

    fn readU8(self: *BinaryReader) error{InvalidEncoding}!u8 {
        if (self.pos >= self.data.len) return error.InvalidEncoding;
        const v = self.data[self.pos];
        self.pos += 1;
        return v;
    }

    fn readU32(self: *BinaryReader) error{InvalidEncoding}!u32 {
        if (self.data.len - self.pos < 4) return error.InvalidEncoding;
        const v = std.mem.readInt(u32, self.data[self.pos..][0..4], .little);
        self.pos += 4;
        return v;
    }

    fn readSlice(self: *BinaryReader, len: usize) error{InvalidEncoding}![]const u8 {
        if (self.data.len - self.pos < len) return error.InvalidEncoding;
        const s = self.data[self.pos .. self.pos + len];
        self.pos += len;
        return s;
    }

    fn readLenPrefixed(self: *BinaryReader) error{InvalidEncoding}![]const u8 {
        const len = try self.readU32();
        return try self.readSlice(len);
    }
};

pub fn decodeScanPage(gpa: std.mem.Allocator, bytes: []const u8) error{ InvalidEncoding, OutOfMemory }!DecodedScanPage {
    if (bytes.len > MAX_SCAN_PAGE_BYTES) return error.InvalidEncoding;
    var r: BinaryReader = .{ .data = bytes };

    const count = try r.readU32();
    // Each row encodes at least 8 bytes (u32 key_len + u32 val_len). Guard before allocating.
    if (count > (bytes.len - r.pos) / 8) return error.InvalidEncoding;

    var arena_state = std.heap.ArenaAllocator.init(gpa);
    errdefer arena_state.deinit();
    const arena = arena_state.allocator();

    const rows = try arena.alloc(ScanRow, count);
    for (rows) |*row| {
        const k = try r.readLenPrefixed();
        const v = try r.readLenPrefixed();
        row.* = .{
            .key = try arena.dupe(u8, k),
            .value = try arena.dupe(u8, v),
        };
    }

    const has_cont = try r.readU8();
    const continuation: ?[]const u8 = switch (has_cont) {
        0 => null,
        1 => blk: {
            const raw_cont = try r.readLenPrefixed();
            break :blk try arena.dupe(u8, raw_cont);
        },
        else => return error.InvalidEncoding,
    };

    const has_cold = try r.readU8();
    const cold_gap: ?WireBlobRef = switch (has_cold) {
        0 => null,
        1 => try decodeBlobRef(try r.readSlice(BLOB_REF_WIRE_BYTES)),
        else => return error.InvalidEncoding,
    };

    if (r.pos != bytes.len) return error.InvalidEncoding;

    return .{
        .arena = arena_state,
        .rows = rows,
        .continuation = continuation,
        .cold_gap = cold_gap,
    };
}

// -------------------------------------------------------------------------
// Safe Engine / View / Writer wrappers
// -------------------------------------------------------------------------

pub const HeadView = struct {
    ptr: ?*c.SiphonHeadView,

    pub fn read(self: *const HeadView) SiphonError!OwnedBytes {
        const p = self.ptr orelse return error.EngineClosed;
        var out: ?*c.SiphonBytes = null;
        try statusToError(c.siphon_head_view_read(p, &out));
        return .{ .ptr = out };
    }

    pub fn deinit(self: *HeadView) void {
        if (self.ptr) |p| {
            c.siphon_head_view_free(p);
            self.ptr = null;
        }
    }
};

pub const ReadView = struct {
    ptr: ?*c.SiphonReadView,

    pub fn cursor(self: *const ReadView) SiphonError!WireCursor {
        const p = self.ptr orelse return error.EngineClosed;
        var raw: c.SiphonVolumeCursor = .{};
        try statusToError(c.siphon_read_view_cursor(p, &raw));
        return WireCursor.fromCStruct(raw);
    }

    pub fn advance(self: *const ReadView, from: WireCursor) SiphonError!u32 {
        const p = self.ptr orelse return error.EngineClosed;
        const c_from = from.toCStruct();
        var state: u32 = 0;
        try statusToError(c.siphon_read_view_advance(p, &c_from, &state));
        return state;
    }

    pub fn get(self: *const ReadView, engine: *Engine, key: []const u8) SiphonError!?OwnedBytes {
        const view_ptr = self.ptr orelse return error.EngineClosed;
        const eng_ptr = engine.ptr orelse return error.EngineClosed;
        const id = engine.nextRequestId();
        var slot = WaitSlot.init(engine.io, id);
        defer slot.deinit();

        const submit_status = c.siphon_read_view_get(
            eng_ptr,
            view_ptr,
            if (key.len > 0) key.ptr else @as([*c]const u8, ""),
            key.len,
            id,
            WaitSlot.callback,
            &slot,
        );
        try statusToError(submit_status);

        var done = slot.wait();
        errdefer done.deinit();
        try statusToError(done.status);
        if (done.bytes.isNull()) return null;
        return done.bytes;
    }

    pub fn scanPrefix(
        self: *const ReadView,
        engine: *Engine,
        gpa: std.mem.Allocator,
        prefix: []const u8,
        after: ?[]const u8,
        limit: u32,
        descending: bool,
    ) SiphonError!DecodedScanPage {
        const view_ptr = self.ptr orelse return error.EngineClosed;
        const eng_ptr = engine.ptr orelse return error.EngineClosed;
        const id = engine.nextRequestId();
        var slot = WaitSlot.init(engine.io, id);
        defer slot.deinit();

        const req: c.SiphonScanRequest = .{
            .start = if (prefix.len > 0) prefix.ptr else null,
            .start_len = prefix.len,
            .end = null,
            .end_len = 0,
            .after = if (after) |a| (if (a.len > 0) a.ptr else null) else null,
            .after_len = if (after) |a| a.len else 0,
            .limit = limit,
            .descending = if (descending) 1 else 0,
        };
        try statusToError(c.siphon_read_view_scan_prefix(
            eng_ptr,
            view_ptr,
            &req,
            id,
            WaitSlot.callback,
            &slot,
        ));

        var done = slot.wait();
        defer done.deinit();
        try statusToError(done.status);
        return try decodeScanPage(gpa, done.bytes.slice());
    }

    pub fn scanRange(
        self: *const ReadView,
        engine: *Engine,
        gpa: std.mem.Allocator,
        start: []const u8,
        end: ?[]const u8,
        after: ?[]const u8,
        limit: u32,
        descending: bool,
    ) SiphonError!DecodedScanPage {
        const view_ptr = self.ptr orelse return error.EngineClosed;
        const eng_ptr = engine.ptr orelse return error.EngineClosed;
        const id = engine.nextRequestId();
        var slot = WaitSlot.init(engine.io, id);
        defer slot.deinit();

        const req: c.SiphonScanRequest = .{
            .start = if (start.len > 0) start.ptr else null,
            .start_len = start.len,
            .end = if (end) |e| (if (e.len > 0) e.ptr else null) else null,
            .end_len = if (end) |e| e.len else 0,
            .after = if (after) |a| (if (a.len > 0) a.ptr else null) else null,
            .after_len = if (after) |a| a.len else 0,
            .limit = limit,
            .descending = if (descending) 1 else 0,
        };
        try statusToError(c.siphon_read_view_scan_range(
            eng_ptr,
            view_ptr,
            &req,
            id,
            WaitSlot.callback,
            &slot,
        ));

        var done = slot.wait();
        defer done.deinit();
        try statusToError(done.status);
        return try decodeScanPage(gpa, done.bytes.slice());
    }

    pub fn deinit(self: *ReadView) void {
        if (self.ptr) |p| {
            c.siphon_read_view_free(p);
            self.ptr = null;
        }
    }
};

pub const VolumeWriter = struct {
    ptr: ?*c.SiphonVolumeWriter,

    pub fn lease(
        self: *const VolumeWriter,
        engine: *Engine,
        previous: ?WireLease,
        ttl_ms: u64,
    ) SiphonError!WireLease {
        const w_ptr = self.ptr orelse return error.EngineClosed;
        const eng_ptr = engine.ptr orelse return error.EngineClosed;
        const id = engine.nextRequestId();
        var slot = WaitSlot.init(engine.io, id);
        defer slot.deinit();

        const c_prev: ?c.SiphonLease = if (previous) |p| p.toCStruct() else null;
        const prev_ptr: ?*const c.SiphonLease = if (c_prev) |*cp| cp else null;
        try statusToError(c.siphon_volume_lease(
            eng_ptr,
            w_ptr,
            prev_ptr,
            ttl_ms,
            id,
            WaitSlot.callback,
            &slot,
        ));

        var done = slot.wait();
        defer done.deinit();
        try statusToError(done.status);
        return try decodeLease(done.bytes.slice());
    }

    pub fn commit(
        self: *const VolumeWriter,
        engine: *Engine,
        lease_val: WireLease,
        expected: ?WireCursor,
        ops: []const c.SiphonWriteOp,
    ) SiphonError!WireCursor {
        const w_ptr = self.ptr orelse return error.EngineClosed;
        const eng_ptr = engine.ptr orelse return error.EngineClosed;
        const id = engine.nextRequestId();
        var slot = WaitSlot.init(engine.io, id);
        defer slot.deinit();

        const c_lease = lease_val.toCStruct();
        const c_exp: ?c.SiphonVolumeCursor = if (expected) |e| e.toCStruct() else null;
        const exp_ptr: ?*const c.SiphonVolumeCursor = if (c_exp) |*ce| ce else null;
        const ops_ptr: [*c]const c.SiphonWriteOp = if (ops.len > 0) ops.ptr else null;

        try statusToError(c.siphon_volume_commit(
            eng_ptr,
            w_ptr,
            &c_lease,
            exp_ptr,
            ops_ptr,
            ops.len,
            id,
            WaitSlot.callback,
            &slot,
        ));

        var done = slot.wait();
        defer done.deinit();
        try statusToError(done.status);
        return try decodeCursor(done.bytes.slice());
    }

    pub fn tombstone(self: *const VolumeWriter, engine: *Engine) SiphonError!OwnedBytes {
        const w_ptr = self.ptr orelse return error.EngineClosed;
        const eng_ptr = engine.ptr orelse return error.EngineClosed;
        const id = engine.nextRequestId();
        var slot = WaitSlot.init(engine.io, id);
        defer slot.deinit();

        try statusToError(c.siphon_volume_tombstone(
            eng_ptr,
            w_ptr,
            id,
            WaitSlot.callback,
            &slot,
        ));

        var done = slot.wait();
        errdefer done.deinit();
        try statusToError(done.status);
        return done.bytes;
    }

    pub fn deinit(self: *VolumeWriter) void {
        if (self.ptr) |p| {
            c.siphon_volume_writer_free(p);
            self.ptr = null;
        }
    }
};

pub const Engine = struct {
    io: std.Io,
    ptr: ?*c.SiphonEngine,
    closed: bool = false,
    next_id: std.atomic.Value(u64) = .init(1),

    fn allocCString(gpa: std.mem.Allocator, s: []const u8) error{ InvalidArgument, OutOfMemory }![:0]u8 {
        if (s.len == 0 or std.mem.indexOfScalar(u8, s, 0) != null) return error.InvalidArgument;
        const buf = try gpa.allocSentinel(u8, s.len, 0);
        @memcpy(buf, s);
        return buf;
    }

    pub fn open(io: std.Io, gpa: std.mem.Allocator, path: []const u8) SiphonError!Engine {
        const path_z = try allocCString(gpa, path);
        defer gpa.free(path_z);

        const raw = c.siphon_engine_open(path_z.ptr) orelse return error.OpenFailed;
        return .{ .io = io, .ptr = raw };
    }

    pub fn openReadOnly(io: std.Io, gpa: std.mem.Allocator, path: []const u8) SiphonError!Engine {
        const path_z = try allocCString(gpa, path);
        defer gpa.free(path_z);

        const raw = c.siphon_engine_open_read_only(path_z.ptr) orelse return error.OpenFailed;
        return .{ .io = io, .ptr = raw };
    }

    pub fn nextRequestId(self: *Engine) u64 {
        const id = self.next_id.fetchAdd(1, .monotonic);
        if (id == 0) return self.next_id.fetchAdd(1, .monotonic);
        return id;
    }

    pub fn head(self: *Engine, scope: [16]u8) SiphonError!OwnedBytes {
        const eng_ptr = self.ptr orelse return error.EngineClosed;
        const id = self.nextRequestId();
        var slot = WaitSlot.init(self.io, id);
        defer slot.deinit();

        var scope_copy = scope;
        try statusToError(c.siphon_engine_head(
            eng_ptr,
            &scope_copy,
            id,
            WaitSlot.callback,
            &slot,
        ));

        var done = slot.wait();
        errdefer done.deinit();
        try statusToError(done.status);
        return done.bytes;
    }

    pub fn openHeadView(self: *const Engine, scope: [16]u8) SiphonError!HeadView {
        const eng_ptr = self.ptr orelse return error.EngineClosed;
        var scope_copy = scope;
        var out: ?*c.SiphonHeadView = null;
        try statusToError(c.siphon_head_view_open(eng_ptr, &scope_copy, &out));
        return .{ .ptr = out orelse return error.StorageError };
    }

    pub fn openReadView(self: *const Engine, access: c.SiphonVolumeReadAccess) SiphonError!ReadView {
        const eng_ptr = self.ptr orelse return error.EngineClosed;
        var out: ?*c.SiphonReadView = null;
        try statusToError(c.siphon_read_view_open(eng_ptr, &access, &out));
        return .{ .ptr = out orelse return error.StorageError };
    }

    pub fn openReadViewArchived(
        self: *const Engine,
        access: c.SiphonVolumeReadAccess,
        policies: []const c.SiphonArchivePolicy,
    ) SiphonError!ReadView {
        const eng_ptr = self.ptr orelse return error.EngineClosed;
        var out: ?*c.SiphonReadView = null;
        const pol_ptr: [*c]const c.SiphonArchivePolicy = if (policies.len > 0) policies.ptr else null;
        try statusToError(c.siphon_read_view_open_archived(eng_ptr, &access, pol_ptr, policies.len, &out));
        return .{ .ptr = out orelse return error.StorageError };
    }

    pub fn openVolumeWriter(
        self: *const Engine,
        access: c.SiphonVolumeReadAccess,
        signer: [32]u8,
        policies: []const c.SiphonArchivePolicy,
    ) SiphonError!VolumeWriter {
        const eng_ptr = self.ptr orelse return error.EngineClosed;
        var signer_copy = signer;
        defer std.crypto.secureZero(u8, &signer_copy);
        var out: ?*c.SiphonVolumeWriter = null;
        const pol_ptr: [*c]const c.SiphonArchivePolicy = if (policies.len > 0) policies.ptr else null;
        try statusToError(c.siphon_volume_writer_open(
            eng_ptr,
            &access,
            &signer_copy,
            pol_ptr,
            policies.len,
            &out,
        ));
        return .{ .ptr = out orelse return error.StorageError };
    }

    pub fn close(self: *Engine) SiphonError!void {
        const eng_ptr = self.ptr orelse return;
        if (self.closed) return;
        // Reserve id 0 for quiescence confirmation per `include/siphon.h`.
        var slot = WaitSlot.init(self.io, 0);
        defer slot.deinit();

        try statusToError(c.siphon_engine_close(eng_ptr, WaitSlot.callback, &slot));
        var done = slot.wait();
        defer done.deinit();
        try statusToError(done.status);
        self.closed = true;
    }

    pub fn deinit(self: *Engine) void {
        if (self.ptr) |p| {
            if (!self.closed) {
                self.close() catch {};
            }
            c.siphon_engine_free(p);
            self.ptr = null;
        }
        self.closed = true;
    }
};

// -------------------------------------------------------------------------
// VolumeStore adapter backed by `libsiphon`
// -------------------------------------------------------------------------

pub const VolumeAccessConfig = struct {
    scope: [16]u8,
    authority: [32]u8,
    trusted_roster: [32]u8,
    device: [32]u8,
    recipient_seed: [32]u8,
    roster: []const u8,
    envelope: []const u8,
    strict: bool = false,
};

pub const SiphonVolumeStore = struct {
    gpa: std.mem.Allocator,
    engine: *Engine,
    writer: VolumeWriter,
    roster_buf: []u8,
    envelope_buf: []u8,
    access: c.SiphonVolumeReadAccess,
    mutex: std.Io.Mutex = .init,
    leases: std.AutoHashMapUnmanaged(u64, WireLease) = .empty,
    holder_buf: [64]u8 = @splat(0),
    holder_len: usize = 0,
    last_siphon_error: ?SiphonError = null,

    pub fn init(
        gpa: std.mem.Allocator,
        engine: *Engine,
        cfg: VolumeAccessConfig,
        signer: [32]u8,
    ) SiphonError!SiphonVolumeStore {
        const roster_buf = try gpa.dupe(u8, cfg.roster);
        errdefer gpa.free(roster_buf);
        const envelope_buf = try gpa.dupe(u8, cfg.envelope);
        errdefer gpa.free(envelope_buf);

        const access: c.SiphonVolumeReadAccess = .{
            .scope = cfg.scope,
            .authority = cfg.authority,
            .trusted_roster = cfg.trusted_roster,
            .device = cfg.device,
            .recipient_seed = cfg.recipient_seed,
            .roster = if (roster_buf.len > 0) roster_buf.ptr else null,
            .roster_len = roster_buf.len,
            .envelope = if (envelope_buf.len > 0) envelope_buf.ptr else null,
            .envelope_len = envelope_buf.len,
            .strict = if (cfg.strict) 1 else 0,
        };

        var writer = try engine.openVolumeWriter(access, signer, &.{});
        errdefer writer.deinit();

        return .{
            .gpa = gpa,
            .engine = engine,
            .writer = writer,
            .roster_buf = roster_buf,
            .envelope_buf = envelope_buf,
            .access = access,
        };
    }

    pub fn deinit(self: *SiphonVolumeStore) void {
        self.writer.deinit();
        self.leases.deinit(self.gpa);
        std.crypto.secureZero(u8, &self.access.recipient_seed);
        if (self.envelope_buf.len > 0) {
            std.crypto.secureZero(u8, self.envelope_buf);
        }
        self.gpa.free(self.roster_buf);
        self.gpa.free(self.envelope_buf);
        self.* = undefined;
    }

    pub fn lastError(self: *SiphonVolumeStore) ?SiphonError {
        self.mutex.lockUncancelable(self.engine.io);
        defer self.mutex.unlock(self.engine.io);
        return self.last_siphon_error;
    }

    pub fn volume(self: *SiphonVolumeStore) volume_mod.VolumeStore {
        return .{
            .ptr = @ptrCast(self),
            .vtable = &vtable_impl,
        };
    }

    const vtable_impl: volume_mod.VolumeStore.VTable = .{
        .acquireLease = acquireLeaseImpl,
        .renewLease = renewLeaseImpl,
        .commit = commitImpl,
        .get = getImpl,
        .scan = scanImpl,
    };

    fn recordError(self: *SiphonVolumeStore, err: ?SiphonError) void {
        self.mutex.lockUncancelable(self.engine.io);
        self.last_siphon_error = err;
        self.mutex.unlock(self.engine.io);
    }

    fn cacheLease(self: *SiphonVolumeStore, wl: WireLease, requested_holder: []const u8) volume_mod.VolumeError!volume_mod.Lease {
        self.mutex.lockUncancelable(self.engine.io);
        defer self.mutex.unlock(self.engine.io);

        try self.leases.put(self.gpa, wl.epoch, wl);
        const copy_len = @min(requested_holder.len, self.holder_buf.len);
        if (copy_len > 0) {
            @memcpy(self.holder_buf[0..copy_len], requested_holder[0..copy_len]);
        }
        self.holder_len = copy_len;
        const holder_slice: []const u8 = if (copy_len > 0) self.holder_buf[0..copy_len] else &.{};
        return .{
            .holder = holder_slice,
            .epoch = wl.epoch,
            .expires_ms = wl.expires_ms,
        };
    }

    fn lookupWireLease(self: *SiphonVolumeStore, lease: volume_mod.Lease) volume_mod.VolumeError!WireLease {
        self.mutex.lockUncancelable(self.engine.io);
        defer self.mutex.unlock(self.engine.io);
        return self.leases.get(lease.epoch) orelse error.EpochFenced;
    }

    fn acquireLeaseImpl(ptr: *anyopaque, holder: []const u8, _: u64, ttl_ms: u64) volume_mod.VolumeError!volume_mod.Lease {
        const self: *SiphonVolumeStore = @ptrCast(@alignCast(ptr));
        const eff_ttl = if (ttl_ms == 0) DEFAULT_LEASE_TTL_MS else ttl_ms;
        const wl = self.writer.lease(self.engine, null, eff_ttl) catch |err| {
            self.recordError(err);
            return errorToVolumeError(err);
        };
        self.recordError(null);
        return try self.cacheLease(wl, holder);
    }

    fn renewLeaseImpl(ptr: *anyopaque, lease: volume_mod.Lease, _: u64, ttl_ms: u64) volume_mod.VolumeError!volume_mod.Lease {
        const self: *SiphonVolumeStore = @ptrCast(@alignCast(ptr));
        const prev = try self.lookupWireLease(lease);
        const eff_ttl = if (ttl_ms == 0) DEFAULT_LEASE_TTL_MS else ttl_ms;
        const wl = self.writer.lease(self.engine, prev, eff_ttl) catch |err| {
            self.recordError(err);
            return errorToVolumeError(err);
        };
        self.recordError(null);
        return try self.cacheLease(wl, lease.holder);
    }

    fn commitImpl(ptr: *anyopaque, lease: volume_mod.Lease, ops: []const volume_mod.WriteOp, _: u64) volume_mod.VolumeError!u64 {
        const self: *SiphonVolumeStore = @ptrCast(@alignCast(ptr));
        const wl = try self.lookupWireLease(lease);

        for (ops) |op| {
            switch (op) {
                .put => |p| keys.validateVolumeKey(p.key) catch return error.InvalidKey,
                .delete => |d| keys.validateVolumeKey(d.key) catch return error.InvalidKey,
            }
        }

        const c_ops = try self.gpa.alloc(c.SiphonWriteOp, ops.len);
        defer self.gpa.free(c_ops);

        for (ops, 0..) |op, i| {
            c_ops[i] = switch (op) {
                .put => |p| .{
                    .tag = @intCast(c.SIPHON_PUT),
                    .key = if (p.key.len > 0) p.key.ptr else null,
                    .key_len = p.key.len,
                    .value = if (p.value.len > 0) p.value.ptr else null,
                    .value_len = p.value.len,
                },
                .delete => |d| .{
                    .tag = @intCast(c.SIPHON_DELETE),
                    .key = if (d.key.len > 0) d.key.ptr else null,
                    .key_len = d.key.len,
                },
            };
        }

        var view = self.engine.openReadView(self.access) catch |err| {
            self.recordError(err);
            return errorToVolumeError(err);
        };
        defer view.deinit();

        const expected_cursor = view.cursor() catch |err| {
            self.recordError(err);
            return errorToVolumeError(err);
        };

        const new_cursor = self.writer.commit(self.engine, wl, expected_cursor, c_ops) catch |err| {
            self.recordError(err);
            return errorToVolumeError(err);
        };
        self.recordError(null);
        return new_cursor.sequence;
    }

    fn getImpl(ptr: *anyopaque, gpa: std.mem.Allocator, key: []const u8) volume_mod.VolumeError!?volume_mod.VolumeValue {
        const self: *SiphonVolumeStore = @ptrCast(@alignCast(ptr));
        keys.validateVolumeKey(key) catch return error.InvalidKey;

        var view = self.engine.openReadView(self.access) catch |err| {
            self.recordError(err);
            return errorToVolumeError(err);
        };
        defer view.deinit();

        const cur = view.cursor() catch |err| {
            self.recordError(err);
            return errorToVolumeError(err);
        };

        var maybe_bytes = view.get(self.engine, key) catch |err| {
            self.recordError(err);
            return errorToVolumeError(err);
        };
        self.recordError(null);

        if (maybe_bytes) |*ob| {
            defer ob.deinit();
            return .{
                .value = try gpa.dupe(u8, ob.slice()),
                .rev = cur.sequence,
            };
        }
        return null;
    }

    fn scanImpl(
        ptr: *anyopaque,
        gpa: std.mem.Allocator,
        prefix: []const u8,
        cursor: ?[]const u8,
        limit: usize,
    ) volume_mod.VolumeError!volume_mod.ScanPage {
        const self: *SiphonVolumeStore = @ptrCast(@alignCast(ptr));
        var view = self.engine.openReadView(self.access) catch |err| {
            self.recordError(err);
            return errorToVolumeError(err);
        };
        defer view.deinit();

        const cur = view.cursor() catch |err| {
            self.recordError(err);
            return errorToVolumeError(err);
        };

        const limit_u32: u32 = if (limit > std.math.maxInt(u32)) std.math.maxInt(u32) else @intCast(limit);
        var page = view.scanPrefix(self.engine, gpa, prefix, cursor, limit_u32, false) catch |err| {
            self.recordError(err);
            return errorToVolumeError(err);
        };
        errdefer page.deinit();
        self.recordError(null);

        const arena = page.arena.allocator();
        const items = try arena.alloc(volume_mod.VolumeEntry, page.rows.len);
        for (page.rows, 0..) |row, i| {
            items[i] = .{
                .key = row.key,
                .value = row.value,
                .rev = cur.sequence,
            };
        }

        return .{
            .arena = page.arena,
            .items = items,
            .next_cursor = page.continuation,
        };
    }
};

// -------------------------------------------------------------------------
// Tests: Real libsiphon FFI + Golden Vectors + Smith Fuzz
// -------------------------------------------------------------------------

test "siphon ABI version, required capabilities, and status mapping" {
    try std.testing.expect(abiVersion() >= 1);
    const caps = capabilities();
    try std.testing.expect(caps != 0);
    try std.testing.expect(hasCapability(Cap.signed_head));
    try std.testing.expect(hasCapability(Cap.head_view));
    try std.testing.expect(hasCapability(Cap.read_only_head));
    try std.testing.expect(hasCapability(Cap.volume_point_read));
    try std.testing.expect(hasCapability(Cap.volume_fenced_write));
    try std.testing.expect(hasCapability(Cap.volume_scan));

    try statusToError(c.SIPHON_OK);
    try std.testing.expectError(error.InvalidArgument, statusToError(c.SIPHON_INVALID_ARGUMENT));
    try std.testing.expectError(error.EpochFenced, statusToError(c.SIPHON_EPOCH_FENCED));
    try std.testing.expectError(error.HeadConflict, statusToError(c.SIPHON_HEAD_CONFLICT));
    try std.testing.expectError(error.Unauthorized, statusToError(c.SIPHON_UNAUTHORIZED));
    try std.testing.expectError(error.ColdSegmentUnavailable, statusToError(c.SIPHON_COLD_SEGMENT_UNAVAILABLE));
    try std.testing.expectEqual(volume_mod.VolumeError.EpochFenced, statusToVolumeError(c.SIPHON_EPOCH_FENCED));
    try std.testing.expectEqual(volume_mod.VolumeError.LeaseExpired, statusToVolumeError(c.SIPHON_EXPIRED));
}

test "siphon real Engine open, head, HeadView, ReadOnly, close, and deinit without leaks" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "siphon-db");
    const db_path = try tmp.dir.realPathFileAlloc(io, "siphon-db", gpa);
    defer gpa.free(db_path);

    const scope: [16]u8 = @splat(0x42);

    {
        var engine = try Engine.open(io, gpa, db_path);
        defer engine.deinit();

        const id1 = engine.nextRequestId();
        const id2 = engine.nextRequestId();
        try std.testing.expect(id1 >= 1 and id2 == id1 + 1);

        if (engine.head(scope)) |bytes_const| {
            var bytes = bytes_const;
            defer bytes.deinit();
            _ = bytes.slice();
        } else |_| {}

        if (engine.openHeadView(scope)) |hv_const| {
            var hv = hv_const;
            defer hv.deinit();
            if (hv.read()) |hbytes_const| {
                var hbytes = hbytes_const;
                defer hbytes.deinit();
                _ = hbytes.slice();
            } else |_| {}
        } else |_| {}

        // Unprovisioned ReadView / VolumeWriter open must reject cleanly without leaking.
        try std.testing.expectError(error.InvalidArgument, engine.openReadView(.{ .scope = scope }));
        try std.testing.expectError(error.InvalidArgument, engine.openVolumeWriter(.{ .scope = scope }, @splat(0x11), &.{}));

        try engine.close();
    }

    {
        var ro_engine = try Engine.openReadOnly(io, gpa, db_path);
        defer ro_engine.deinit();
        if (ro_engine.head(scope)) |b_const| {
            var b = b_const;
            defer b.deinit();
        } else |_| {}
        try ro_engine.close();
    }
}

test "siphon little-endian unpadded decoders match golden vectors and reject malformed sizes" {
    const gpa = std.testing.allocator;

    // 1. WireLease (72 bytes)
    var lease_bytes: [LEASE_WIRE_BYTES]u8 = undefined;
    @memset(lease_bytes[0..16], 0xAA);
    @memset(lease_bytes[16..48], 0xBB);
    std.mem.writeInt(u64, lease_bytes[48..56], 0x0102030405060708, .little);
    std.mem.writeInt(u64, lease_bytes[56..64], 1_700_000_000_123, .little);
    std.mem.writeInt(u32, lease_bytes[64..68], 42, .little);
    std.mem.writeInt(u32, lease_bytes[68..72], 99, .little);

    const wl = try decodeLease(&lease_bytes);
    try std.testing.expectEqualSlices(u8, &@as([16]u8, @splat(0xAA)), &wl.volume);
    try std.testing.expectEqualSlices(u8, &@as([32]u8, @splat(0xBB)), &wl.holder);
    try std.testing.expectEqual(@as(u64, 0x0102030405060708), wl.epoch);
    try std.testing.expectEqual(@as(u64, 1_700_000_000_123), wl.expires_ms);
    try std.testing.expectEqual(@as(u32, 42), wl.expires_logical);
    try std.testing.expectEqual(@as(u32, 99), wl.expires_node_id);
    try std.testing.expectError(error.InvalidEncoding, decodeLease(lease_bytes[0..71]));

    // 2. WireCursor (68 bytes)
    var cur_bytes: [CURSOR_WIRE_BYTES]u8 = undefined;
    @memset(cur_bytes[0..16], 0x11);
    std.mem.writeInt(u64, cur_bytes[16..24], 7, .little);
    std.mem.writeInt(u64, cur_bytes[24..32], 512, .little);
    std.mem.writeInt(u32, cur_bytes[32..36], 3, .little);
    @memset(cur_bytes[36..68], 0x22);

    const wc = try decodeCursor(&cur_bytes);
    try std.testing.expectEqual(@as(u64, 7), wc.epoch);
    try std.testing.expectEqual(@as(u64, 512), wc.sequence);
    try std.testing.expectEqual(@as(u32, 3), wc.key_epoch);
    try std.testing.expectEqualSlices(u8, &@as([32]u8, @splat(0x22)), &wc.head_hash);
    try std.testing.expectError(error.InvalidEncoding, decodeCursor(cur_bytes[0..10]));

    // 3. EpochFencedDetail
    const ef0 = try decodeEpochFenced(&.{0});
    try std.testing.expect(ef0 == .unobserved);

    var ef1_buf: [9]u8 = undefined;
    ef1_buf[0] = 1;
    std.mem.writeInt(u64, ef1_buf[1..9], 88, .little);
    const ef1 = try decodeEpochFenced(&ef1_buf);
    try std.testing.expectEqual(@as(u64, 88), ef1.observed_epoch);

    var ef2_buf: [1 + LEASE_WIRE_BYTES]u8 = undefined;
    ef2_buf[0] = 2;
    @memcpy(ef2_buf[1..], &lease_bytes);
    const ef2 = try decodeEpochFenced(&ef2_buf);
    try std.testing.expectEqual(@as(u64, 0x0102030405060708), ef2.held_lease.epoch);
    try std.testing.expectError(error.InvalidEncoding, decodeEpochFenced(&.{3}));

    // 4. DecodedScanPage golden vector with 2 rows + continuation + 76-byte cold BlobRef
    var page_buf: std.ArrayList(u8) = .empty;
    defer page_buf.deinit(gpa);
    var u32_tmp: [4]u8 = undefined;
    std.mem.writeInt(u32, &u32_tmp, 2, .little);
    try page_buf.appendSlice(gpa, &u32_tmp);

    // Row 0
    std.mem.writeInt(u32, &u32_tmp, 2, .little);
    try page_buf.appendSlice(gpa, &u32_tmp);
    try page_buf.appendSlice(gpa, "k1");
    std.mem.writeInt(u32, &u32_tmp, 2, .little);
    try page_buf.appendSlice(gpa, &u32_tmp);
    try page_buf.appendSlice(gpa, "v1");

    // Row 1
    std.mem.writeInt(u32, &u32_tmp, 2, .little);
    try page_buf.appendSlice(gpa, &u32_tmp);
    try page_buf.appendSlice(gpa, "k2");
    std.mem.writeInt(u32, &u32_tmp, 0, .little);
    try page_buf.appendSlice(gpa, &u32_tmp);

    // has_continuation = 1, "k2"
    try page_buf.append(gpa, 1);
    std.mem.writeInt(u32, &u32_tmp, 2, .little);
    try page_buf.appendSlice(gpa, &u32_tmp);
    try page_buf.appendSlice(gpa, "k2");

    // has_cold_gap = 1, 76B WireBlobRef
    try page_buf.append(gpa, 1);
    var blob_buf: [BLOB_REF_WIRE_BYTES]u8 = undefined;
    @memset(blob_buf[0..32], 0xCC);
    @memset(blob_buf[32..64], 0xDD);
    std.mem.writeInt(u32, blob_buf[64..68], 5, .little);
    std.mem.writeInt(u64, blob_buf[68..76], 4096, .little);
    try page_buf.appendSlice(gpa, &blob_buf);

    var decoded = try decodeScanPage(gpa, page_buf.items);
    defer decoded.deinit();
    try std.testing.expectEqual(@as(usize, 2), decoded.rows.len);
    try std.testing.expectEqualStrings("k1", decoded.rows[0].key);
    try std.testing.expectEqualStrings("v1", decoded.rows[0].value);
    try std.testing.expectEqualStrings("k2", decoded.rows[1].key);
    try std.testing.expectEqualStrings("", decoded.rows[1].value);
    try std.testing.expectEqualStrings("k2", decoded.continuation.?);
    try std.testing.expectEqual(@as(u32, 5), decoded.cold_gap.?.key_epoch);
    try std.testing.expectEqual(@as(u64, 4096), decoded.cold_gap.?.size);

    // Reject OOM-bomb row count
    var bomb: [16]u8 = @splat(0);
    std.mem.writeInt(u32, bomb[0..4], 0xffff_ffff, .little);
    try std.testing.expectError(error.InvalidEncoding, decodeScanPage(gpa, &bomb));
}

test "fuzz siphon binary decoders and scan page" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            var buf: [2048]u8 = undefined;
            const n = smith.slice(&buf);
            const data = buf[0..n];

            _ = decodeLease(data) catch {};
            _ = decodeCursor(data) catch {};
            _ = decodeBlobRef(data) catch {};
            _ = decodeEpochFenced(data) catch {};

            if (decodeScanPage(std.testing.allocator, data)) |page_const| {
                var page = page_const;
                page.deinit();
            } else |_| {}
        }
    }.testOne, .{});
}
