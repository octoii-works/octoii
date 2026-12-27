//! RFC-0004 in-memory Store implementing atomic JSONL batch commit, pinned
//! range loads, receipt lookup, blob storage and optional rebuildable JSON checkpoint.
const std = @import("std");
const ids = @import("ids.zig");
const ev = @import("events.zig");
const core = @import("thread.zig");
const blobs_mod = @import("blobs.zig");
const Allocator = std.mem.Allocator;
const testing = std.testing;

pub const ThreadId = ids.ThreadId;
pub const OperationId = ids.OperationId;
pub const Digest = ids.Digest;
pub const segment_bytes = ev.segment_bytes;
pub const max_batch_bytes = ev.max_batch_bytes;
pub const max_checkpoint_bytes = ev.max_checkpoint_bytes;

pub const Fault = enum { none, before_publish, lost_ack };
pub const Resolution = enum { retry, published };

pub const BatchRecord = struct {
    expected_seq: u64,
    end_seq: u64,
    digest: Digest,
    prefix_digest: Digest,
    jsonl: []u8,
};

pub const Store = struct {
    thread: ThreadId,
    batches: std.ArrayList(BatchRecord) = .empty,
    blobs: std.AutoHashMapUnmanaged(Digest, []u8) = .empty,
    checkpoint: ?[]u8 = null,
    head_seq: u64 = 0,
    last_digest: ?Digest = null,
    prefix_digest: Digest = @splat(0),
    pending: ?struct { expected_seq: u64, end_seq: u64, digest: Digest } = null,
    uncertain: bool = false,

    pub fn deinit(self: *Store, gpa: Allocator) void {
        for (self.batches.items) |b| gpa.free(b.jsonl);
        self.batches.deinit(gpa);
        var it = self.blobs.valueIterator();
        while (it.next()) |bytes| gpa.free(bytes.*);
        self.blobs.deinit(gpa);
        if (self.checkpoint) |cp| gpa.free(cp);
        self.* = .{ .thread = self.thread };
    }

    pub fn head(self: *const Store) core.StoreHead {
        return .{
            .seq = self.head_seq,
            .last_digest = self.last_digest,
            .prefix_digest = self.prefix_digest,
        };
    }

    pub fn putBlob(self: *Store, gpa: Allocator, expected_digest: Digest, bytes: []const u8) !void {
        const actual = try blobs_mod.digest(bytes);
        if (!std.mem.eql(u8, &actual, &expected_digest)) return error.Corrupt;
        if (self.blobs.get(expected_digest)) |existing| {
            if (!std.mem.eql(u8, existing, bytes)) return error.Corrupt;
            return;
        }
        const copy = try gpa.dupe(u8, bytes);
        errdefer gpa.free(copy);
        try self.blobs.putNoClobber(gpa, expected_digest, copy);
    }

    pub fn getBlob(self: *const Store, digest: Digest) ![]const u8 {
        const bytes = self.blobs.get(digest) orelse return error.NotFound;
        if (!std.mem.eql(u8, &try blobs_mod.digest(bytes), &digest)) return error.Corrupt;
        return bytes;
    }

    pub fn saveCheckpoint(self: *Store, gpa: Allocator, json_bytes: []const u8) !void {
        if (json_bytes.len > max_checkpoint_bytes) return error.CheckpointTooLarge;
        const copy = try gpa.dupe(u8, json_bytes);
        if (self.checkpoint) |old| gpa.free(old);
        self.checkpoint = copy;
    }

    pub fn clearCheckpoint(self: *Store, gpa: Allocator) void {
        if (self.checkpoint) |old| gpa.free(old);
        self.checkpoint = null;
    }

    pub fn commit(
        self: *Store,
        gpa: Allocator,
        expected_seq: u64,
        end_seq: u64,
        digest: Digest,
        jsonl: []const u8,
        new_blobs: []const ev.BlobEntry,
    ) !core.CommitAck {
        return self.commitWithFault(gpa, .{ .thread = self.thread, .operation = OperationId.fromU64(0) }, expected_seq, end_seq, digest, jsonl, new_blobs, .none);
    }

    pub fn commitWithFault(
        self: *Store,
        gpa: Allocator,
        ticket: core.Ticket,
        expected_seq: u64,
        end_seq: u64,
        digest: Digest,
        jsonl: []const u8,
        new_blobs: []const ev.BlobEntry,
        fault: Fault,
    ) !core.CommitAck {
        if (self.uncertain) return error.ReconcileRequired;
        if (ticket.thread != self.thread) return error.WrongThread;
        if (jsonl.len == 0 or jsonl.len > max_batch_bytes) return error.PageTooLarge;
        if (end_seq <= expected_seq) return error.InvalidSequence;

        // Validate candidate JSONL batch before touching any storage state.
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        const decoded = try ev.decodeBatch(scratch.allocator(), jsonl);
        if (decoded.expectedSeq.value != expected_seq or decoded.endSeq.value != end_seq or
            !std.mem.eql(u8, &decoded.digest.bytes, &digest)) return error.CommitConflict;

        if (self.pending) |p| {
            if (p.expected_seq != expected_seq or p.end_seq != end_seq or !std.mem.eql(u8, &p.digest, &digest))
                return error.CommitConflict;
        }

        // Idempotent retry if exact batch is already the current head.
        if (self.head_seq == end_seq and self.last_digest != null and std.mem.eql(u8, &self.last_digest.?, &digest)) {
            self.pending = null;
            return .{ .ticket = ticket, .expected_seq = expected_seq, .end_seq = end_seq, .digest = digest };
        }
        if (expected_seq != self.head_seq or !std.mem.eql(u8, &decoded.previous.bytes, &self.prefix_digest)) return error.SequenceConflict;

        // Persist blobs before publishing batch line.
        for (new_blobs) |b| try self.putBlob(gpa, b.digest, b.bytes);
        // Verify all referenced blobs exist.
        for (decoded.blobs) |ref| _ = try self.getBlob(ref.bytes);

        const copy = try gpa.dupe(u8, jsonl);
        var committed = false;
        errdefer if (!committed) gpa.free(copy);
        try self.batches.ensureUnusedCapacity(gpa, 1);

        if (fault == .before_publish) {
            self.pending = .{ .expected_seq = expected_seq, .end_seq = end_seq, .digest = digest };
            self.uncertain = true;
            return error.OutcomeUnknown;
        }

        const next_prefix = ev.advancePrefixDigest(self.prefix_digest, digest);
        self.batches.appendAssumeCapacity(.{
            .expected_seq = expected_seq,
            .end_seq = end_seq,
            .digest = digest,
            .prefix_digest = next_prefix,
            .jsonl = copy,
        });
        committed = true;
        self.head_seq = end_seq;
        self.last_digest = digest;
        self.prefix_digest = next_prefix;

        if (fault == .lost_ack) {
            self.pending = .{ .expected_seq = expected_seq, .end_seq = end_seq, .digest = digest };
            self.uncertain = true;
            return error.OutcomeUnknown;
        }
        self.pending = null;
        return .{ .ticket = ticket, .expected_seq = expected_seq, .end_seq = end_seq, .digest = digest };
    }

    pub fn reconcile(self: *Store, expected_seq: u64, end_seq: u64, digest: Digest) !Resolution {
        const p = self.pending orelse return error.NoPendingCommit;
        if (p.expected_seq != expected_seq or p.end_seq != end_seq or !std.mem.eql(u8, &p.digest, &digest))
            return error.CommitConflict;
        if (self.head_seq == end_seq) {
            if (self.last_digest == null or !std.mem.eql(u8, &self.last_digest.?, &digest)) return error.CommitConflict;
            self.pending = null;
            self.uncertain = false;
            return .published;
        }
        if (self.head_seq != expected_seq) return error.SequenceConflict;
        self.uncertain = false;
        return .retry;
    }

    /// Return pinned JSONL batch lines overlapping [from_seq .. up_to_seq].
    pub fn loadBatches(self: *const Store, arena: Allocator, from_seq: u64, up_to_seq: u64) ![]const []const u8 {
        if (up_to_seq > self.head_seq) return error.InvalidRange;
        var out: std.ArrayList([]const u8) = .empty;
        for (self.batches.items) |b| {
            if (b.end_seq < from_seq) continue;
            if (b.expected_seq >= up_to_seq) break;
            try out.append(arena, try arena.dupe(u8, b.jsonl));
        }
        return out.items;
    }

    /// Scan committed batches up to `up_to_seq` for an `input_accepted` matching `input_id`.
    pub fn findReceipt(self: *const Store, arena: Allocator, input_id: core.InputId, up_to_seq: u64) !?core.LoadedReceipt {
        const limit = @min(up_to_seq, self.head_seq);
        for (self.batches.items) |b| {
            if (b.expected_seq >= limit) break;
            const decoded = try ev.decodeBatch(arena, b.jsonl);
            for (decoded.events) |item| {
                if (item.seq.value > limit) break;
                if (item.data == .input_accepted and item.data.input_accepted.input == input_id) {
                    const acc = item.data.input_accepted;
                    return .{
                        .input = acc.input,
                        .turn = acc.turn,
                        .text = try arena.dupe(u8, acc.text),
                        .pipe_offset = acc.pipe_offset,
                        .seq = item.seq.value,
                    };
                }
            }
        }
        return null;
    }

    /// Execute a Thread `load` or `commit` Effect directly against this in-memory Store.
    pub fn handleEffect(self: *Store, gpa: Allocator, arena: Allocator, effect: core.Effect, fault: Fault) !core.HostResult {
        switch (effect) {
            .commit => |c| {
                const ack = self.commitWithFault(gpa, c.ticket, c.expected_seq, c.end_seq, c.digest, c.jsonl, c.blobs, fault) catch |err| switch (err) {
                    error.OutcomeUnknown => return .{ .commit_failed = .{ .ticket = c.ticket, .outcome = .unknown } },

                    else => return err,
                };
                return .{ .committed = ack };
            },
            .load => |ld| {
                switch (ld.target) {
                    .head => {
                        self.uncertain = false;
                        return .{ .loaded = .{ .ticket = ld.ticket, .result = .{ .head = self.head() } } };
                    },
                    .checkpoint => {
                        if (self.checkpoint) |cp| {
                            return .{ .loaded = .{ .ticket = ld.ticket, .result = .{ .checkpoint = try arena.dupe(u8, cp) } } };
                        }
                        return .{ .loaded = .{ .ticket = ld.ticket, .result = .missing } };
                    },
                    .batches => |rng| {
                        const lines = self.loadBatches(arena, rng.from_seq, rng.up_to_seq) catch |err| switch (err) {
                            error.OutOfMemory => return error.OutOfMemory,
                            else => return .{ .loaded = .{ .ticket = ld.ticket, .result = .failed } },
                        };
                        return .{ .loaded = .{ .ticket = ld.ticket, .result = .{ .batches = .{ .head_seq = self.head_seq, .lines = lines } } } };
                    },
                    .receipt => |q| {
                        const found = self.findReceipt(arena, q.input, q.up_to_seq) catch |err| switch (err) {
                            error.OutOfMemory => return error.OutOfMemory,
                            else => return .{ .loaded = .{ .ticket = ld.ticket, .result = .failed } },
                        };
                        return .{ .loaded = .{ .ticket = ld.ticket, .result = .{ .receipt = .{ .head_seq = self.head_seq, .entry = found } } } };
                    },
                    .blob => |d| {
                        const bytes = self.getBlob(d) catch |err| switch (err) {
                            error.NotFound => return .{ .loaded = .{ .ticket = ld.ticket, .result = .missing } },
                            error.Corrupt => return .{ .loaded = .{ .ticket = ld.ticket, .result = .corrupt } },
                            else => return .{ .loaded = .{ .ticket = ld.ticket, .result = .failed } },
                        };
                        return .{ .loaded = .{ .ticket = ld.ticket, .result = .{ .blob = try arena.dupe(u8, bytes) } } };
                    },
                }
            },
            else => return error.UnsupportedEffect,
        }
    }
};

