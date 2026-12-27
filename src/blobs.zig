//! Single-owner, per-Thread blob storage. The host serializes access and
//! expires a reference only after publishing its removal from retained state.
const std = @import("std");
const ids = @import("ids.zig");
const Allocator = std.mem.Allocator;
const testing = std.testing;

pub const max_bytes = 8 * 1024 * 1024;
pub const Digest = ids.Digest;
pub const Ref = struct {
    id: enum(u64) { _ },
    digest: Digest,
};

/// Per-seq projection of committed reference and expiration records.
/// Rebuild from the authoritative view. Never infer expiry from missing bytes.
pub const ReferenceIndex = struct {
    thread: ids.ThreadId,
    seq: u64,
    entries: std.AutoHashMapUnmanaged(u64, Reference) = .empty,

    pub fn deinit(self: *ReferenceIndex, gpa: Allocator) void {
        self.entries.deinit(gpa);
        self.entries = .empty;
    }

    pub fn retain(self: *ReferenceIndex, gpa: Allocator, ref: Ref) !void {
        const id = @backingInt(ref.id);
        if (id == 0) return error.Corrupt;
        if (self.entries.get(id)) |prior| {
            if (!std.mem.eql(u8, &prior.key, &ref.digest) or prior.expired) return error.Corrupt;
            return;
        }
        if (self.entries.count() >= 1 << 20) return error.ReferenceLimit;
        try self.entries.putNoClobber(gpa, id, .{ .key = ref.digest });
    }

    pub fn expire(self: *ReferenceIndex, ref: Ref) !void {
        const item = self.entries.getPtr(@backingInt(ref.id)) orelse return error.Corrupt;
        if (!std.mem.eql(u8, &item.key, &ref.digest)) return error.Corrupt;
        item.expired = true;
    }

    pub fn resolve(self: *const ReferenceIndex, ref: Ref) !Digest {
        const item = self.entries.get(@backingInt(ref.id)) orelse return error.NotFound;
        if (!std.mem.eql(u8, &item.key, &ref.digest)) return error.NotFound;
        if (item.expired) return error.Expired;
        return item.key;
    }

    pub fn mark(self: *const ReferenceIndex, gpa: Allocator, roots: *std.AutoHashMapUnmanaged(Digest, void)) !void {
        var it = self.entries.valueIterator();
        while (it.next()) |entry| if (!entry.expired) try roots.put(gpa, entry.key, {});
    }
};

/// The bytes remain valid through expiration and collection until release.
/// A copied lease shares the same lifetime and cannot release a second reader.
pub const Lease = struct {
    id: enum(u64) { _ },
    bytes: []const u8,
};

pub fn digest(bytes: []const u8) !Digest {
    if (bytes.len > max_bytes) return error.BlobTooLarge;
    var result: Digest = undefined;
    std.crypto.hash.Blake3.hash(bytes, &result, .{});
    return result;
}

const Blob = struct {
    bytes: []const u8,
    references: usize = 1,
    readers: usize = 0,
};

const Reference = struct {
    key: Digest,
    expired: bool = false,
};

