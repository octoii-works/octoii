//! Single-writer, transactional memory host. Each published revision owns one
//! immutable JSONL page and the Thread's opaque context/checkpoint bytes.
//! Segment boundaries are logical. A page may span several segments.
const std = @import("std");
const Allocator = std.mem.Allocator;
const testing = std.testing;

pub const ThreadId = enum(u64) { _ };
pub const OperationId = enum(u64) { _ };
pub const CommitId = enum(u64) { _ };
pub const segment_bytes = 4 * 1024 * 1024;
pub const max_line = 64 * 1024;
pub const max_page = 8 * 1024 * 1024;
pub const max_checkpoint = 8 * 1024 * 1024;

pub const HistoryCursor = struct {
    segment: u64 = 1,
    offset: u64 = 0,
    seq: u64 = 0,

    fn validate(self: HistoryCursor) !void {
        if (self.segment == 0 or (self.seq == 0 and self.segment != 1) or
            (self.seq == 0) != (self.offset == 0) or self.offset > segment_bytes or
            (self.seq != 0 and self.segment > self.seq)) return error.InvalidCursor;
    }

    pub fn encode(self: HistoryCursor, buf: *[28]u8) ![]const u8 {
        try self.validate();
        buf[0] = 0x83;
        var n: usize = 1;
        for ([_]u64{ self.segment, self.offset, self.seq }) |v| {
            if (v < 24) {
                buf[n] = @intCast(v);
                n += 1;
                continue;
            }
            inline for (.{ u8, u16, u32, u64 }, 0..) |T, i| {
                if (v <= std.math.maxInt(T)) {
                    buf[n] = 24 + i;
                    n += 1;
                    std.mem.writeInt(T, buf[n..][0..@sizeOf(T)], @intCast(v), .big);
                    n += @sizeOf(T);
                    break;
                }
            }
        }
        return buf[0..n];
    }

    pub fn decode(bytes: []const u8) !HistoryCursor {
        if (bytes.len < 4 or bytes.len > 28 or bytes[0] != 0x83) return error.InvalidCursor;
        var rest = bytes[1..];
        var result: HistoryCursor = .{};
        for ([_]*u64{ &result.segment, &result.offset, &result.seq }) |field| {
            if (rest.len == 0) return error.InvalidCursor;
            const tag = rest[0];
            rest = rest[1..];
            if (tag < 24) {
                field.* = tag;
                continue;
            }
            if (tag > 27) return error.InvalidCursor;
            const count = @as(usize, 1) << @intCast(tag - 24);
            if (rest.len < count) return error.InvalidCursor;
            field.* = 0;
            for (rest[0..count]) |b| field.* = (field.* << 8) | b;
            rest = rest[count..];
        }
        var buf: [28]u8 = undefined;
        if (!std.mem.eql(u8, bytes, try result.encode(&buf))) return error.InvalidCursor;
        return result;
    }
};

fn validateLine(gpa: Allocator, line: []const u8, seq: u64) !void {
    if (!std.unicode.utf8ValidateSlice(line)) return error.InvalidRecord;
    var scanner = std.json.Scanner.initCompleteInput(gpa, line);
    defer scanner.deinit();
    var count: usize = 0;
    while (true) {
        const token = scanner.next() catch |err| switch (err) {
            error.OutOfMemory => return error.OutOfMemory,
            else => return error.InvalidRecord,
        };
        if (token == .end_of_document) break;
        count += 1;
        if (scanner.stackHeight() > 64 or count > 8192) return error.RecordTooComplex;
    }
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const value = std.json.parseFromSliceLeaky(std.json.Value, arena.allocator(), line, .{ .duplicate_field_behavior = .@"error" }) catch |err| switch (err) {
        error.OutOfMemory => return error.OutOfMemory,
        else => return error.InvalidRecord,
    };
    if (value != .object) return error.InvalidRecord;
    const obj = value.object;
    const v = obj.get("v") orelse return error.InvalidRecord;
    if (v != .integer or v.integer != 1) return error.UnsupportedVersion;
    for ([_][]const u8{ "id", "type", "seq" }) |key| {
        const item = obj.get(key) orelse return error.InvalidRecord;
        if (item != .string or item.string.len == 0) return error.InvalidRecord;
    }
    var digits: [20]u8 = undefined;
    const expected = std.fmt.bufPrint(&digits, "{d}", .{seq}) catch unreachable;
    if (!std.mem.eql(u8, obj.get("seq").?.string, expected)) return error.InvalidSequence;
}

