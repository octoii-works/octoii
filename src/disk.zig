//! Native single-writer backend. The host supplies a private, already durable
//! Thread directory. Hold the writer lock through recovery and dispatch.
const std = @import("std");
const storage = @import("storage.zig");
const blobs = @import("blobs.zig");
const cbor = @import("state_cbor.zig");
const Allocator = std.mem.Allocator;
const Io = std.Io;
const Dir = Io.Dir;
const Digest = blobs.Digest;
const Cursor = storage.HistoryCursor;
const max_state = 9 * 1024 * 1024;
const Segment = struct { len: u64, seq: u64, hash: Digest };
const State = struct {
    version: u8 = 1,
    thread: storage.ThreadId,
    revision: u64 = 0,
    commit_id: storage.CommitId = @fromBackingInt(0),
    cursor: Cursor = .{},
    change: Digest = @splat(0),
    segments: []const Segment = &.{},
    checkpoint: []const u8 = "",
    refs: u64 = 0,
};

fn hash(bytes: []const u8) Digest {
    var result: Digest = undefined;
    std.crypto.hash.Blake3.hash(bytes, &result, .{});
    return result;
}

fn syncDir(dir: Dir, io: Io) !void {
    // The directory is opened with iteration rights for fsync on Linux.
    const handle: Io.File = .{ .handle = dir.handle, .flags = .{ .nonblocking = false } };
    try handle.sync(io);
}

fn segmentName(buf: *[40]u8, n: u64) []const u8 {
    return std.fmt.bufPrint(buf, "{d:0>6}.jsonl", .{n}) catch unreachable;
}

fn readFile(dir: Dir, io: Io, gpa: Allocator, name: []const u8, limit: usize) ![]u8 {
    return dir.readFileAlloc(io, name, gpa, .limited(limit + 1)) catch |err| switch (err) {
        error.FileNotFound, error.StreamTooLong => error.Corrupt,
        else => err,
    };
}

const Snapshot = struct {
    arena: std.heap.ArenaAllocator,
    state: State,
    fingerprint: Digest,

    fn decode(gpa: Allocator, bytes: []const u8, id: storage.ThreadId) !Snapshot {
        var arena = std.heap.ArenaAllocator.init(gpa);
        errdefer arena.deinit();
        const envelope = try cbor.decode(struct { version: u8, body: []const u8, checksum: Digest }, arena.allocator(), bytes);
        if (envelope.version != 1) return error.UnsupportedVersion;
        if (!std.mem.eql(u8, &hash(envelope.body), &envelope.checksum)) return error.Corrupt;
        const state = try cbor.decode(State, arena.allocator(), envelope.body);
        if (state.version != 1) return error.UnsupportedVersion;
        if (state.thread != id) return error.WrongThread;
        if (state.revision != @backingInt(state.commit_id) or state.checkpoint.len > storage.max_checkpoint) return error.Corrupt;
        var cursor: Cursor = .{};
        for (state.segments, 1..) |s, n| {
            if (s.len == 0 or s.len > storage.segment_bytes or s.seq <= cursor.seq or s.seq - cursor.seq > s.len) return error.Corrupt;
            cursor = .{ .segment = n, .offset = s.len, .seq = s.seq };
        }
        if (!std.meta.eql(cursor, state.cursor) or (state.revision == 0 and (cursor.seq != 0 or state.checkpoint.len != 0))) return error.Corrupt;
        return .{ .arena = arena, .state = state, .fingerprint = hash(bytes) };
    }
};

fn encode(gpa: Allocator, state: State) ![]u8 {
    const body = try cbor.encode(gpa, state);
    defer gpa.free(body);
    return cbor.encode(gpa, .{ .version = @as(u8, 1), .body = @as([]const u8, body), .checksum = hash(body) });
}

pub const Boundary = enum { blob_written, blob_synced, blob_renamed, blobs_synced, partial_line, history_written, history_synced, segments_synced, state_written, state_synced, replaced, directory_synced };

pub const Roots = std.AutoHashMapUnmanaged(Digest, void);