pub const Store = struct {
    blobs: std.AutoHashMapUnmanaged(Digest, Blob) = .empty,
    refs: std.ArrayList(Reference) = .empty,
    leases: std.AutoHashMapUnmanaged(u64, Digest) = .empty,
    last_lease: u64 = 0,

    /// All readers must have released their leases before teardown.
    pub fn deinit(self: *Store, gpa: Allocator) void {
        std.debug.assert(self.leases.count() == 0);
        var it = self.blobs.valueIterator();
        while (it.next()) |blob| gpa.free(blob.bytes);
        self.blobs.deinit(gpa);
        self.refs.deinit(gpa);
        self.leases.deinit(gpa);
        self.* = .{};
    }

    /// Equal content shares storage but always receives a new reference.
    pub fn put(self: *Store, gpa: Allocator, bytes: []const u8) !Ref {
        const key = try digest(bytes);
        if (self.refs.items.len >= 1 << 20) return error.ReferenceLimit;
        try self.refs.ensureUnusedCapacity(gpa, 1);
        if (self.blobs.getPtr(key)) |blob| {
            if (!std.mem.eql(u8, blob.bytes, bytes)) return error.Corrupt;
            blob.references = try std.math.add(usize, blob.references, 1);
        } else {
            const copy = try gpa.dupe(u8, bytes);
            errdefer gpa.free(copy);
            try self.blobs.putNoClobber(gpa, key, .{ .bytes = copy });
        }
        self.refs.appendAssumeCapacity(.{ .key = key });
        return .{ .id = @fromBackingInt(self.refs.items.len), .digest = key };
    }

    fn lookup(self: *const Store, ref: Ref) !usize {
        const id = @backingInt(ref.id);
        if (id == 0 or id > self.refs.items.len) return error.NotFound;
        const index: usize = @intCast(id - 1);
        if (!std.mem.eql(u8, &self.refs.items[index].key, &ref.digest)) return error.NotFound;
        return index;
    }

    pub const Object = struct { ref: Ref, bytes: []const u8 };

    /// Enumerate references in ID order while an asynchronous commit is
    /// waiting. The bytes are borrowed until the next store mutation.
    pub fn objectAt(self: *const Store, index: usize) !Object {
        if (index >= self.refs.items.len) return error.NotFound;
        const reference = self.refs.items[index];
        if (reference.expired) return error.Expired;
        const blob = self.blobs.get(reference.key) orelse return error.Corrupt;
        if (!std.mem.eql(u8, &reference.key, &try digest(blob.bytes))) return error.Corrupt;
        return .{ .ref = .{ .id = @fromBackingInt(index + 1), .digest = reference.key }, .bytes = blob.bytes };
    }

    /// Acquire a protected view. Release it exactly once on this store.
    pub fn read(self: *Store, gpa: Allocator, ref: Ref) !Lease {
        const index = try self.lookup(ref);
        if (self.refs.items[index].expired) return error.Expired;
        const blob = self.blobs.getPtr(ref.digest) orelse return error.Corrupt;
        if (!std.mem.eql(u8, &ref.digest, &try digest(blob.bytes))) return error.Corrupt;
        if (self.leases.count() >= 1 << 16) return error.ReaderLimit;
        const id = try std.math.add(u64, self.last_lease, 1);
        const readers = try std.math.add(usize, blob.readers, 1);
        try self.leases.putNoClobber(gpa, id, ref.digest);
        self.last_lease = id;
        blob.readers = readers;
        return .{ .id = @fromBackingInt(id), .bytes = blob.bytes };
    }

    pub fn release(self: *Store, lease: Lease) !void {
        const id = @backingInt(lease.id);
        const key = self.leases.get(id) orelse return error.InvalidLease;
        const blob = self.blobs.getPtr(key) orelse return error.Corrupt;
        if (lease.bytes.ptr != blob.bytes.ptr or lease.bytes.len != blob.bytes.len) return error.InvalidLease;
        if (blob.readers == 0) return error.Corrupt;
        blob.readers -= 1;
        _ = self.leases.remove(id);
    }

    /// Only the single writer may call this, before any new refs escape.
    pub fn rollbackUnpublished(self: *Store, gpa: Allocator, from: usize) void {
        while (self.refs.items.len > from) {
            const ref = self.refs.pop().?;
            const value = self.blobs.getPtr(ref.key).?;
            std.debug.assert(!ref.expired and value.references > 0);
            value.references -= 1;
            if (value.references == 0 and value.readers == 0) {
                gpa.free(value.bytes);
                _ = self.blobs.remove(ref.key);
            }
        }
    }

    /// Keep tombstones so even a later put of identical content cannot revive a ref.
    pub fn expire(self: *Store, ref: Ref) !void {
        const index = try self.lookup(ref);
        if (self.refs.items[index].expired) return;
        const blob = self.blobs.getPtr(ref.digest) orelse return error.Corrupt;
        if (blob.references == 0) return error.Corrupt;
        blob.references -= 1;
        self.refs.items[index].expired = true;
    }

    /// Return the number of distinct payloads reclaimed.
    pub fn collect(self: *Store, gpa: Allocator) usize {
        var count: usize = 0;
        var it = self.blobs.iterator();
        while (it.next()) |entry| {
            const blob = entry.value_ptr.*;
            if (blob.references != 0 or blob.readers != 0) continue;
            self.blobs.removeByPtr(entry.key_ptr);
            gpa.free(blob.bytes);
            count += 1;
        }
        return count;
    }
};