/// Validate and compute the target cursor before constructing a ChangeSet.
pub fn advance(gpa: Allocator, base: HistoryCursor, jsonl: []const u8) !HistoryCursor {
    try base.validate();
    if (jsonl.len > max_page) return error.PageTooLarge;
    var cursor = base;
    var rest = jsonl;
    while (rest.len != 0) {
        const end = std.mem.findScalar(u8, rest, '\n') orelse return error.IncompleteLine;
        if (end >= max_line) return error.LineTooLong;
        cursor.seq = try std.math.add(u64, cursor.seq, 1);
        try validateLine(gpa, rest[0..end], cursor.seq);
        if (cursor.offset + end + 1 > segment_bytes) {
            cursor.segment = try std.math.add(u64, cursor.segment, 1);
            cursor.offset = 0;
        }
        cursor.offset += end + 1;
        rest = rest[end + 1 ..];
    }
    return cursor;
}

pub const ChangeSet = struct {
    thread: ThreadId,
    commit_id: CommitId,
    expected_revision: u64,
    revision: u64,
    before: HistoryCursor,
    after: HistoryCursor,
    jsonl: []const u8 = "",
    checkpoint: []const u8 = "",

    pub fn digest(self: ChangeSet) [32]u8 {
        var h = std.crypto.hash.sha2.Sha256.init(.{});
        for ([_]u64{
            @backingInt(self.thread),
            @backingInt(self.commit_id),
            self.expected_revision,
            self.revision,
            self.before.segment,
            self.before.offset,
            self.before.seq,
            self.after.segment,
            self.after.offset,
            self.after.seq,
            self.jsonl.len,
            self.checkpoint.len,
        }) |v| {
            var buf: [8]u8 = undefined;
            std.mem.writeInt(u64, &buf, v, .big);
            h.update(&buf);
        }
        h.update(self.jsonl);
        h.update(self.checkpoint);
        return h.finalResult();
    }
};

pub const Load = struct {
    thread: ThreadId,
    operation: OperationId,
    revision: u64,
    /// Fetch one earlier commit's history page within the selected snapshot.
    page_revision: ?u64 = null,
};

pub const Loaded = struct {
    request: Load,
    commit_id: ?CommitId,
    cursor: HistoryCursor,
    checkpoint: []const u8,
    page_start: HistoryCursor,
    page_end: HistoryCursor,
    jsonl: []const u8,
};

pub const Ack = struct {
    thread: ThreadId,
    commit_id: CommitId,
    revision: u64,
    cursor: HistoryCursor,
    duplicate: bool,
};

/// Storage operations are scoped to one serialized host connection. The host
/// must drain old replies before reconnecting a restored Journal.
pub const Request = struct {
    thread: ThreadId,
    operation: OperationId,
    revision: u64,
};
pub const Head = struct {
    revision: u64,
    cursor: HistoryCursor,
    digest: ?[32]u8,
};
pub const Effect = union(enum) {
    load: struct { request: Request, target: union(enum) { head, page: u64 } },
    commit: struct {
        request: Request,
        change: ChangeSet,
        // The host persists referenced objects before moving the head.
        attachments: *const @import("blobs.zig").Store,
    },
};
pub const Event = union(enum) {
    loaded: struct {
        request: Request,
        result: union(enum) { page: Loaded, head: Head, missing, expired, failed, corrupt },
    },
    committed: struct { request: Request, ack: Ack },
    commit_failed: struct { request: Request, outcome: enum { unpublished, unknown } },

    pub fn identity(self: Event) Request {
        return switch (self) {
            inline else => |reply| reply.request,
        };
    }
};