pub const Disk = struct {
    io: Io,
    gpa: Allocator,
    dir: Dir,
    lock: Io.File,
    generation: u64 = 0,
    pending: ?Digest = null,
    history: Dir,
    objects: Dir,
    head: Snapshot,
    /// One-shot interruption for deterministic recovery tests.
    interrupt: ?Boundary = null,
    history_reads: struct { segments: usize = 0, bytes: u64 = 0 } = .{},

    fn hit(self: *Disk, where: Boundary) !void {
        if (self.interrupt == where) {
            self.interrupt = null;
            return error.OutcomeUnknown;
        }
    }

    pub fn inspectCheckpoint(gpa: Allocator, io: Io, dir: Dir, id: storage.ThreadId) ![]u8 {
        const raw = try readFile(dir, io, gpa, "state.cbor", max_state);
        defer gpa.free(raw);
        const view = try Snapshot.decode(gpa, raw, id);
        defer view.arena.deinit();
        return gpa.dupe(u8, view.state.checkpoint);
    }

    pub fn open(gpa: Allocator, io: Io, parent: Dir, id: storage.ThreadId) !Disk {
        const dir = try parent.openDir(io, ".", .{ .iterate = true });
        errdefer dir.close(io);
        const lock = dir.createFile(io, "writer.lock", .{ .read = true, .truncate = false, .lock = .exclusive, .lock_nonblocking = true }) catch |err| switch (err) {
            error.WouldBlock => return error.WriterBusy,
            else => return err,
        };
        errdefer lock.close(io);
        const history = try dir.createDirPathOpen(io, "history", .{ .open_options = .{ .iterate = true } });
        errdefer history.close(io);
        const objects = try dir.createDirPathOpen(io, "blobs", .{ .open_options = .{ .iterate = true } });
        errdefer objects.close(io);
        var disk: Disk = .{ .io = io, .gpa = gpa, .dir = dir, .lock = lock, .history = history, .objects = objects, .head = undefined };
        disk.generation = try disk.readGeneration();
        _ = try disk.nextGeneration();
        const bytes = dir.readFileAlloc(io, "state.cbor", gpa, .limited(max_state + 1)) catch |err| switch (err) {
            error.FileNotFound => blk: {
                var it = history.iterate();
                if (try it.next(io) != null) return error.MissingState;
                const initial = try encode(gpa, .{ .thread = id });
                errdefer gpa.free(initial);
                try disk.replace(initial);
                break :blk initial;
            },
            error.StreamTooLong => return error.Corrupt,
            else => return err,
        };
        defer gpa.free(bytes);
        disk.head = try Snapshot.decode(gpa, bytes, id);
        errdefer disk.head.arena.deinit();
        try syncDir(dir, io);
        if (disk.head.state.cursor.seq != 0) {
            const tail = try disk.page(gpa, disk.head.state.revision, disk.head.state.cursor.segment);
            gpa.free(tail);
        }
        try disk.checkWriter();
        try disk.cleanTail();
        return disk;
    }

    // Only called with an authoritative, validated head and exclusive lock.
    fn cleanTail(self: *Disk) !void {
        const state = self.head.state;
        var it = self.history.iterate();
        while (try it.next(self.io)) |entry| {
            if (entry.kind != .file or entry.name.len != 12 or !std.mem.endsWith(u8, entry.name, ".jsonl")) continue;
            const number = std.fmt.parseInt(u64, entry.name[0..6], 10) catch continue;
            var buf: [40]u8 = undefined;
            if (!std.mem.eql(u8, segmentName(&buf, number), entry.name)) continue;
            if (number > state.segments.len) {
                try self.checkWriter();
                try self.history.deleteFile(self.io, entry.name);
            } else if (number == state.cursor.segment) {
                const file = try self.history.openFile(self.io, entry.name, .{ .mode = .read_write });
                defer file.close(self.io);
                const len = try file.length(self.io);
                if (len < state.cursor.offset) return error.Corrupt;
                if (len > state.cursor.offset) {
                    try self.checkWriter();
                    try file.setLength(self.io, state.cursor.offset);
                    try file.sync(self.io);
                }
            }
        }
        try syncDir(self.history, self.io);
    }

    fn readGeneration(self: *const Disk) !u64 {
        var buf: [8]u8 = undefined;
        const length = try self.lock.length(self.io);
        if (length == 0) return 0;
        if (length != buf.len or try self.lock.readPositionalAll(self.io, &buf, 0) != buf.len) return error.Corrupt;
        return std.mem.readInt(u64, &buf, .big);
    }

    /// For cooperating native writers. The path must still name this handle,
    /// the exclusive lock must exclude an independent shared open, and no
    /// intervening opener may have advanced the generation.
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

    pub fn deinit(self: *Disk) void {
        self.head.arena.deinit();
        self.history.close(self.io);
        self.objects.close(self.io);
        self.lock.close(self.io);
        self.dir.close(self.io);
        self.* = undefined;
    }

    fn replace(self: *Disk, bytes: []const u8) !void {
        try self.checkWriter();
        const f = try self.dir.createFile(self.io, "state.tmp", .{});
        defer f.close(self.io);
        try f.writePositionalAll(self.io, bytes, 0);
        try self.hit(.state_written);
        // Automatic Linux mtimes can share a clock tick across consecutive
        // commits. Stamp the private file before publication so a fast fork
        // sorts after its parent when the CLI resumes the latest Thread.
        try f.setTimestamps(self.io, .{ .modify_timestamp = .{ .new = Io.Timestamp.now(self.io, .real) } });
        try f.sync(self.io);
        try self.hit(.state_synced);
        try self.checkWriter();
        try self.dir.rename("state.tmp", self.dir, "state.cbor", self.io);
        try self.hit(.replaced);
        try syncDir(self.dir, self.io);
        try self.hit(.directory_synced);
        try self.checkWriter();
    }

    /// One pinned segment per request. Stale snapshots never fall through to
    /// a newer revision. Uncommitted tails are excluded even after a crash.
    pub fn page(self: *Disk, gpa: Allocator, revision: u64, number: u64) ![]u8 {
        const data = try self.readSegment(gpa, revision, number);
        errdefer gpa.free(data);
        const state = self.head.state;
        const i: usize = @intCast(number - 1);
        const meta = state.segments[i];
        const start: Cursor = if (i == 0) .{} else .{ .segment = i, .seq = state.segments[i - 1].seq, .offset = state.segments[i - 1].len };
        const end = storage.advance(gpa, start, data) catch |err| switch (err) {
            error.OutOfMemory, error.UnsupportedVersion => return err,
            else => return error.Corrupt,
        };
        if (end.segment != number or end.seq != meta.seq or end.offset != meta.len) return error.Corrupt;
        return data;
    }

    fn readSegment(self: *Disk, gpa: Allocator, revision: u64, number: u64) ![]u8 {
        const state = self.head.state;
        if (revision != state.revision) return error.Expired;
        if (number == 0 or number > state.segments.len) return error.NotFound;
        const i: usize = @intCast(number - 1);
        const meta = state.segments[i];
        var name: [40]u8 = undefined;
        const f = self.history.openFile(self.io, segmentName(&name, number), .{}) catch |err| switch (err) {
            error.FileNotFound => return error.Corrupt,
            else => return err,
        };
        defer f.close(self.io);
        const data = try gpa.alloc(u8, @intCast(meta.len));
        errdefer gpa.free(data);
        self.history_reads.segments +|= 1;
        self.history_reads.bytes +|= meta.len;
        if (try f.readPositionalAll(self.io, data, 0) != data.len or !std.mem.eql(u8, &meta.hash, &hash(data))) return error.Corrupt;
        return data;
    }

    /// Inclusive sequence interval. The caller owns the returned JSONL.
    /// Find the first intersecting segment without opening any older files.
    pub fn window(self: *Disk, gpa: Allocator, revision: u64, first: u64, last: u64) ![]u8 {
        const state = self.head.state;
        if (revision != state.revision) return error.Expired;
        if (first == 0 or last < first or last > state.cursor.seq) return error.InvalidRange;
        var lo: usize = 0;
        var hi = state.segments.len;
        while (lo < hi) {
            const mid = lo + (hi - lo) / 2;
            if (state.segments[mid].seq < first) lo = mid + 1 else hi = mid;
        }
        var out: std.ArrayList(u8) = .empty;
        errdefer out.deinit(gpa);
        var seq: u64 = if (lo == 0) 0 else state.segments[lo - 1].seq;
        while (seq < last) : (lo += 1) {
            const data = try self.page(gpa, revision, lo + 1);
            defer gpa.free(data);
            var rows = std.mem.tokenizeScalar(u8, data, '\n');
            while (rows.next()) |line| {
                seq += 1;
                if (seq < first) continue;
                if (line.len + 1 > storage.max_page - out.items.len) return error.PageTooLarge;
                try out.appendSlice(gpa, line);
                try out.append(gpa, '\n');
                if (seq == last) break;
            }
        }
        return out.toOwnedSlice(gpa);
    }

    /// Journal supplies the complete live set under the writer lock. Reads
    /// return owned copies, so no client borrows a file during collection.
    pub fn sweep(self: *Disk, roots: *const Roots) !usize {
        try self.checkWriter();
        if (self.pending != null) return error.PendingCommit;
        const bytes = try readFile(self.dir, self.io, self.gpa, "state.cbor", max_state);
        defer self.gpa.free(bytes);
        if (!std.mem.eql(u8, &self.head.fingerprint, &hash(bytes))) return error.CommitConflict;
        // Do not delete anything if a marked dependency is already damaged.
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
                var digest: Digest = undefined;
                _ = std.fmt.hexToBytes(&digest, entry.name) catch continue;
                if (roots.contains(digest)) continue;
            }
            try self.checkWriter();
            try self.objects.deleteFile(self.io, entry.name);
            removed += 1;
        }
        try syncDir(self.objects, self.io);
        return removed;
    }

    /// Resolve the committed identity before accessing shared content.
    pub fn readRef(self: *const Disk, gpa: Allocator, index: *const blobs.ReferenceIndex, ref: blobs.Ref) ![]u8 {
        if (index.thread != self.head.state.thread) return error.WrongThread;
        if (index.revision != self.head.state.revision) return error.Expired;
        const key = try index.resolve(ref);
        if (@backingInt(ref.id) > self.head.state.refs) return error.Corrupt;
        return self.readBlob(gpa, key);
    }

    /// Physical lookup of a known live object. Absence here is corruption.
    pub fn readBlob(self: *const Disk, gpa: Allocator, key: Digest) ![]u8 {
        const data = try readFile(self.objects, self.io, gpa, &std.fmt.bytesToHex(key, .lower), blobs.max_bytes);
        errdefer gpa.free(data);
        if (!std.mem.eql(u8, &key, &hash(data))) return error.Corrupt;
        return data;
    }

    fn writeBlob(self: *Disk, key: Digest, data: []const u8) !void {
        const name = std.fmt.bytesToHex(key, .lower);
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

    fn append(self: *Disk, arena: Allocator, c: storage.ChangeSet) ![]const Segment {
        if (c.jsonl.len == 0) return self.head.state.segments;
        if (c.after.segment > 65536) return error.HistoryLimit;
        const segments = try arena.alloc(Segment, @intCast(c.after.segment));
        @memcpy(segments[0..self.head.state.segments.len], self.head.state.segments);
        var number = c.before.segment;
        var offset: usize = @intCast(c.before.offset);
        var seq = c.before.seq;
        var rest = c.jsonl;
        while (rest.len != 0) : (number += 1) {
            const index: usize = @intCast(number - 1);
            var used: usize = 0;
            while (used < rest.len) {
                const size = (std.mem.findScalar(u8, rest[used..], '\n') orelse return error.Corrupt) + 1;
                if (offset + used + size > storage.segment_bytes) break;
                used += size;
                seq += 1;
            }
            const old = if (offset != 0) try self.readSegment(self.gpa, c.expected_revision, number) else "";
            defer self.gpa.free(old);
            if (used != 0) {
                var name: [40]u8 = undefined;
                const f = try self.history.createFile(self.io, segmentName(&name, number), .{ .truncate = false });
                defer f.close(self.io);
                try self.checkWriter();
                try f.setLength(self.io, offset);
                if (self.interrupt == .partial_line and used == rest.len) {
                    try f.writePositionalAll(self.io, rest[0 .. used - 1], offset);
                    try self.hit(.partial_line);
                }
                try f.writePositionalAll(self.io, rest[0..used], offset);
                try self.hit(.history_written);
                try f.sync(self.io);
                try self.hit(.history_synced);
                var h = std.crypto.hash.Blake3.init(.{});
                h.update(old);
                h.update(rest[0..used]);
                segments[index] = .{ .seq = seq, .len = offset + used, .hash = undefined };
                h.final(&segments[index].hash);
            }
            rest = rest[used..];
            offset = 0;
        }
        try syncDir(self.history, self.io);
        try self.hit(.segments_synced);
        return segments;
    }

    /// The journal uses revision as the per-Thread commit ID. On every retry
    /// re-read the authoritative State before touching any candidate data.
    pub fn commit(self: *Disk, c: storage.ChangeSet, attachments: *blobs.Store, fault: storage.Fault) !void {
        const state = self.head.state;
        if (c.thread != state.thread or @backingInt(c.commit_id) != c.revision or c.revision != try std.math.add(u64, c.expected_revision, 1)) return error.InvalidRevision;
        if (c.checkpoint.len > storage.max_checkpoint or c.jsonl.len > storage.max_page) return error.PageTooLarge;
        try self.checkWriter();
        var staged = std.crypto.hash.Blake3.init(.{});
        staged.update(&c.digest());
        for (attachments.refs.items) |ref| {
            if (ref.expired or !attachments.blobs.contains(ref.key)) return error.Corrupt;
            staged.update(&ref.key);
        }
        var identity: Digest = undefined;
        staged.final(&identity);
        if (self.pending) |prior| if (!std.mem.eql(u8, &prior, &identity)) return error.CommitConflict;
        const disk_bytes = try readFile(self.dir, self.io, self.gpa, "state.cbor", max_state);
        defer self.gpa.free(disk_bytes);
        const changed = !std.mem.eql(u8, &self.head.fingerprint, &hash(disk_bytes));
        // A changed head is reconcilable only for our outstanding publication.
        // Never accept a replay that would rewind a previously observed head.
        if (changed and (self.pending == null or c.expected_revision != state.revision)) return error.CommitConflict;
        if (changed or state.revision == c.revision) {
            var actual = try Snapshot.decode(self.gpa, disk_bytes, c.thread);
            errdefer actual.arena.deinit();
            if (actual.state.revision != c.revision or !std.mem.eql(u8, &actual.state.change, &c.digest()) or !std.meta.eql(actual.state.cursor, c.after)) return error.CommitConflict;
            // Recover a lost confirmation only after rechecking every touched
            // segment and staged payload against the published snapshot.
            var view = self.*;
            view.head = actual;
            if (c.after.seq != 0) {
                var number = c.before.segment;
                while (number <= c.after.segment) : (number += 1) {
                    const page_bytes = try view.page(self.gpa, c.revision, number);
                    self.gpa.free(page_bytes);
                }
            }
            var keys = attachments.blobs.keyIterator();
            while (keys.next()) |key| {
                const data = try self.readBlob(self.gpa, key.*);
                self.gpa.free(data);
            }
            try syncDir(self.dir, self.io);
            try self.checkWriter();
            self.pending = null;
            self.head.arena.deinit();
            self.head = actual;
            return;
        }
        if (c.expected_revision != state.revision or !std.meta.eql(state.cursor, c.before)) return error.RevisionConflict;
        if (!std.meta.eql(try storage.advance(self.gpa, c.before, c.jsonl), c.after)) return error.CursorConflict;
        var temp = std.heap.ArenaAllocator.init(self.gpa);
        defer temp.deinit();
        const arena = temp.allocator();
        if (c.jsonl.len == 0 and c.before.seq != 0) {
            const tail = try self.readSegment(self.gpa, c.expected_revision, c.before.segment);
            self.gpa.free(tail);
        }
        self.pending = identity;
        var it = attachments.blobs.iterator();
        while (it.next()) |entry| {
            if (!std.mem.eql(u8, entry.key_ptr, &try blobs.digest(entry.value_ptr.bytes))) return error.Corrupt;
            try self.writeBlob(entry.key_ptr.*, entry.value_ptr.bytes);
        }
        try syncDir(self.objects, self.io);
        try self.hit(.blobs_synced);
        const segments = try self.append(arena, c);
        const bytes = try encode(arena, .{ .thread = c.thread, .revision = c.revision, .commit_id = c.commit_id, .cursor = c.after, .change = c.digest(), .segments = segments, .checkpoint = c.checkpoint, .refs = try std.math.add(u64, state.refs, attachments.refs.items.len) });
        var next = try Snapshot.decode(self.gpa, bytes, c.thread);
        errdefer next.arena.deinit();
        if (fault == .before_publish) return error.OutcomeUnknown;
        try self.replace(bytes);
        if (fault == .lost_ack) return error.OutcomeUnknown;
        self.head.arena.deinit();
        self.head = next;
        self.pending = null;
    }
};

