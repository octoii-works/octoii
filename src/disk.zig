//! RFC-0004 native single-writer Disk Store.
//! Layout under a dedicated Thread directory:
//!   writer.lock
//!   journal/000001.jsonl   (authoritative JSONL batches, named by starting Seq)
//!   checkpoint.json        (optional rebuildable JSON cache)
//!   blobs/<64-hex-digest>  (content-addressed binary attachments)
//!   shell/<log>            (Workspace-managed shell output logs)
const std = @import("std");
const ids = @import("ids.zig");
const ev = @import("events.zig");
const storage = @import("storage.zig");
const blobs = @import("blobs.zig");
const Allocator = std.mem.Allocator;
const Io = std.Io;
const Dir = Io.Dir;
const Digest = ids.Digest;

pub const Boundary = enum {
    blob_written,
    blob_synced,
    blob_renamed,
    blobs_synced,
    partial_line,
    journal_written,
    journal_synced,
    segments_synced,
};

pub const Roots = std.AutoHashMapUnmanaged(Digest, void);

pub const SegmentMeta = struct {
    start_seq: u64,
    end_seq: u64,
    byte_len: u64,
    last_digest: Digest = @splat(0),
    validated: bool = false,
};

fn hash(bytes: []const u8) Digest {
    var result: Digest = undefined;
    std.crypto.hash.Blake3.hash(bytes, &result, .{});
    return result;
}

fn syncDir(dir: Dir, io: Io) !void {
    const handle: Io.File = .{ .handle = dir.handle, .flags = .{ .nonblocking = false } };
    try handle.sync(io);
}

pub fn segmentName(buf: *[40]u8, start_seq: u64) []const u8 {
    return std.fmt.bufPrint(buf, "{d:0>6}.jsonl", .{start_seq}) catch unreachable;
}

fn parseSegmentName(name: []const u8) ?u64 {
    if (name.len < 12 or !std.mem.endsWith(u8, name, ".jsonl")) return null;
    const stem = name[0 .. name.len - 6];
    for (stem) |c| if (!std.ascii.isDigit(c)) return null;
    const n = std.fmt.parseInt(u64, stem, 10) catch return null;
    if (n == 0) return null;
    var canonical: [40]u8 = undefined;
    if (!std.mem.eql(u8, segmentName(&canonical, n), name)) return null;
    return n;
}

fn readFile(dir: Dir, io: Io, gpa: Allocator, name: []const u8, limit: usize) ![]u8 {
    return dir.readFileAlloc(io, name, gpa, .limited(limit + 1)) catch |err| switch (err) {
        error.FileNotFound, error.StreamTooLong => error.Corrupt,
        else => err,
    };
}