pub const Fault = enum { none, before_publish, lost_ack };
pub const Resolution = enum { retry, published };

const Entry = struct {
    format: u8 = 1,
    change: ChangeSet,
    digest: [32]u8,

    fn verify(self: Entry, thread: ThreadId, revision: u64) !void {
        if (self.format != 1) return error.UnsupportedVersion;
        const c = self.change;
        if (c.thread != thread or c.revision != revision or c.jsonl.len > max_page or c.checkpoint.len > max_checkpoint or
            !std.mem.eql(u8, &self.digest, &c.digest())) return error.Corrupt;
    }
};

pub const Store = struct {
    thread: ThreadId,
    entries: std.ArrayList(Entry) = .empty,
    ids: std.AutoHashMapUnmanaged(CommitId, u64) = .empty,
    pending: ?[32]u8 = null,
    uncertain: bool = false,

    pub fn deinit(self: *Store, gpa: Allocator) void {
        for (self.entries.items) |entry| {
            gpa.free(entry.change.jsonl);
            gpa.free(entry.change.checkpoint);
        }
        self.entries.deinit(gpa);
        self.ids.deinit(gpa);
        self.* = .{ .thread = self.thread };
    }

    pub fn revision(self: *const Store) u64 {
        return self.entries.items.len;
    }

    fn entryAt(self: *const Store, rev: u64) !ChangeSet {
        if (rev == 0 or rev > self.revision()) return error.NotFound;
        const entry = self.entries.items[@intCast(rev - 1)];
        try entry.verify(self.thread, rev);
        return entry.change;
    }

    /// Slices are immutable and valid until Store.deinit, including across appends.
    pub fn load(self: *const Store, req: Load) !Loaded {
        if (req.thread != self.thread) return error.WrongThread;
        const page = req.page_revision orelse req.revision;
        if (page > req.revision or (page == 0 and req.revision != 0)) return error.InvalidRange;
        if (req.revision == 0) return .{
            .request = req,
            .commit_id = null,
            .cursor = .{},
            .checkpoint = "",
            .page_start = .{},
            .page_end = .{},
            .jsonl = "",
        };
        const head = try self.entryAt(req.revision);
        const data = if (page == req.revision) head else try self.entryAt(page);
        return .{
            .request = req,
            .commit_id = head.commit_id,
            .cursor = head.after,
            .checkpoint = head.checkpoint,
            .page_start = data.before,
            .page_end = data.after,
            .jsonl = data.jsonl,
        };
    }

    /// Return the authoritative latest head, never a historical read.
    pub fn headState(self: *const Store) !Head {
        const rev = self.revision();
        if (rev == 0) return .{ .revision = 0, .cursor = .{}, .digest = null };
        const change = try self.entryAt(rev);
        return .{ .revision = rev, .cursor = change.after, .digest = change.digest() };
    }

    pub fn pageAt(self: *const Store, seq: u64) !u64 {
        if (seq == 0) return error.InvalidRange;
        var low: u64 = 1;
        var high = self.revision();
        while (low < high) {
            const mid = low + (high - low) / 2;
            if ((try self.entryAt(mid)).after.seq < seq) low = mid + 1 else high = mid;
        }
        const entry = try self.entryAt(low);
        if (entry.before.seq >= seq or entry.after.seq < seq) return error.NotFound;
        return low;
    }

    fn checkBase(self: *const Store, c: ChangeSet) !void {
        if (c.expected_revision != self.revision()) return error.RevisionConflict;
        const base: HistoryCursor = if (self.revision() == 0) .{} else (try self.entryAt(self.revision())).after;
        if (!std.meta.eql(c.before, base)) return error.CursorConflict;
    }

    pub fn commit(self: *Store, gpa: Allocator, c: ChangeSet) !Ack {
        return self.commitWithFault(gpa, c, .none);
    }

    pub fn commitWithFault(self: *Store, gpa: Allocator, c: ChangeSet, fault: Fault) !Ack {
        if (self.uncertain) return error.ReconcileRequired;
        if (c.thread != self.thread) return error.WrongThread;
        if (c.jsonl.len > max_page or c.checkpoint.len > max_checkpoint) return error.PageTooLarge;
        if (c.revision != try std.math.add(u64, c.expected_revision, 1)) return error.InvalidRevision;
        const digest = c.digest();
        if (self.pending) |pending| if (!std.mem.eql(u8, &pending, &digest)) return error.CommitConflict;
        var ack: Ack = .{ .thread = c.thread, .commit_id = c.commit_id, .revision = c.revision, .cursor = c.after, .duplicate = false };
        if (self.ids.get(c.commit_id)) |rev| {
            const previous = try self.entryAt(rev);
            if (!std.mem.eql(u8, &digest, &previous.digest())) return error.CommitConflict;
            if (rev != self.revision()) return error.RevisionConflict;
            ack.duplicate = true;
            return ack;
        }
        try self.checkBase(c);
        if (!std.meta.eql(try advance(gpa, c.before, c.jsonl), c.after)) return error.CursorConflict;

        if (self.entries.items.len >= 1 << 28) return error.StoreFull;
        var published = false;
        var candidate = c;
        candidate.jsonl = try gpa.dupe(u8, c.jsonl);
        errdefer if (!published) gpa.free(candidate.jsonl);
        candidate.checkpoint = try gpa.dupe(u8, c.checkpoint);
        errdefer if (!published) gpa.free(candidate.checkpoint);
        try self.entries.ensureUnusedCapacity(gpa, 1);
        try self.ids.ensureUnusedCapacity(gpa, 1);
        if (fault == .before_publish) {
            self.pending = digest;
            self.uncertain = true;
            return error.OutcomeUnknown;
        }
        // No fallible work between publishing the page and indexing its identity.
        self.entries.appendAssumeCapacity(.{ .change = candidate, .digest = digest });
        self.ids.putAssumeCapacityNoClobber(c.commit_id, c.revision);
        published = true;
        if (fault == .lost_ack) {
            self.pending = digest;
            self.uncertain = true;
            return error.OutcomeUnknown;
        }
        self.pending = null;
        return ack;
    }

    /// A live Thread may complete its pending confirmation once. A restarted
    /// Thread restores the checkpoint and must never redispatch a whole batch.
    pub fn reconcile(self: *Store, c: ChangeSet) !Resolution {
        const pending = self.pending orelse return error.NoPendingCommit;
        if (c.jsonl.len > max_page or c.checkpoint.len > max_checkpoint or
            !std.mem.eql(u8, &pending, &c.digest())) return error.CommitConflict;
        if (self.revision() == c.revision) {
            const head = try self.entryAt(c.revision);
            if (!std.mem.eql(u8, &pending, &head.digest())) return error.CommitConflict;
            self.pending = null;
            self.uncertain = false;
            return .published;
        }
        try self.checkBase(c);
        self.uncertain = false;
        return .retry;
    }
};