/// Build a large committed fixture without measuring the append path.
pub fn installWindowFixture(d: *Disk, checkpoint: []const u8) !void {
    if (!@import("builtin").is_test) @compileError("Test only");
    const row_bytes = 168;
    const per_segment = storage.segment_bytes / row_bytes;
    const count = 100000;
    var segments: [(count + per_segment - 1) / per_segment]Segment = undefined;
    const data = try d.gpa.alloc(u8, storage.segment_bytes);
    defer d.gpa.free(data);
    var seq: usize = 0;
    for (&segments, 1..) |*meta, number| {
        const n: usize = @min(per_segment, count - seq);
        for (0..n) |i| {
            seq += 1;
            const row = data[i * row_bytes ..][0..row_bytes];
            @memset(row, ' ');
            _ = try std.fmt.bufPrint(row, "{{\"v\":1,\"seq\":\"{d}\",\"id\":\"{d}\",\"type\":\"assistant\",\"message\":{{\"assistant\":\"reply {d}\"}}}}", .{ seq, seq, seq });
            row[row_bytes - 1] = '\n';
        }
        const bytes = data[0 .. n * row_bytes];
        var name: [40]u8 = undefined;
        const f = try d.history.createFile(d.io, segmentName(&name, number), .{});
        defer f.close(d.io);
        try f.writePositionalAll(d.io, bytes, 0);
        try f.sync(d.io);
        meta.* = .{ .len = bytes.len, .seq = seq, .hash = hash(bytes) };
    }
    try syncDir(d.history, d.io);
    const bytes = try encode(d.gpa, .{
        .thread = d.head.state.thread,
        .revision = 1,
        .commit_id = @fromBackingInt(1),
        .segments = &segments,
        .checkpoint = checkpoint,
        .cursor = .{ .seq = count, .segment = segments.len, .offset = segments[segments.len - 1].len },
    });
    defer d.gpa.free(bytes);
    try d.replace(bytes);
}