test "in-memory Store enforces sequential JSONL batches, lost ack reconciliation and receipt lookup" {
    const gpa = testing.allocator;
    const tid = ThreadId.fromU128(1);
    var store: Store = .{ .thread = tid };
    defer store.deinit(gpa);

    const evs1 = [_]ev.PersistedEvent{.{
        .seq = .{ .value = 1 },
        .now_ms = .{ .value = 5 },
        .data = .{ .input_accepted = .{
            .input = core.InputId.fromU64(1),
            .turn = core.TurnId.fromU64(1),
            .text = "hello",
            .started_turn = true,
        } },
    }};
    const b1 = try ev.encodeBatch(gpa, @splat(0), 0, &evs1, &.{});
    defer gpa.free(b1.jsonl);

    // Fault before_publish -> OutcomeUnknown -> reconcile returns .retry -> commit succeeds!
    const tkt: core.Ticket = .{ .thread = tid, .operation = OperationId.fromU64(1), .attempt = 1 };
    try testing.expectError(error.OutcomeUnknown, store.commitWithFault(gpa, tkt, 0, 1, b1.digest, b1.jsonl, &.{}, .before_publish));
    try testing.expectEqual(0, store.head_seq);
    try testing.expectEqual(.retry, try store.reconcile(0, 1, b1.digest));

    // Fault lost_ack -> OutcomeUnknown -> reconcile returns .published!
    try testing.expectError(error.OutcomeUnknown, store.commitWithFault(gpa, tkt, 0, 1, b1.digest, b1.jsonl, &.{}, .lost_ack));
    try testing.expectEqual(1, store.head_seq);
    try testing.expectEqual(.published, try store.reconcile(0, 1, b1.digest));

    // Receipt lookup finds input 1!
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const rec = (try store.findReceipt(arena.allocator(), core.InputId.fromU64(1), 1)).?;
    try testing.expectEqualStrings("hello", rec.text);
    try testing.expectEqual(core.TurnId.fromU64(1), rec.turn);
}