const first_line = "{\"v\":1,\"seq\":\"1\",\"id\":\"u1\",\"type\":\"input\",\"text\":\"hello\"}\n";
const first: ChangeSet = .{
    .thread = @fromBackingInt(1),
    .commit_id = @fromBackingInt(10),
    .expected_revision = 0,
    .revision = 1,
    .before = .{},
    .after = .{ .offset = first_line.len, .seq = 1 },
    .jsonl = first_line,
    .checkpoint = "pending",
};
const request: Load = .{ .thread = first.thread, .operation = @fromBackingInt(8), .revision = 1 };

test "canonical RFC cursor vectors, truncation, invalid types and overlong encoding" {
    var buf: [28]u8 = undefined;
    for ([_]HistoryCursor{
        .{},
        .{ .segment = 7, .offset = 4096, .seq = 42 },
        .{ .segment = 65536, .offset = 24, .seq = std.math.maxInt(u64) },
    }, [_][]const u8{
        "\x83\x01\x00\x00",
        "\x83\x07\x19\x10\x00\x18\x2a",
        "\x83\x1a\x00\x01\x00\x00\x18\x18\x1b" ++ @as([8]u8, @splat('\xff')),
    }) |cursor, bytes| {
        try testing.expectEqualSlices(u8, bytes, try cursor.encode(&buf));
        try testing.expectEqual(cursor, try HistoryCursor.decode(bytes));
        for (0..bytes.len) |n| try testing.expectError(error.InvalidCursor, HistoryCursor.decode(bytes[0..n]));
    }
    for ([_][]const u8{
        "\x83\x00\x00\x00",
        "\x83\x02\x00\x00",
        "\x83\x18\x01\x00\x00",
        "\x83\x01\x00\x00\x00",
        "\x83\x01\x00\x1c",
        "\x83\x01\x00\x01",
    }) |b|
        try testing.expectError(error.InvalidCursor, HistoryCursor.decode(b));
}