test "BLAKE3 empty vector and input limit" {
    const empty = try digest("");
    try testing.expectEqualStrings("af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262", &std.fmt.bytesToHex(empty, .lower));
    const gpa = testing.allocator;
    const oversized = try gpa.alloc(u8, max_bytes + 1);
    defer gpa.free(oversized);
    var store: Store = .{};
    defer store.deinit(gpa);
    try testing.expectError(error.BlobTooLarge, store.put(gpa, oversized));
    try testing.expectEqual(0, store.refs.items.len);
}

test "independent expiration, deduplication, ownership and tombstones" {
    const gpa = testing.allocator;
    var store: Store = .{};
    defer store.deinit(gpa);
    var source = "data".*;
    const a = try store.put(gpa, &source);
    source[0] = 'X';
    const b = try store.put(gpa, "data");
    try testing.expect(a.id != b.id);
    try testing.expectEqual(a.digest, b.digest);
    try testing.expectEqual(1, store.blobs.count());
    try store.expire(a);
    try store.expire(a);
    try testing.expectError(error.Expired, store.read(gpa, a));
    try testing.expectEqual(0, store.collect(gpa));
    const view = try store.read(gpa, b);
    try testing.expectEqualStrings("data", view.bytes);
    try store.release(view);
    try store.expire(b);
    try testing.expectEqual(1, store.collect(gpa));
    const c = try store.put(gpa, "data");
    try testing.expect(c.id != a.id);
    try testing.expectError(error.Expired, store.read(gpa, a));
    var invalid = c;
    invalid.digest[0] ^= 1;
    try testing.expectError(error.NotFound, store.expire(invalid));
}

test "collection protects concurrent readers and rejects repeated release" {
    const gpa = testing.allocator;
    var store: Store = .{};
    defer store.deinit(gpa);
    const ref = try store.put(gpa, "protected");
    const a = try store.read(gpa, ref);
    const b = try store.read(gpa, ref);
    try store.expire(ref);
    try testing.expectError(error.Expired, store.read(gpa, ref));
    try store.release(a);
    try testing.expectError(error.InvalidLease, store.release(a));
    for (0..64) |i| {
        const other = try store.put(gpa, &.{@intCast(i)});
        try store.expire(other);
    }
    try testing.expectEqual(64, store.collect(gpa));
    try testing.expectEqualStrings("protected", b.bytes);
    try store.release(b);
    try testing.expectEqual(1, store.collect(gpa));
    try testing.expectEqual(0, store.collect(gpa));
}

test "missing live content is corruption" {
    const gpa = testing.allocator;
    var store: Store = .{};
    defer store.deinit(gpa);
    const ref = try store.put(gpa, "missing");
    const removed = store.blobs.fetchRemove(ref.digest).?;
    defer gpa.free(removed.value.bytes);
    try testing.expectError(error.Corrupt, store.read(gpa, ref));
    try testing.expectError(error.Corrupt, store.expire(ref));
}

fn allocationFailures(gpa: Allocator) !void {
    var store: Store = .{};
    defer store.deinit(gpa);
    const ref = try store.put(gpa, "test");
    const lease = store.read(gpa, ref) catch |err| {
        try store.expire(ref);
        try testing.expectEqual(1, store.collect(gpa));
        return err;
    };
    try store.release(lease);
}

test "allocation failure leaves no dangling readers or owned payloads" {
    try testing.checkAllAllocationFailures(testing.allocator, allocationFailures, .{});
}