const testing = std.testing;
const event = "{\"v\":1,\"seq\":\"1\",\"id\":\"u1\",\"type\":\"input\"}\n";
const change: storage.ChangeSet = .{ .thread = @fromBackingInt(7), .commit_id = @fromBackingInt(1), .expected_revision = 0, .revision = 1, .before = .{}, .after = .{ .offset = event.len, .seq = 1 }, .jsonl = event, .checkpoint = "checkpoint" };

test "interruption at each publication boundary leaves a single complete revision" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    const io = testing.io;
    for (std.enums.values(Boundary)) |boundary| {
        var tmp = testing.tmpDir(.{});
        defer tmp.cleanup();
        var attachments: blobs.Store = .{};
        defer attachments.deinit(gpa);
        const ref = try attachments.put(gpa, "image");
        {
            var disk = try Disk.open(gpa, io, tmp.dir, change.thread);
            defer disk.deinit();
            try testing.expectError(error.WriterBusy, Disk.open(gpa, io, tmp.dir, change.thread));
            disk.interrupt = boundary;
            try testing.expectError(error.OutcomeUnknown, disk.commit(change, &attachments, .none));
        }
        var restored = try Disk.open(gpa, io, tmp.dir, change.thread);
        defer restored.deinit();
        try testing.expectEqual(@as(u64, if (boundary == .replaced or boundary == .directory_synced) 1 else 0), restored.head.state.revision);
        try restored.commit(change, &attachments, .none);
        try restored.commit(change, &attachments, .none);
        const page_bytes = try restored.page(gpa, 1, 1);
        defer gpa.free(page_bytes);
        try testing.expectEqualStrings(event, page_bytes);
        const bytes = try restored.readBlob(gpa, ref.digest);
        defer gpa.free(bytes);
        try testing.expectEqualStrings("image", bytes);
    }
}