test "invalid candidates never publish" {
    const gpa = testing.allocator;
    var store: Store = .{ .thread = first.thread };
    defer store.deinit(gpa);
    var c = first;
    for ([_][]const u8{
        first_line[0 .. first_line.len - 1],
        "\n",
        "{}\n",
        "\xff\n",
        first_line ++ first_line,
        "{\"v\":1,\"seq\":1,\"id\":\"a\",\"type\":\"b\"}\n",
        "{\"v\":1,\"seq\":\"01\",\"id\":\"a\",\"type\":\"b\"}\n",
        "{\"v\":1,\"seq\":\"1\",\"id\":\"a\",\"id\":\"b\",\"type\":\"b\"}\n",
        @as([65]u8, @splat('[')) ++ @as([65]u8, @splat(']')) ++ "\n",
        @as([max_line]u8, @splat('x')) ++ "\n",
    }) |bad| {
        c.jsonl = bad;
        _ = store.commit(gpa, c) catch continue;
        return error.AcceptedInvalidRecord;
    }
    c = first;
    c.after.offset -= 1;
    try testing.expectError(error.CursorConflict, store.commit(gpa, c));
    c = first;
    c.expected_revision = std.math.maxInt(u64);
    try testing.expectError(error.Overflow, store.commit(gpa, c));
    try testing.expectError(error.Overflow, advance(gpa, .{ .offset = 1, .seq = std.math.maxInt(u64) }, first_line));
    try testing.expectEqual(0, store.revision());
}

test "lost acknowledgement, duplicate, checkpoint-only commit and pinned reads" {
    const gpa = testing.allocator;
    var store: Store = .{ .thread = first.thread };
    defer store.deinit(gpa);
    try testing.expectError(error.OutcomeUnknown, store.commitWithFault(gpa, first, .lost_ack));
    try testing.expectError(error.ReconcileRequired, store.commit(gpa, first));
    var changed = first;
    changed.checkpoint = "different";
    try testing.expectError(error.CommitConflict, store.reconcile(changed));
    try testing.expectEqual(.published, try store.reconcile(first));
    try testing.expectError(error.NoPendingCommit, store.reconcile(first));
    try testing.expect((try store.commit(gpa, first)).duplicate);
    try testing.expectError(error.CommitConflict, store.commit(gpa, changed));
    const second: ChangeSet = .{
        .thread = first.thread,
        .commit_id = @fromBackingInt(11),
        .expected_revision = 1,
        .revision = 2,
        .before = first.after,
        .after = first.after,
        .checkpoint = "prepared",
    };
    try testing.expectError(error.OutcomeUnknown, store.commitWithFault(gpa, second, .lost_ack));
    try testing.expectEqual(.published, try store.reconcile(second));
    try testing.expectError(error.RevisionConflict, store.commit(gpa, first));
    const old = try store.load(request);
    try testing.expectEqual(request, old.request);
    try testing.expectEqualStrings("pending", old.checkpoint);
    var req = request;
    req.page_revision = 2;
    try testing.expectError(error.InvalidRange, store.load(req));
    req.revision = 2;
    req.page_revision = 1;
    const current = try store.load(req);
    try testing.expectEqualStrings("prepared", current.checkpoint);
    try testing.expectEqualStrings(first_line, current.jsonl);
    try testing.expectEqual(first.after, current.cursor);
    store.entries.items[0].change.jsonl = first_line[0 .. first_line.len - 1];
    defer store.entries.items[0].change.jsonl = old.jsonl;
    try testing.expectError(error.Corrupt, store.load(req));
    req.page_revision = null;
    try testing.expectEqualStrings("", (try store.load(req)).jsonl);
    store.entries.items[1].format = 2;
    try testing.expectError(error.UnsupportedVersion, store.load(req));
}