pub const Disk = struct {
    io: Io,
    gpa: Allocator,
    thread: ids.ThreadId,
    dir: Dir,
    lock: Io.File,
    journal_dir: Dir,
    objects: Dir,
    generation: u64 = 0,
    segments: std.ArrayList(SegmentMeta) = .empty,
    head_seq: u64 = 0,
    last_digest: ?Digest = null,
    prefix_digest: Digest = @splat(0),
    pending: ?struct { expected_seq: u64, end_seq: u64, digest: Digest } = null,
    /// One-shot interruption for deterministic recovery tests.
    interrupt: ?Boundary = null,
    history_reads: struct { segments: usize = 0, bytes: u64 = 0 } = .{},

    fn hit(self: *Disk, where: Boundary) !void {
        if (self.interrupt == where) {
            self.interrupt = null;
            return error.OutcomeUnknown;
        }
    }

    pub fn readCheckpointBytes(gpa: Allocator, io: Io, dir: Dir) !?[]u8 {
        return dir.readFileAlloc(io, "checkpoint.json", gpa, .limited(ev.max_checkpoint_bytes + 1)) catch |err| switch (err) {
            error.FileNotFound => null,
            error.StreamTooLong => null,
            else => return err,
        };
    }

    pub fn open(gpa: Allocator, io: Io, parent: Dir, id: ids.ThreadId) !Disk {
        const dir = try parent.openDir(io, ".", .{ .iterate = true });
        errdefer dir.close(io);
        const lock = dir.createFile(io, "writer.lock", .{ .read = true, .truncate = false, .lock = .exclusive, .lock_nonblocking = true }) catch |err| switch (err) {
            error.WouldBlock => return error.WriterBusy,
            else => return err,
        };
        errdefer lock.close(io);
        const journal_dir = try dir.createDirPathOpen(io, "journal", .{ .open_options = .{ .iterate = true } });
        errdefer journal_dir.close(io);
        const objects = try dir.createDirPathOpen(io, "blobs", .{ .open_options = .{ .iterate = true } });
        errdefer objects.close(io);

        var disk: Disk = .{
            .io = io,
            .gpa = gpa,
            .thread = id,
            .dir = dir,
            .lock = lock,
            .journal_dir = journal_dir,
            .objects = objects,
        };
        errdefer disk.segments.deinit(gpa);

        disk.generation = try disk.readGeneration();
        _ = try disk.nextGeneration();
        try disk.scanSegments();
        try disk.recoverTail();
        try disk.checkWriter();
        try syncDir(dir, io);
        return disk;
    }

    pub fn deinit(self: *Disk) void {
        self.segments.deinit(self.gpa);
        self.journal_dir.close(self.io);
        self.objects.close(self.io);
        self.lock.close(self.io);
        self.dir.close(self.io);
        self.* = undefined;
    }

    fn readGeneration(self: *const Disk) !u64 {
        var buf: [8]u8 = undefined;
        const length = try self.lock.length(self.io);
        if (length == 0) return 0;
        if (length != buf.len or try self.lock.readPositionalAll(self.io, &buf, 0) != buf.len) return error.Corrupt;
        return std.mem.readInt(u64, &buf, .big);
    }

    pub fn checkWriter(self: *const Disk) !void {
        const named = self.dir.statFile(self.io, "writer.lock", .{ .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound => return error.StaleWriter,
            else => return err,
        };
        const held = try self.lock.stat(self.io);
        if (named.kind != .file or named.inode != held.inode or held.nlink != 1) return error.StaleWriter;
        if (self.dir.openFile(self.io, "writer.lock", .{ .lock = .shared, .lock_nonblocking = true, .follow_symlinks = false })) |probe| {
            probe.close(self.io);
            return error.StaleWriter;
        } else |err| if (err != error.WouldBlock) return err;
        if (try self.readGeneration() != self.generation) return error.StaleWriter;
    }

    pub fn nextGeneration(self: *Disk) !u64 {
        try self.checkWriter();
        const generation = try std.math.add(u64, self.generation, 1);
        var buf: [8]u8 = undefined;
        std.mem.writeInt(u64, &buf, generation, .big);
        try self.lock.writePositionalAll(self.io, &buf, 0);
        try self.lock.sync(self.io);
        self.generation = generation;
        return generation;
    }

    fn scanSegments(self: *Disk) !void {
        self.segments.clearRetainingCapacity();
        var it = self.journal_dir.iterate();
        while (try it.next(self.io)) |entry| {
            if (entry.kind != .file) continue;
            const start = parseSegmentName(entry.name) orelse continue;
            if (self.segments.items.len >= 65536) return error.HistoryLimit;
            const st = try self.journal_dir.statFile(self.io, entry.name, .{ .follow_symlinks = false });
            if (st.kind != .file) return error.Corrupt;
            try self.segments.append(self.gpa, .{
                .start_seq = start,
                .end_seq = start - 1,
                .byte_len = st.size,
            });
        }
        std.mem.sort(SegmentMeta, self.segments.items, {}, struct {
            fn less(_: void, a: SegmentMeta, b: SegmentMeta) bool {
                return a.start_seq < b.start_seq;
            }
        }.less);
        for (self.segments.items, 0..) |seg, i| {
            if (i == 0 and seg.start_seq != 1) return error.Corrupt;
            if (i > 0 and seg.start_seq <= self.segments.items[i - 1].start_seq) return error.Corrupt;
        }
    }

    /// Inspect only the latest segment at open: verify committed lines, truncate
    /// any provably incomplete trailing append (missing LF at EOF), and establish
    /// authoritative `head_seq` without scanning older segments!
    fn recoverTail(self: *Disk) !void {
        while (self.segments.items.len > 0) {
            const idx = self.segments.items.len - 1;
            const seg = &self.segments.items[idx];
            var name_buf: [40]u8 = undefined;
            const fname = segmentName(&name_buf, seg.start_seq);
            const raw = try self.journal_dir.readFileAlloc(self.io, fname, self.gpa, .limited(ev.max_batch_bytes + ev.segment_bytes + 1));
            defer self.gpa.free(raw);
            self.history_reads.segments +|= 1;
            self.history_reads.bytes +|= raw.len;

            var valid_len: usize = 0;
            var expected_seq: u64 = seg.start_seq - 1;
            var prefix: ?Digest = if (seg.start_seq == 1) @as(Digest, @splat(0)) else null;
            var last_dig: ?Digest = null;
            var pos: usize = 0;
            while (pos < raw.len) {
                const nl = std.mem.findScalarPos(u8, raw, pos, '\n') orelse {
                    // Partial trailing line without LF -> provably uncommitted crash tail!
                    break;
                };
                const line = raw[pos .. nl + 1];
                var scratch = std.heap.ArenaAllocator.init(self.gpa);
                defer scratch.deinit();
                const batch = ev.decodeBatch(scratch.allocator(), line) catch |err| {
                    if (err == error.UnsupportedVersion) return error.UnsupportedVersion;
                    // Only a trailing incomplete line at the very end without LF is
                    // truncatable; a complete LF-terminated corrupt line is corruption!
                    return error.Corrupt;
                };
                if (batch.expectedSeq.value != expected_seq) return error.Corrupt;
                if (prefix) |prev| if (!std.mem.eql(u8, &prev, &batch.previous.bytes)) return error.Corrupt;
                prefix = ev.advancePrefixDigest(batch.previous.bytes, batch.digest.bytes);
                expected_seq = batch.endSeq.value;
                last_dig = batch.digest.bytes;
                valid_len = nl + 1;
                pos = nl + 1;
            }

            if (valid_len == 0) {
                // Empty or purely partial trailing segment file -> remove it under lock.
                try self.checkWriter();
                try self.journal_dir.deleteFile(self.io, fname);
                try syncDir(self.journal_dir, self.io);
                _ = self.segments.pop();
                continue;
            }
            if (valid_len < raw.len) {
                try self.checkWriter();
                const f = try self.journal_dir.openFile(self.io, fname, .{ .mode = .read_write });
                defer f.close(self.io);
                try f.setLength(self.io, valid_len);
                try f.sync(self.io);
            }
            seg.end_seq = expected_seq;
            seg.byte_len = valid_len;
            seg.last_digest = last_dig.?;
            seg.validated = true;
            self.head_seq = expected_seq;
            self.prefix_digest = prefix orelse return error.Corrupt;
            self.last_digest = last_dig;
            return;
        }
        self.head_seq = 0;
        self.last_digest = null;
        self.prefix_digest = @splat(0);
    }

    /// Read and validate all JSONL batch lines overlapping `[from_seq .. up_to_seq]`.
    /// Binary-searches segments by `start_seq` so older segments are never opened.
    pub fn readBatches(self: *Disk, arena: Allocator, from_seq: u64, up_to_seq: u64) ![]const []const u8 {
        if (up_to_seq > self.head_seq) return error.InvalidRange;
        if (self.segments.items.len == 0 or from_seq > up_to_seq) return &.{};

        // Binary search the last segment with start_seq <= from_seq.
        var lo: usize = 0;
        var hi: usize = self.segments.items.len;
        while (lo + 1 < hi) {
            const mid = lo + (hi - lo) / 2;
            if (self.segments.items[mid].start_seq <= from_seq) lo = mid else hi = mid;
        }

        var lines: std.ArrayList([]const u8) = .empty;
        var i: usize = lo;
        while (i < self.segments.items.len) : (i += 1) {
            const seg = &self.segments.items[i];
            if (seg.start_seq > up_to_seq) break;
            var name_buf: [40]u8 = undefined;
            const fname = segmentName(&name_buf, seg.start_seq);
            const raw = try self.journal_dir.readFileAlloc(self.io, fname, self.gpa, .limited(ev.max_batch_bytes + ev.segment_bytes + 1));
            defer self.gpa.free(raw);
            self.history_reads.segments +|= 1;
            self.history_reads.bytes +|= raw.len;

            var expected = seg.start_seq - 1;
            var pos: usize = 0;
            while (pos < raw.len) {
                const nl = std.mem.findScalarPos(u8, raw, pos, '\n') orelse return error.Corrupt;
                const line = raw[pos .. nl + 1];
                var check_arena = std.heap.ArenaAllocator.init(self.gpa);
                defer check_arena.deinit();
                const batch = try ev.decodeBatch(check_arena.allocator(), line);
                if (batch.expectedSeq.value != expected) return error.Corrupt;
                expected = batch.endSeq.value;
                if (batch.endSeq.value >= from_seq and batch.expectedSeq.value < up_to_seq) {
                    try lines.append(arena, try arena.dupe(u8, line));
                }
                pos = nl + 1;
            }
            seg.end_seq = expected;
            seg.byte_len = raw.len;
            seg.validated = true;
            if (i + 1 < self.segments.items.len and expected + 1 != self.segments.items[i + 1].start_seq)
                return error.Corrupt;
        }
        return lines.items;
    }

    pub fn readBlob(self: *const Disk, gpa: Allocator, key: Digest) ![]u8 {
        const name = ids.formatDigest(key);
        const data = try readFile(self.objects, self.io, gpa, &name, blobs.max_bytes);
        errdefer gpa.free(data);
        if (!std.mem.eql(u8, &key, &hash(data))) return error.Corrupt;
        return data;
    }

    pub fn writeBlob(self: *Disk, key: Digest, data: []const u8) !void {
        if (!std.mem.eql(u8, &key, &try blobs.digest(data))) return error.Corrupt;
        const name = ids.formatDigest(key);
        if (self.objects.readFileAlloc(self.io, &name, self.gpa, .limited(blobs.max_bytes + 1))) |existing| {
            defer self.gpa.free(existing);
            if (!std.mem.eql(u8, existing, data)) return error.Corrupt;
            return;
        } else |err| switch (err) {
            error.FileNotFound => {},
            error.StreamTooLong => return error.Corrupt,
            else => return err,
        }
        try self.checkWriter();
        const file = try self.objects.createFile(self.io, "pending.tmp", .{});
        defer file.close(self.io);
        try file.writePositionalAll(self.io, data, 0);
        try self.hit(.blob_written);
        try file.sync(self.io);
        try self.hit(.blob_synced);
        try self.checkWriter();
        try self.objects.rename("pending.tmp", self.objects, &name, self.io);
        try self.hit(.blob_renamed);
    }

    pub fn commit(
        self: *Disk,
        expected_seq: u64,
        end_seq: u64,
        digest: Digest,
        jsonl: []const u8,
        new_blobs: []const ev.BlobEntry,
        fault: storage.Fault,
    ) !void {
        try self.checkWriter();
        if (jsonl.len == 0 or jsonl.len > ev.max_batch_bytes or jsonl[jsonl.len - 1] != '\n') return error.InvalidRecord;
        if (end_seq <= expected_seq) return error.InvalidSequence;

        var scratch = std.heap.ArenaAllocator.init(self.gpa);
        defer scratch.deinit();
        const batch = try ev.decodeBatch(scratch.allocator(), jsonl);
        if (batch.expectedSeq.value != expected_seq or batch.endSeq.value != end_seq or
            !std.mem.eql(u8, &batch.digest.bytes, &digest)) return error.CommitConflict;

        if (self.pending) |p| {
            if (p.expected_seq != expected_seq or p.end_seq != end_seq or !std.mem.eql(u8, &p.digest, &digest))
                return error.CommitConflict;
        }

        // Reconcile idempotently if already published on disk!
        if (self.head_seq == end_seq and self.last_digest != null and std.mem.eql(u8, &self.last_digest.?, &digest)) {
            self.pending = null;
            return;
        }
        if (expected_seq != self.head_seq or !std.mem.eql(u8, &batch.previous.bytes, &self.prefix_digest)) return error.SequenceConflict;

        self.pending = .{ .expected_seq = expected_seq, .end_seq = end_seq, .digest = digest };

        // 1. Write & fsync all new blobs before appending to journal.
        for (new_blobs) |b| try self.writeBlob(b.digest, b.bytes);
        if (new_blobs.len > 0) {
            try syncDir(self.objects, self.io);
            try self.hit(.blobs_synced);
        }
        // Verify all referenced blobs are present.
        for (batch.blobs) |ref| {
            const bytes = try self.readBlob(self.gpa, ref.bytes);
            self.gpa.free(bytes);
        }

        if (fault == .before_publish) return error.OutcomeUnknown;

        // 2. Choose target segment (roll over if next line would exceed 4 MiB).
        const create_new = self.segments.items.len == 0 or
            (self.segments.items[self.segments.items.len - 1].byte_len + jsonl.len > ev.segment_bytes);
        const start_seq = if (create_new) expected_seq + 1 else self.segments.items[self.segments.items.len - 1].start_seq;
        const write_offset: u64 = if (create_new) 0 else self.segments.items[self.segments.items.len - 1].byte_len;
        var name_buf: [40]u8 = undefined;
        const fname = segmentName(&name_buf, start_seq);

        try self.checkWriter();
        const file = try self.journal_dir.createFile(self.io, fname, .{ .truncate = false });
        defer file.close(self.io);
        try file.setLength(self.io, write_offset);
        if (self.interrupt == .partial_line) {
            try file.writePositionalAll(self.io, jsonl[0 .. jsonl.len - 1], write_offset);
            try self.hit(.partial_line);
        }
        try file.writePositionalAll(self.io, jsonl, write_offset);
        try self.hit(.journal_written);
        try file.setTimestamps(self.io, .{ .modify_timestamp = .{ .new = Io.Timestamp.now(self.io, .real) } });
        try file.sync(self.io);
        try self.hit(.journal_synced);
        if (create_new) {
            try syncDir(self.journal_dir, self.io);
            try self.hit(.segments_synced);
        }

        if (create_new) {
            try self.segments.append(self.gpa, .{
                .start_seq = start_seq,
                .end_seq = end_seq,
                .byte_len = jsonl.len,
                .last_digest = digest,
                .validated = true,
            });
        } else {
            const seg = &self.segments.items[self.segments.items.len - 1];
            seg.end_seq = end_seq;
            seg.byte_len = write_offset + jsonl.len;
            seg.last_digest = digest;
            seg.validated = true;
        }
        self.head_seq = end_seq;
        self.last_digest = digest;
        self.prefix_digest = ev.advancePrefixDigest(self.prefix_digest, digest);

        if (fault == .lost_ack) return error.OutcomeUnknown;
        self.pending = null;
    }

    /// Write optional rebuildable `checkpoint.json` atomically.
    /// Failure here never revokes any committed Journal batch.
    pub fn writeCheckpoint(self: *Disk, json_bytes: []const u8) !void {
        try self.checkWriter();
        if (json_bytes.len > ev.max_checkpoint_bytes) return error.CheckpointTooLarge;
        const f = try self.dir.createFile(self.io, "checkpoint.tmp", .{});
        defer f.close(self.io);
        try f.writePositionalAll(self.io, json_bytes, 0);
        try f.setTimestamps(self.io, .{ .modify_timestamp = .{ .new = Io.Timestamp.now(self.io, .real) } });
        try f.sync(self.io);
        try self.checkWriter();
        try self.dir.rename("checkpoint.tmp", self.dir, "checkpoint.json", self.io);
        try syncDir(self.dir, self.io);
    }

    /// Sweep unreferenced blobs under exclusive writer lock after verifying all live roots.
    pub fn sweep(self: *Disk, roots: *const Roots) !usize {
        try self.checkWriter();
        if (self.pending != null) return error.PendingCommit;
        var keys = roots.keyIterator();
        while (keys.next()) |key| {
            const data = try self.readBlob(self.gpa, key.*);
            self.gpa.free(data);
        }
        var it = self.objects.iterate();
        var removed: usize = 0;
        while (try it.next(self.io)) |entry| {
            if (entry.kind != .file) continue;
            if (!std.mem.eql(u8, entry.name, "pending.tmp")) {
                if (entry.name.len != 64) continue;
                const dig = ids.parseDigest(entry.name) catch continue;
                if (roots.contains(dig)) continue;
            }
            try self.checkWriter();
            try self.objects.deleteFile(self.io, entry.name);
            removed += 1;
        }
        try syncDir(self.objects, self.io);
        return removed;
    }
};

const testing = std.testing;

test "disk journal recovers cleanly across every publication boundary and partial tail" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    const io = testing.io;
    const tid = ids.ThreadId.fromU128(7);
    const blob_data = "image-payload";
    const blob_dig = try blobs.digest(blob_data);
    const evs = [_]ev.PersistedEvent{.{
        .seq = .{ .value = 1 },
        .now_ms = .{ .value = 1 },
        .data = .{ .input_accepted = .{
            .input = ids.InputId.fromU64(1),
            .turn = ids.TurnId.fromU64(1),
            .text = "hello",
            .started_turn = true,
        } },
    }};
    const batch = try ev.encodeBatch(gpa, @splat(0), 0, &evs, &.{.{ .bytes = blob_dig }});
    defer gpa.free(batch.jsonl);
    const blob_entries = [_]ev.BlobEntry{.{ .digest = blob_dig, .bytes = blob_data }};

    for (std.enums.values(Boundary)) |boundary| {
        var tmp = testing.tmpDir(.{});
        defer tmp.cleanup();
        {
            var disk = try Disk.open(gpa, io, tmp.dir, tid);
            defer disk.deinit();
            try testing.expectError(error.WriterBusy, Disk.open(gpa, io, tmp.dir, tid));
            disk.interrupt = boundary;
            try testing.expectError(error.OutcomeUnknown, disk.commit(0, 1, batch.digest, batch.jsonl, &blob_entries, .none));
        }
        var reopened = try Disk.open(gpa, io, tmp.dir, tid);
        defer reopened.deinit();
        const published = boundary == .journal_written or boundary == .journal_synced or boundary == .segments_synced;
        try testing.expectEqual(@as(u64, if (published) 1 else 0), reopened.head_seq);
        try reopened.commit(0, 1, batch.digest, batch.jsonl, &blob_entries, .none);
        try reopened.commit(0, 1, batch.digest, batch.jsonl, &blob_entries, .none);
        try testing.expectEqual(1, reopened.head_seq);
        const got = try reopened.readBlob(gpa, blob_dig);
        defer gpa.free(got);
        try testing.expectEqualStrings(blob_data, got);
    }
}

test "stale writer is fenced across lock release and generation advance" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    const io = testing.io;
    const tid = ids.ThreadId.fromU128(9);
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var old = try Disk.open(gpa, io, tmp.dir, tid);
    defer old.deinit();
    old.lock.unlock(io);
    try testing.expectError(error.StaleWriter, old.checkWriter());
    var current = try Disk.open(gpa, io, tmp.dir, tid);
    defer current.deinit();
    try testing.expectError(error.StaleWriter, old.nextGeneration());
    try testing.expectError(error.StaleWriter, old.sweep(&.empty));
}