test "cross-segment partial append, pinned window and corruption isolation" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    const io = testing.io;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var attachments: blobs.Store = .{};
    defer attachments.deinit(gpa);
    const data = try gpa.alloc(u8, storage.segment_bytes + 256);
    defer gpa.free(data);
    for (0..64) |i| {
        const line = data[i * storage.max_line ..][0..storage.max_line];
        @memset(line, ' ');
        _ = try std.fmt.bufPrint(line, "{{\"v\":1,\"type\":\"input\",\"id\":\"u{d}\",\"seq\":\"{d}\"}}", .{ i + 1, i + 1 });
        line[line.len - 1] = '\n';
    }
    const tail = "{\"v\":1,\"type\":\"input\",\"id\":\"u65\",\"seq\":\"65\",\"text\":\"你好\"}\n";
    @memcpy(data[storage.segment_bytes..][0..tail.len], tail);
    var c = change;
    c.jsonl = data[0 .. storage.segment_bytes + tail.len];
    c.after = .{ .segment = 2, .seq = 65, .offset = tail.len };
    {
        var d = try Disk.open(gpa, io, tmp.dir, c.thread);
        defer d.deinit();
        d.interrupt = .partial_line;
        try testing.expectError(error.OutcomeUnknown, d.commit(c, &attachments, .none));
    }
    {
        var d = try Disk.open(gpa, io, tmp.dir, c.thread);
        defer d.deinit();
        try testing.expectEqual(0, d.head.state.revision);
        try d.commit(c, &attachments, .none);
        var changed = c;
        changed.checkpoint = "other";
        try testing.expectError(error.CommitConflict, d.commit(changed, &attachments, .none));
        const pair = try d.window(gpa, 1, 64, 65);
        defer gpa.free(pair);
        try testing.expectEqualStrings(c.jsonl[63 * storage.max_line ..], pair);
    }
    const old = try tmp.dir.createFile(io, "history/000001.jsonl", .{});
    old.close(io);
    {
        var d = try Disk.open(gpa, io, tmp.dir, c.thread);
        defer d.deinit();
        const latest = try d.window(gpa, 1, 65, 65);
        defer gpa.free(latest);
        try testing.expectEqualStrings(tail, latest);
        try testing.expectError(error.Corrupt, d.window(gpa, 1, 1, 1));
    }
    const last = try tmp.dir.createFile(io, "history/000002.jsonl", .{});
    last.close(io);
    try testing.expectError(error.Corrupt, Disk.open(gpa, io, tmp.dir, c.thread));
    try tmp.dir.deleteFile(io, "state.cbor");
    try testing.expectError(error.MissingState, Disk.open(gpa, io, tmp.dir, c.thread));
}