test "transaction interrupted before publication across a segment boundary" {
    const gpa = testing.allocator;
    var store: Store = .{ .thread = first.thread };
    defer store.deinit(gpa);
    const bytes = try gpa.alloc(u8, segment_bytes + 128);
    defer gpa.free(bytes);
    for (0..64) |i| {
        const row = bytes[i * max_line ..][0..max_line];
        @memset(row, ' ');
        _ = try std.fmt.bufPrint(row, "{{\"v\":1,\"seq\":\"{d}\",\"id\":\"u{d}\",\"type\":\"input\"}}", .{ i + 1, i + 1 });
        row[max_line - 1] = '\n';
    }
    const last = try std.fmt.bufPrint(bytes[segment_bytes..], "{{\"v\":1,\"seq\":\"65\",\"id\":\"u65\",\"type\":\"input\",\"text\":\"你好\"}}\n", .{});
    var c = first;
    c.jsonl = bytes[0 .. segment_bytes + last.len];
    c.after = .{ .segment = 2, .offset = last.len, .seq = 65 };
    try testing.expectError(error.OutcomeUnknown, store.commitWithFault(gpa, c, .before_publish));
    try testing.expectError(error.NotFound, store.load(request));
    try testing.expectEqual(.retry, try store.reconcile(c));
    try testing.expectError(error.CommitConflict, store.commit(gpa, first));
    try testing.expect(!(try store.commit(gpa, c)).duplicate);
    bytes[0] = '!';
    const loaded = try store.load(request);
    try testing.expectEqual(@as(u8, '{'), loaded.jsonl[0]);
    try testing.expectEqualStrings(last, loaded.jsonl[segment_bytes..]);
    try testing.expectEqual(c.after, loaded.cursor);
}

fn allocationTest(gpa: Allocator) !void {
    var store: Store = .{ .thread = first.thread };
    defer store.deinit(gpa);
    _ = store.commit(gpa, first) catch |err| {
        try testing.expectEqual(0, store.revision());
        try testing.expectEqual(0, store.ids.count());
        return err;
    };
}
test "allocation failures leave the previous revision intact" {
    try testing.checkAllAllocationFailures(testing.allocator, allocationTest, .{});
}
test "fuzz cursor decoding and history validation" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var bytes: [1024]u8 = undefined;
            const data = bytes[0..smith.slice(&bytes)];
            if (HistoryCursor.decode(data)) |cursor| {
                var buf: [28]u8 = undefined;
                try testing.expectEqualSlices(u8, data, try cursor.encode(&buf));
            } else |_| {}
            _ = advance(testing.allocator, .{}, data) catch {};
            if (data.len < bytes.len) {
                bytes[data.len] = '\n';
                _ = advance(testing.allocator, .{}, bytes[0 .. data.len + 1]) catch {};
            }
        }
    }.check, .{});
}