test "State version and checksum are validated before cleanup" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    const io = testing.io;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var d = try Disk.open(gpa, io, tmp.dir, change.thread);
    d.deinit();
    const file = try tmp.dir.openFile(io, "state.cbor", .{ .mode = .read_write });
    defer file.close(io);
    try file.writePositionalAll(io, "\x02", 1);
    try testing.expectError(error.UnsupportedVersion, Disk.open(gpa, io, tmp.dir, change.thread));
    try file.writePositionalAll(io, "\x01", 1);
    try testing.expectError(error.WrongThread, Disk.open(gpa, io, tmp.dir, @fromBackingInt(98)));
    const pos = try file.length(io) - 1;
    var last: [1]u8 = undefined;
    _ = try file.readPositionalAll(io, &last, pos);
    last[0] ^= 1;
    try file.writePositionalAll(io, &last, pos);
    try testing.expectError(error.Corrupt, Disk.open(gpa, io, tmp.dir, change.thread));
}

test "fuzz native State decoding" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var buf: [1024]u8 = undefined;
            const data = buf[0..smith.slice(&buf)];
            var arena = std.heap.ArenaAllocator.init(testing.allocator);
            defer arena.deinit();
            if (cbor.decode(State, arena.allocator(), data)) |value| {
                const encoded = try encode(arena.allocator(), value);
                var snap = Snapshot.decode(testing.allocator, encoded, value.thread) catch return;
                snap.arena.deinit();
            } else |_| {}
            var snap = Snapshot.decode(testing.allocator, data, change.thread) catch return;
            snap.arena.deinit();
        }
    }.check, .{});
}

test "lost lock and handoff fence a stale writer even without a revision change" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    const io = testing.io;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var old = try Disk.open(gpa, io, tmp.dir, change.thread);
    defer old.deinit();
    old.lock.unlock(io);
    try testing.expectError(error.StaleWriter, old.checkWriter());
    var current = try Disk.open(gpa, io, tmp.dir, change.thread);
    defer current.deinit();
    var attachments: blobs.Store = .{};
    defer attachments.deinit(gpa);
    try testing.expectError(error.StaleWriter, old.nextGeneration());
    try testing.expectError(error.StaleWriter, old.commit(change, &attachments, .none));
    try testing.expectError(error.StaleWriter, old.sweep(&.empty));
    try current.commit(change, &attachments, .none);
    try testing.expectError(error.StaleWriter, old.commit(change, &attachments, .none));
    try tmp.dir.rename("writer.lock", tmp.dir, "retired.lock", io);
    const replacement = try tmp.dir.createFile(io, "writer.lock", .{});
    replacement.close(io);
    try testing.expectError(error.StaleWriter, current.checkWriter());
}

test "unknown publication protects candidates and rechecks bytes before acknowledgement" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    const io = testing.io;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(gpa, io, tmp.dir, change.thread);
    defer disk.deinit();
    var attachments: blobs.Store = .{};
    defer attachments.deinit(gpa);
    const ref = try attachments.put(gpa, "pending");
    try testing.expectError(error.OutcomeUnknown, disk.commit(change, &attachments, .before_publish));
    try testing.expectError(error.PendingCommit, disk.sweep(&.empty));
    var other = change;
    other.checkpoint = "other";
    try testing.expectError(error.CommitConflict, disk.commit(other, &attachments, .none));
    var empty: blobs.Store = .{};
    try testing.expectError(error.CommitConflict, disk.commit(change, &empty, .none));
    try testing.expectError(error.OutcomeUnknown, disk.commit(change, &attachments, .lost_ack));
    try disk.objects.deleteFile(io, &std.fmt.bytesToHex(ref.digest, .lower));
    try testing.expectError(error.Corrupt, disk.commit(change, &attachments, .none));
    try disk.writeBlob(ref.digest, "pending");
    const shortened = try disk.history.createFile(io, "000001.jsonl", .{});
    shortened.close(io);
    try testing.expectError(error.Corrupt, disk.commit(change, &attachments, .none));
    try testing.expectEqual(0, disk.head.state.revision);
}

test "reference expiry, missing content and incomplete collection marks remain distinct" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    const io = testing.io;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(gpa, io, tmp.dir, change.thread);
    defer disk.deinit();
    var attachments: blobs.Store = .{};
    defer attachments.deinit(gpa);
    const a = try attachments.put(gpa, "shared");
    const b = try attachments.put(gpa, "shared");
    const c = try attachments.put(gpa, "other");
    try disk.commit(change, &attachments, .none);
    var index: blobs.ReferenceIndex = .{ .thread = change.thread, .revision = 1 };
    defer index.deinit(gpa);
    try index.retain(gpa, a);
    try index.retain(gpa, b);
    try index.expire(a);
    try testing.expectError(error.NotFound, disk.readRef(gpa, &index, c));
    try testing.expectError(error.Expired, disk.readRef(gpa, &index, a));
    try testing.expectError(error.Corrupt, index.retain(gpa, a));
    var roots: Roots = .empty;
    defer roots.deinit(gpa);
    try index.mark(gpa, &roots);
    try testing.expectEqual(1, roots.count());
    const bytes = try disk.readRef(gpa, &index, b);
    defer gpa.free(bytes);
    try disk.objects.deleteFile(io, &std.fmt.bytesToHex(b.digest, .lower));
    try testing.expectError(error.Corrupt, disk.readRef(gpa, &index, b));
    try testing.expectError(error.Expired, disk.readRef(gpa, &index, a));
    try testing.expectError(error.Corrupt, disk.sweep(&roots));
    const intact = try disk.readBlob(gpa, c.digest);
    defer gpa.free(intact);
    try testing.expectEqualStrings("other", intact);
    try testing.expectEqualStrings("shared", bytes);
}

test "an older valid State cannot rewind a writer through a duplicate commit" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    const io = testing.io;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(gpa, io, tmp.dir, change.thread);
    defer disk.deinit();
    var attachments: blobs.Store = .{};
    defer attachments.deinit(gpa);
    try disk.commit(change, &attachments, .none);
    const old = try readFile(tmp.dir, io, gpa, "state.cbor", max_state);
    defer gpa.free(old);
    var next = change;
    next.commit_id = @fromBackingInt(2);
    next.expected_revision = 1;
    next.revision = 2;
    next.before = change.after;
    next.jsonl = "";
    next.checkpoint = "hook";
    try disk.commit(next, &attachments, .none);
    try disk.replace(old);
    try testing.expectError(error.CommitConflict, disk.commit(change, &attachments, .none));
    try testing.expectError(error.CommitConflict, disk.sweep(&.empty));
    try testing.expectEqual(2, disk.head.state.revision);
}
