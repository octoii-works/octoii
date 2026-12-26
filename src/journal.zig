//! Commit-gated Thread transitions and recovery.
const Roots = @import("disk.zig").Roots;
const Disk = @import("disk.zig").Disk;
const cbor = @import("state_cbor.zig");
const Image = @import("model.zig").Image;
const std = @import("std");
const core = @import("thread.zig");
const store = @import("storage.zig");
const blobs = @import("blobs.zig");
const Script = @import("script.zig").Script;
const js = @import("codemode.zig");
const Allocator = std.mem.Allocator;

const ReceiptKey = struct {
    id: core.InputId,
    turn: core.TurnId,
    seq: u64,
    digest: blobs.Digest,
};

const Checkpoint = struct {
    attempt: u32,
    receipts: []const ReceiptKey,
    history_count: usize,
    receipt_count: usize,
    slot_images: []const ?blobs.Ref,
    context_state: @import("compaction.zig").State,
    parallel: []core.Slot,
    now_ms: u64,
    turn: u64,
    operation: u64,
    phase: core.Phase,
    consumed: usize,
    actions: []const core.Action,
    next: usize,
    options: core.Options,
    actual: ?core.Result,
    actual_image: ?blobs.Ref = null,
    script: ?struct {
        parent: core.Ticket,
        input: js.Input,
        entries: []const js.Entry,
        pending: ?Script.Pending,
        images: []Image,
        refs: []const blobs.Ref,
    },
};

const Record = struct {
    v: u8 = 1,
    seq: []const u8,
    id: []const u8,
    type: []const u8,
    receipt: ?core.Receipt = null,
    message: ?core.Message = null,
    image: ?blobs.Ref = null,
    overflow: ?blobs.Ref = null,

    // RFC-0004 requires decimal strings for portable IDs and offsets, even
    // when a particular value would also fit in a JavaScript number.
    pub fn jsonStringify(self: Record, writer: *std.json.Stringify) !void {
        try writeField(writer, self);
    }

    fn writeField(writer: *std.json.Stringify, value: anytype) std.json.Stringify.Error!void {
        switch (@typeInfo(@TypeOf(value))) {
            .@"struct" => |info| {
                try writer.beginObject();
                inline for (info.field_names) |field| {
                    try writer.objectField(field);
                    try writeField(writer, @field(value, field));
                }
                try writer.endObject();
            },
            .@"union" => {
                try writer.beginObject();
                try writer.objectField(@tagName(value));
                switch (value) {
                    inline else => |item| try writeField(writer, item),
                }
                try writer.endObject();
            },
            .optional => if (value) |item| try writeField(writer, item) else try writer.write(null),
            .@"enum" => |info| if (info.mode == .nonexhaustive) try writer.print("\"{d}\"", .{@backingInt(value)}) else try writer.write(value),
            .int => |info| if (info.bits == 64 or @TypeOf(value) == usize) try writer.print("\"{d}\"", .{value}) else try writer.write(value),
            else => try writer.write(value),
        }
    }
};

pub const Journal = struct {
    store_data: store.Store,
    disk: ?Disk = null,
    needs_restore: bool = false,
    index: std.ArrayList(ReceiptKey) = .empty,
    deferred_through: usize = 0,
    attachments: blobs.Store = .{},
    history_count: usize = 0,
    receipt_count: usize = 0,
    consumed: usize = 0,
    pending: ?store.ChangeSet = null,
    withheld: [core.max_effects]core.Effect = undefined,
    count: usize = 0,
    blocked: bool = false,
    generation: u64 = 0,

    pub fn init(id: core.ThreadId) Journal {
        return .{ .store_data = .{ .thread = id } };
    }

    /// Open a dedicated Thread directory. Existing journals must be restored
    /// before accepting new events. Use the same allocator for Thread and Journal.
    pub fn open(gpa: Allocator, io: std.Io, dir: std.Io.Dir, id: core.ThreadId) !Journal {
        var j = init(id);
        j.disk = try Disk.open(gpa, io, dir, id);
        j.needs_restore = j.revision() != 0;
        return j;
    }

    pub fn revision(self: *const Journal) u64 {
        return if (self.disk) |d| d.head.state.revision else self.store_data.revision();
    }

    fn putBlob(self: *Journal, gpa: Allocator, bytes: []const u8) !blobs.Ref {
        var ref = try self.attachments.put(gpa, bytes);
        if (self.disk) |d| ref.id = @fromBackingInt(try std.math.add(u64, d.head.state.refs, @backingInt(ref.id)));
        return ref;
    }

    fn copyBlob(self: *Journal, gpa: Allocator, ref: blobs.Ref) ![]u8 {
        if (self.disk) |*d| {
            if (@backingInt(ref.id) == 0 or @backingInt(ref.id) > d.head.state.refs) return error.Corrupt;
            return d.readBlob(gpa, ref.digest);
        }
        const lease = try self.attachments.read(gpa, ref);
        defer self.attachments.release(lease) catch unreachable;
        return gpa.dupe(u8, lease.bytes);
    }

    pub fn deinit(self: *Journal, gpa: Allocator) void {
        self.clear(gpa);
        if (self.disk) |*d| d.deinit();
        self.index.deinit(gpa);
        self.store_data.deinit(gpa);
        self.attachments.deinit(gpa);
    }

    fn clear(self: *Journal, gpa: Allocator) void {
        if (self.pending) |c| {
            gpa.free(c.jsonl);
            gpa.free(c.checkpoint);
        }
        self.pending = null;
        self.count = 0;
    }

    fn append(self: *Journal, gpa: Allocator, arena: Allocator, buf: *std.ArrayList(u8), seq: *u64, receipt: ?core.Receipt, message: ?core.Message) !void {
        seq.* = try std.math.add(u64, seq.*, 1);
        const key = try std.fmt.allocPrint(arena, "{d}", .{seq.*});
        var row: Record = .{ .seq = key, .id = key, .type = if (message) |msg| @tagName(msg) else "receipt", .receipt = receipt, .message = message };
        if (row.message) |*msg| if (msg.* == .result) {
            if (msg.result.value.image) |*image| {
                row.image = try self.putBlob(gpa, image.data);
                image.data = "";
            }
        };
        var line = try std.json.Stringify.valueAlloc(arena, row, .{});
        if (line.len > 16384) {
            const ref = try self.putBlob(gpa, line);
            line = try std.json.Stringify.valueAlloc(arena, Record{ .seq = key, .id = key, .type = "overflow", .overflow = ref }, .{});
        }
        if (line.len + 1 > store.max_page - buf.items.len) return error.PageTooLarge;
        try buf.appendSlice(gpa, line);
        try buf.append(gpa, '\n');
    }

    fn prepare(self: *Journal, t: *core.Thread) !store.ChangeSet {
        const gpa = t.gpa;
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        const arena = scratch.allocator();
        const first_ref = self.attachments.refs.items.len;
        errdefer self.attachments.rollbackUnpublished(gpa, first_ref);
        const base = self.revision();
        const target = try std.math.add(u64, base, 1);
        const cursor = if (self.disk) |d| d.head.state.cursor else (try self.store_data.load(.{ .thread = t.id, .revision = base, .operation = t.ticket().operation })).cursor;
        var seq = cursor.seq;
        var buf: std.ArrayList(u8) = .empty;
        errdefer buf.deinit(gpa);
        if (self.index.items.len != self.receipt_count) return error.Corrupt;
        if (t.receipts.items.len > 65536 or t.history.items.len > 262143) return error.HistoryLimit;
        try self.index.ensureTotalCapacity(gpa, t.receipts.items.len);
        errdefer self.index.items.len = self.receipt_count;
        for (t.receipts.items[self.receipt_count..]) |receipt| {
            try self.append(gpa, arena, &buf, &seq, receipt, null);
            self.index.appendAssumeCapacity(.{ .seq = seq, .id = receipt.input.id, .turn = receipt.turn, .digest = try blobs.digest(receipt.input.text) });
        }
        for (t.history.items[self.history_count..]) |msg| try self.append(gpa, arena, &buf, &seq, null, msg);
        const slots = try arena.dupe(core.Slot, t.parallel);
        const slot_images = try arena.alloc(?blobs.Ref, slots.len);
        for (slots, slot_images) |*slot, *ref| {
            ref.* = null;
            if (slot.result) |*value| if (value.image) |*img| {
                ref.* = try self.putBlob(gpa, img.data);
                img.data = "";
            };
        }
        var state: Checkpoint = .{
            .attempt = t.attempt,
            .receipts = self.index.items,
            .history_count = t.history.items.len,
            .receipt_count = t.receipts.items.len,
            .context_state = t.context_state,
            .parallel = slots,
            .slot_images = slot_images,
            .now_ms = t.now_ms,
            .actual = t.actual,
            .turn = t.turn,
            .operation = t.operation,
            .phase = t.phase,
            .consumed = t.consumed,
            .options = t.options,
            .actions = t.actions,
            .next = t.next,
            .script = null,
        };
        if (t.script) |s| {
            const images = try arena.dupe(Image, s.images);
            const refs = try arena.alloc(blobs.Ref, images.len);
            for (images, refs) |*image, *ref| {
                ref.* = try self.putBlob(gpa, image.data);
                image.data = "";
            }
            state.script = .{ .parent = s.parent, .input = s.input, .entries = s.entries.items, .pending = s.pending, .images = images, .refs = refs };
        }
        if (state.actual) |*value| {
            if (value.image) |*image| {
                state.actual_image = try self.putBlob(gpa, image.data);
                image.data = "";
            }
        }
        const checkpoint = try cbor.encode(gpa, state);
        errdefer gpa.free(checkpoint);
        if (checkpoint.len > store.max_checkpoint) return error.CheckpointTooLarge;
        const after = try store.advance(gpa, cursor, buf.items);
        return .{ .thread = t.id, .expected_revision = base, .revision = target, .commit_id = @fromBackingInt(target), .before = cursor, .after = after, .jsonl = try buf.toOwnedSlice(gpa), .checkpoint = checkpoint };
    }

    /// Drive this thread exclusively via this journal. A failed save blocks
    /// further input until publish succeeds; never submit the event twice.
    pub fn step(self: *Journal, t: *core.Thread, event: core.Event, fault: store.Fault) ![]const core.Effect {
        if (self.blocked) return error.PendingCommit;
        if (self.needs_restore) return error.RestoreRequired;
        if (t.journal_generation != self.generation) return error.StaleWriter;
        if (t.id != self.store_data.thread or t.history.items.len != self.history_count or t.receipts.items.len != self.receipt_count) return error.WrongThread;
        if (self.deferred_through != 0) {
            if (event.data == .input) {
                for (self.index.items, 0..) |key, i| {
                    if (key.id != event.data.input.id) continue;
                    if (!std.mem.eql(u8, &key.digest, &try blobs.digest(event.data.input.text))) return error.InputConflict;
                    if (t.receipts.items[i].input.text.len == 0) try self.loadReceipt(t, i, key);
                    break;
                }
            }
            // History tools run synchronously inside Thread.step. Populate
            // the authorized prefix before dispatch or script replay.
            if (try needsPrefix(t, event)) try self.hydrate(t);
        }
        const effects = try t.step(event);
        self.count = effects.len;
        @memcpy(self.withheld[0..effects.len], effects);
        self.blocked = true;
        return self.publish(t, fault);
    }

    /// Publish the projection and replacement request as one transition.
    pub fn reissue(self: *Journal, t: *core.Thread, effect: core.Effect, fault: store.Fault) ![]const core.Effect {
        if (self.blocked) return error.PendingCommit;
        if (self.needs_restore) return error.RestoreRequired;
        if (t.journal_generation != self.generation) return error.StaleWriter;
        if (t.id != self.store_data.thread or t.history.items.len < self.history_count or t.receipts.items.len != self.receipt_count or t.consumed != self.receipt_count) return error.WrongThread;
        const appended = t.history.items[self.history_count..];
        const queued = t.receipts.items[self.consumed..];
        if (appended.len != queued.len) return error.InvalidRequest;
        for (appended, queued) |msg, receipt| {
            if (msg != .user or msg.user.id != receipt.input.id or !std.mem.eql(u8, msg.user.text, receipt.input.text)) return error.InvalidRequest;
        }
        if (effect != .request_model or !std.meta.eql(effect.request_model.ticket, t.ticket())) return error.InvalidRequest;
        self.withheld[0] = effect;
        self.count = 1;
        self.blocked = true;
        return self.publish(t, fault);
    }

    pub fn publish(self: *Journal, t: *core.Thread, fault: store.Fault) ![]const core.Effect {
        if (!self.blocked) return error.NoPendingCommit;
        if (self.needs_restore) return error.RestoreRequired;
        if (t.journal_generation != self.generation) return error.StaleWriter;
        if (t.id != self.store_data.thread) return error.WrongThread;
        if (self.pending == null) self.pending = try self.prepare(t);
        const change = self.pending.?;
        if (self.disk) |*d| {
            try d.commit(change, &self.attachments, fault);
            self.attachments.deinit(t.gpa);
        } else {
            const published = self.store_data.uncertain and try self.store_data.reconcile(change) == .published;
            if (!published) _ = try self.store_data.commitWithFault(t.gpa, change, fault);
        }
        self.history_count = t.history.items.len;
        self.receipt_count = t.receipts.items.len;
        self.consumed = t.consumed;
        const n = self.count;
        self.clear(t.gpa);
        self.blocked = false;
        return self.withheld[0..n];
    }

    /// Read an inclusive range of committed JSONL sequence numbers. This
    /// remains available before restoring a full Thread for history search.
    pub fn window(self: *Journal, gpa: Allocator, rev: u64, first: u64, last: u64) ![]u8 {
        if (self.disk) |*d| return d.window(gpa, rev, first, last);
        return error.NativeStoreRequired;
    }

    /// A failed mark phase must leave all objects intact. Checkpoint-only
    /// images become collectible when the replacement State drops them.
    pub fn collect(self: *Journal, gpa: Allocator) !usize {
        if (self.blocked) return error.PendingCommit;
        const disk = if (self.disk) |*d| d else return error.NativeStoreRequired;
        var live: Roots = .empty;
        defer live.deinit(gpa);
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        const arena = scratch.allocator();
        if (self.revision() != 0) {
            const state = try cbor.decode(Checkpoint, arena, disk.head.state.checkpoint);
            if (state.actual_image) |r| try live.put(gpa, r.digest, {});
            for (state.slot_images) |maybe| if (maybe) |r| try live.put(gpa, r.digest, {});
            if (state.script) |s| for (s.refs) |r| try live.put(gpa, r.digest, {});
        }
        for (0..disk.head.state.segments.len) |i| {
            const data = try disk.page(gpa, self.revision(), i + 1);
            defer gpa.free(data);
            var lines = std.mem.tokenizeScalar(u8, data, '\n');
            while (lines.next()) |line| {
                _ = scratch.reset(.retain_capacity);
                var row = try std.json.parseFromSliceLeaky(Record, arena, line, .{});
                if (row.overflow) |r| {
                    try live.put(gpa, r.digest, {});
                    const nested = try self.copyBlob(arena, r);
                    row = try std.json.parseFromSliceLeaky(Record, arena, nested, .{});
                    if (row.overflow != null) return error.Corrupt;
                }
                if (row.image) |r| try live.put(gpa, r.digest, {});
            }
        }
        return disk.sweep(&live);
    }

    fn needsPrefix(t: *core.Thread, event: core.Event) !bool {
        if (event.data == .response) {
            var scratch = std.heap.ArenaAllocator.init(t.gpa);
            defer scratch.deinit();
            const model = @import("model.zig");
            if (event.data.response.value.calls.len > model.Builder.max_calls) return false;
            for (event.data.response.value.calls) |call| {
                if (call.arguments.len > model.Builder.max_arguments) return false;
                if (std.mem.eql(u8, call.name, "execute")) return true;
                if (!std.mem.eql(u8, call.name, "read")) continue;
                const action = core.decodeAction(scratch.allocator(), call) catch |err| switch (err) {
                    error.OutOfMemory => return err,
                    else => continue,
                };
                if (action == .read and std.mem.startsWith(u8, action.read.path, "history://")) return true;
            }
        }
        if (t.script != null) return true;
        if (t.phase != .model_request and t.phase != .idle) for (t.actions) |action| {
            if (action == .execute or (action == .read and std.mem.startsWith(u8, action.read.path, "history://"))) return true;
        };
        return false;
    }

    fn decodeRow(self: *Journal, gpa: Allocator, arena: Allocator, line: []const u8) !Record {
        var row = try std.json.parseFromSliceLeaky(Record, arena, line, .{ .allocate = .alloc_always });
        if (row.overflow) |ref| {
            const data = try self.copyBlob(gpa, ref);
            defer gpa.free(data);
            const outer = row;
            row = try std.json.parseFromSliceLeaky(Record, arena, data, .{ .allocate = .alloc_always });
            if (row.overflow != null or !std.mem.eql(u8, outer.seq, row.seq)) return error.Corrupt;
        }
        if ((row.receipt == null) == (row.message == null) or row.v != 1) return error.Corrupt;
        return row;
    }

    fn loadReceipt(self: *Journal, t: *core.Thread, i: usize, key: ReceiptKey) !void {
        const data = try self.window(t.gpa, self.revision(), key.seq, key.seq);
        defer t.gpa.free(data);
        var scratch = std.heap.ArenaAllocator.init(t.gpa);
        defer scratch.deinit();
        const row = try self.decodeRow(t.gpa, scratch.allocator(), data);
        try fillReceipt(t, i, key, row.receipt orelse return error.Corrupt);
    }

    fn fillReceipt(t: *core.Thread, i: usize, key: ReceiptKey, r: core.Receipt) !void {
        if (r.input.id != key.id or r.turn != key.turn or !std.mem.eql(u8, &key.digest, &try blobs.digest(r.input.text))) return error.Corrupt;
        if (t.receipts.items[i].input.text.len != 0) return;
        const text = try t.gpa.dupe(u8, r.input.text);
        t.gpa.free(t.receipts.items[i].input.text);
        t.receipts.items[i].input.text = text;
    }

    /// Keep global message positions even for a compacted prefix. No skipped
    /// row is submitted to a model or appended back into the immutable log.
    fn loadRows(self: *Journal, t: *core.Thread, keys: []const ReceiptKey, through: usize, hydrate_only: bool) !void {
        const rev = self.revision();
        const gpa = t.gpa;
        const arena = t.batches.items[0].allocator();
        var seq: u64 = 0;
        var receipt: usize = 0;
        var message: usize = 0;
        const pages = if (self.disk) |d| d.head.state.segments.len else self.store_data.entries.items.len;
        for (0..pages) |page_index| {
            if (self.disk) |d| {
                const end = d.head.state.segments[page_index].seq;
                var next = receipt;
                while (next < keys.len and keys[next].seq <= end) next += 1;
                const last = std.math.cast(usize, end - next) orelse return error.Corrupt;
                if (last > t.history.items.len) return error.Corrupt;
                const pinned = for (t.context_state.pins) |pin| {
                    if (pin > message and pin <= last) break true;
                } else false;
                if (!hydrate_only and last <= through and !pinned and next <= t.consumed) {
                    seq = end;
                    receipt = next;
                    message = last;
                    continue;
                }
            }
            const bytes = if (self.disk) |*d| try d.page(gpa, rev, page_index + 1) else (try self.store_data.load(.{ .thread = t.id, .revision = rev, .page_revision = page_index + 1, .operation = @fromBackingInt(0) })).jsonl;
            defer if (self.disk != null) gpa.free(bytes);
            var lines = std.mem.tokenizeScalar(u8, bytes, '\n');
            while (lines.next()) |line| {
                seq += 1;
                if (receipt < keys.len and keys[receipt].seq == seq) {
                    defer receipt += 1;
                    if (!hydrate_only and through != 0 and receipt < t.consumed) continue;
                    const row = try self.decodeRow(gpa, arena, line);
                    try fillReceipt(t, receipt, keys[receipt], row.receipt orelse return error.Corrupt);
                    continue;
                }
                if (message >= t.history.items.len) return error.Corrupt;
                const dest = &t.history.items[message];
                message += 1;
                if (hydrate_only) {
                    if (message > through or dest.* != .assistant or dest.assistant.len != 0) continue;
                } else if (message <= through and std.mem.findScalar(usize, t.context_state.pins, message) == null) continue;
                const row = try self.decodeRow(gpa, arena, line);
                var saved = row.message orelse return error.Corrupt;
                if (saved == .result) {
                    if (row.image) |ref| {
                        if (saved.result.value.image == null) return error.Corrupt;
                        const data = try self.copyBlob(gpa, ref);
                        defer gpa.free(data);
                        saved.result.value.image.?.data = data;
                        saved.result.value = try t.copyResult(saved.result.value);
                    } else saved.result.value = try t.copyResult(saved.result.value);
                }
                dest.* = saved;
            }
        }
        if (message != t.history.items.len or receipt != keys.len) return error.Corrupt;
    }

    /// Materialize the entire prefix before direct host history access.
    pub fn hydrate(self: *Journal, t: *core.Thread) !void {
        if (self.blocked) return error.PendingCommit;
        if (self.needs_restore or t.journal_generation != self.generation or t.id != self.store_data.thread) return error.StaleWriter;
        if (self.deferred_through == 0) return;
        try self.loadRows(t, self.index.items, self.deferred_through, true);
        self.deferred_through = 0;
    }

    pub fn restoreWindow(self: *Journal, gpa: Allocator, options: core.Options) !core.Thread {
        return self.restoreImpl(gpa, options, true);
    }

    /// Restore into a new instance without replaying external actions.
    pub fn restore(self: *Journal, gpa: Allocator, options: core.Options) !core.Thread {
        return self.restoreImpl(gpa, options, false);
    }

    fn restoreImpl(self: *Journal, gpa: Allocator, options: core.Options, windowed: bool) !core.Thread {
        if (self.blocked) return error.PendingCommit;
        const rev = self.revision();
        if (rev == 0) return error.NotFound;
        const id = self.store_data.thread;
        var t = core.Thread.initWithOptions(gpa, id, options);
        errdefer t.deinit();
        try t.batches.append(gpa, std.heap.ArenaAllocator.init(gpa));
        const arena = t.batches.items[0].allocator();
        const checkpoint = if (self.disk) |d| d.head.state.checkpoint else (try self.store_data.load(.{ .thread = id, .revision = rev, .operation = @fromBackingInt(0) })).checkpoint;
        const state = try cbor.decode(Checkpoint, arena, checkpoint);
        if (!std.mem.eql(u8, try cbor.encode(arena, state.options), try cbor.encode(arena, options))) return error.BindingMismatch;
        if ((state.phase == .parallel) != (state.parallel.len != 0) or
            (state.phase == .after and state.actual == null) or
            (state.actual_image != null and state.actual == null)) return error.Corrupt;
        if (state.script) |script| {
            if ((script.pending == null and state.phase != .parallel) or script.entries.len > js.max_calls or script.images.len > 2) return error.Corrupt;
        }
        if (state.parallel.len != state.slot_images.len or state.parallel.len > @import("model.zig").Builder.max_calls) return error.Corrupt;
        for (state.parallel, state.slot_images) |*slot, ref| {
            if (slot.ticket.thread != id or slot.ticket.attempt == 0 or
                (slot.stage == .after and slot.result == null) or
                (state.script != null and slot.pending == null) or
                (state.script == null and slot.stage == .done and slot.result == null)) return error.Corrupt;
            if (ref) |r| {
                if (slot.result == null or slot.result.?.image == null) return error.Corrupt;
                slot.result.?.image.?.data = try self.copyBlob(arena, r);
            }
        }
        t.parallel = state.parallel;
        t.context_state = state.context_state;
        t.now_ms = state.now_ms;
        if (state.actual) |value| {
            var actual = value;
            if (state.actual_image) |ref| {
                if (actual.image == null) return error.Corrupt;
                const data = try self.copyBlob(gpa, ref);
                defer gpa.free(data);
                actual.image.?.data = data;
                t.actual = try t.copyResult(actual);
            } else t.actual = try t.copyResult(actual);
        }
        t.turn = state.turn;
        t.operation = state.operation;
        if (state.attempt == 0) return error.Corrupt;
        t.attempt = state.attempt;
        t.consumed = state.consumed;
        t.phase = if (state.phase == .tool) .uncertain else state.phase;
        t.actions = state.actions;
        t.next = state.next;
        if (state.script) |s| {
            if (s.images.len != s.refs.len or s.parent.thread != id) return error.Corrupt;
            for (s.images, s.refs) |*image, ref| image.data = try self.copyBlob(arena, ref);
            const restored = try arena.create(Script);
            restored.* = .{ .parent = s.parent, .input = s.input, .pending = s.pending, .images = s.images };
            try restored.entries.appendSlice(arena, s.entries);
            for (s.entries) |entry| restored.bytes += entry.settlement.len;
            t.script = restored;
            try restored.verifyResume(gpa, t.parallel);
        }
        if (state.receipt_count != state.receipts.len or t.consumed > state.receipts.len or t.next > t.actions.len or state.history_count > 262143 or t.context_state.through_seq > state.history_count) return error.Corrupt;
        for (t.context_state.pins) |pin| if (pin == 0 or pin > state.history_count) return error.Corrupt;
        try t.receipts.ensureTotalCapacity(gpa, state.receipts.len);
        var prev: u64 = 0;
        for (state.receipts) |key| {
            if (key.seq <= prev or key.seq > state.history_count + state.receipt_count) return error.Corrupt;
            prev = key.seq;
            t.receipts.appendAssumeCapacity(.{ .input = .{ .id = key.id, .text = "" }, .turn = key.turn });
        }
        try t.history.resize(gpa, state.history_count);
        @memset(t.history.items, .{ .assistant = "" });
        const through = if (windowed and self.disk != null) t.context_state.through_seq else 0;
        try self.loadRows(&t, state.receipts, through, false);
        try self.index.ensureTotalCapacity(gpa, state.receipts.len);
        if (t.phase == .parallel or t.phase == .after or t.phase == .hook or t.phase == .uncertain or t.phase == .resolving_mutation) {
            if (t.next == 0 and t.phase != .parallel) return error.Corrupt;
            // Cancellation and serial dispatch use infallible appends after admission.
            try t.history.ensureUnusedCapacity(gpa, 1 + 2 * t.actions.len + t.receipts.items.len - t.consumed);
        }
        self.generation = if (self.disk) |*d| try d.nextGeneration() else try std.math.add(u64, self.generation, 1);
        self.consumed = t.consumed;
        self.history_count = t.history.items.len;
        self.receipt_count = t.receipts.items.len;
        self.index.clearRetainingCapacity();
        self.index.appendSliceAssumeCapacity(state.receipts);
        self.deferred_through = through;
        self.needs_restore = false;
        t.restored = true;
        t.journal_generation = self.generation;
        return t;
    }
};

const testing = std.testing;
const start: core.Event = .{ .now_ms = 1, .data = .{ .input = .{ .id = @fromBackingInt(1), .text = "Run" } } };

test "publication holds dispatch across a lost acknowledgement and retries only unpublished changes" {
    const gpa = testing.allocator;
    var t = core.Thread.init(gpa, @fromBackingInt(11));
    defer t.deinit();
    var j = Journal.init(t.id);
    defer j.deinit(gpa);
    try testing.expectError(error.OutcomeUnknown, j.step(&t, start, .before_publish));
    try testing.expectError(error.PendingCommit, j.step(&t, start, .none));
    try testing.expectEqual(0, j.store_data.revision());
    const ticket = (try j.publish(&t, .none))[1].request_model.ticket;
    const call = @import("model.zig").Call{ .name = "write", .arguments =
        \\{"path":"a","version":0,"content":"done"}
    };
    try testing.expectError(error.OutcomeUnknown, j.step(&t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .calls = &.{call} } } } }, .lost_ack));
    try testing.expectEqual(2, j.store_data.revision());
    const write = (try j.publish(&t, .none))[0].invoke_tool;
    try testing.expectError(error.NoPendingCommit, j.publish(&t, .none));
    var recovered = try j.restore(gpa, .{});
    defer recovered.deinit();
    try testing.expectEqual(write.ticket, recovered.ticket());
    try testing.expectEqual(.waiting, recovered.status());
    try testing.expectEqual(write.ticket, recovered.pending().?.ticket);
    try testing.expectError(error.StaleWriter, j.step(&t, start, .none));
    const cancel = try j.step(&recovered, .{ .now_ms = 3, .data = .{ .cancel = write.ticket.turn } }, .none);
    try testing.expectEqual(write.ticket, cancel[0].cancel_operation);
    try testing.expectEqual(.waiting, recovered.status());
}

test "restore a pending script approval without reissuing its completed read" {
    const gpa = testing.allocator;
    const opts: core.Options = .{ .before_tool_call = true };
    var t = core.Thread.initWithOptions(gpa, @fromBackingInt(1), opts);
    defer t.deinit();
    var j = Journal.init(t.id);
    defer j.deinit(gpa);
    const ticket = (try j.step(&t, start, .none))[1].request_model.ticket;
    const call = @import("model.zig").Call{ .name = "execute", .arguments =
        \\{"code":"const r=await tools.read({path:'a'});await tools.write({path:'b',content:r.structuredContent.text,version:0});return r.structuredContent.text"}
    };
    const parent = (try j.step(&t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .calls = &.{call} } } } }, .none))[0].run_hook;
    const read = (try j.step(&t, .{ .now_ms = 3, .data = .{ .hook_resolved = .{ .ticket = parent.ticket, .decision = .allow } } }, .none))[0].run_hook;
    _ = try j.step(&t, .{ .now_ms = 4, .data = .{ .hook_resolved = .{ .ticket = read.ticket, .decision = .allow } } }, .none);
    const pending = (try j.step(&t, .{ .now_ms = 5, .data = .{ .tool_result = .{ .ticket = read.ticket, .value = .{ .text = "old", .outcome = .ok } } } }, .none))[0].run_hook;
    try testing.expectError(error.BindingMismatch, j.restore(gpa, .{}));
    var restored = try j.restore(gpa, opts);
    defer restored.deinit();
    try testing.expectEqual(.waiting, restored.status());
    const granted = (try j.step(&restored, .{ .now_ms = 6, .data = .{ .hook_resolved = .{ .ticket = pending.ticket, .decision = .allow } } }, .none))[0].invoke_tool;
    try testing.expectEqualStrings("old", granted.action.write.content);
    const result = (try j.step(&restored, .{ .now_ms = 7, .data = .{ .tool_result = .{ .ticket = granted.ticket, .value = .{ .outcome = .ok } } } }, .none))[0].request_model;
    try testing.expectEqual(3, result.messages.len);
    try testing.expectEqualStrings("\"old\"", result.messages[2].result.value.text);
    var again = try j.restore(gpa, opts);
    defer again.deinit();
    try testing.expectEqual(1, (try j.step(&again, start, .none)).len);
    try testing.expectEqualStrings("\"old\"", again.history.items[2].result.value.text);
}

test "restore after execution runs only the result hook" {
    const gpa = testing.allocator;
    const opts: core.Options = .{ .after_tool_call = true };
    var t = core.Thread.initWithOptions(gpa, @fromBackingInt(1), opts);
    defer t.deinit();
    var j = Journal.init(t.id);
    defer j.deinit(gpa);
    const first = (try j.step(&t, start, .none))[1].request_model.ticket;
    const call = @import("model.zig").Call{ .name = "write", .arguments =
        \\{"path":"a","version":0,"content":"only once"}
    };
    const issued = (try j.step(&t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = first, .value = .{ .calls = &.{call} } } } }, .none))[0].invoke_tool;
    const actual: core.Event = .{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = issued.ticket, .value = .{ .outcome = .ok, .text = "only once", .version = 1 } } } };
    const hook = (try j.step(&t, actual, .none))[0].run_after;
    try testing.expectEqualStrings("only once", hook.value.text);
    var recovered = try j.restore(gpa, opts);
    defer recovered.deinit();
    const resumed = recovered.resumeAfter().?.run_after;
    try testing.expectEqual(issued.ticket, resumed.call.ticket);
    try testing.expectEqualStrings("only once", resumed.value.text);
    const processed: core.Event = .{ .now_ms = 4, .data = .{ .transformed = .{ .ticket = resumed.call.ticket, .text = "updated" } } };
    const result = (try j.step(&recovered, processed, .none))[0].request_model.messages[2].result.value;
    try testing.expectEqualStrings("updated", result.text);
    try testing.expectEqual(1, result.version.?);
    try testing.expectEqual(.ok, result.outcome);
    try testing.expectEqual(0, (try j.step(&recovered, processed, .none)).len);
}

fn attachmentRoundTrip(gpa: Allocator) !void {
    var t = core.Thread.init(gpa, @fromBackingInt(8));
    defer t.deinit();
    var journal = Journal.init(t.id);
    defer journal.deinit(gpa);
    const first = (try journal.step(&t, start, .none))[1].request_model.ticket;
    const call = @import("model.zig").Call{ .name = "read", .arguments = "{\"path\":\"logo.png\"}" };
    const read = (try journal.step(&t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = first, .value = .{ .calls = &.{call} } } } }, .none))[0].invoke_tool;
    const bytes = @embedFile("codec/fixtures/red.png");
    const image = (try @import("image.zig").Image.inspect(bytes)).?;
    _ = try journal.step(&t, .{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = read.ticket, .value = .{ .outcome = .ok, .image = image } } } }, .none);
    try testing.expectEqual(1, journal.attachments.blobs.count());
    var restored = try journal.restore(gpa, .{});
    defer restored.deinit();
    try testing.expectEqualSlices(u8, bytes, restored.history.items[2].result.value.image.?.data);
}

test "attachment publication and restore are leak free under allocation faults" {
    try testing.checkAllAllocationFailures(testing.allocator, attachmentRoundTrip, .{});
}

test "native journal recovers published dispatch and attached images across reopening" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    const id: core.ThreadId = @fromBackingInt(99);
    const bytes = @embedFile("codec/fixtures/red.png");
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, id);
        defer j.deinit(gpa);
        var t = core.Thread.init(gpa, id);
        defer t.deinit();
        try testing.expectError(error.OutcomeUnknown, j.step(&t, start, .lost_ack));
        const ticket = (try j.publish(&t, .none))[1].request_model.ticket;
        try testing.expectError(error.NoPendingCommit, j.publish(&t, .none));
        const call = @import("model.zig").Call{ .name = "read", .arguments = "{\"path\":\"a\"}" };
        const read = (try j.step(&t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .calls = &.{call} } } } }, .none))[0].invoke_tool;
        const img = (try Image.inspect(bytes)).?;
        try testing.expectError(error.OutcomeUnknown, j.step(&t, .{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = read.ticket, .value = .{ .outcome = .ok, .image = img } } } }, .lost_ack));
    }
    var j = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j.deinit(gpa);
    var t = try j.restore(gpa, .{});
    defer t.deinit();
    try testing.expectEqual(3, j.revision());
    const interval = try j.window(gpa, 3, 2, 2);
    defer gpa.free(interval);
    try testing.expectEqual(1, std.mem.countScalar(u8, interval, '\n'));
    try testing.expectError(error.Expired, j.window(gpa, 2, 1, 2));
    const orphan = try blobs.digest("orphan");
    const extra = try j.disk.?.objects.createFile(testing.io, &std.fmt.bytesToHex(orphan, .lower), .{});
    extra.close(testing.io);
    try testing.expectEqual(1, try j.collect(gpa));
    try testing.expectEqual(0, try j.collect(gpa));
    const kept = try j.disk.?.readBlob(gpa, try blobs.digest(bytes));
    defer gpa.free(kept);
    try testing.expectEqualSlices(u8, bytes, kept);
    try testing.expectEqualSlices(u8, bytes, t.history.items[2].result.value.image.?.data);
    try testing.expectEqual(1, (try j.step(&t, start, .none)).len);
    try testing.expectEqual(1, t.receipts.items.len);
}

test "window restore preserves pins, receipt identity, global references and future appends" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    const id: core.ThreadId = @fromBackingInt(89);
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, id);
        defer j.deinit(gpa);
        var t = core.Thread.init(gpa, id);
        defer t.deinit();
        for (1..4) |i| {
            const request = (try j.step(&t, .{ .now_ms = i, .data = .{ .input = .{ .id = @fromBackingInt(i), .text = "question" } } }, .none))[1].request_model;
            if (i != 3) _ = try j.step(&t, .{ .now_ms = i, .data = .{ .response = .{ .ticket = request.ticket, .value = .{ .text = "original answer" } } } }, .none);
        }
        t.context_state = .{ .through_seq = 4, .summary = "previous turns", .pins = &.{1} };
        _ = try j.reissue(&t, try t.reissue(), .none);
    }
    var j = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j.deinit(gpa);
    var partial = try j.restoreWindow(gpa, .{});
    defer partial.deinit();
    try testing.expectEqualStrings("question", partial.history.items[0].user.text);
    try testing.expectEqualStrings("", partial.history.items[1].assistant);
    try testing.expectEqualStrings("question", partial.history.items[4].user.text);
    try testing.expectEqualStrings("", partial.receipts.items[1].input.text);
    try testing.expectError(error.InputConflict, j.step(&partial, start, .none));
    const duplicate = (try j.step(&partial, .{ .now_ms = 5, .data = .{ .input = .{ .id = @fromBackingInt(2), .text = "question" } } }, .none))[0].accepted;
    try testing.expectEqual(@as(core.TurnId, @fromBackingInt(2)), duplicate.turn);
    const next: core.Event = .{ .now_ms = 6, .data = .{ .input = .{ .id = @fromBackingInt(4), .text = "new input" } } };
    _ = try j.step(&partial, next, .none);
    const call = @import("model.zig").Call{ .name = "read", .arguments = "{\"path\":\"history://c2\"}" };
    _ = try j.step(&partial, .{ .now_ms = 7, .data = .{ .response = .{ .ticket = partial.ticket(), .value = .{ .calls = &.{call} } } } }, .none);
    try testing.expectEqualStrings("original answer", partial.history.items[1].assistant);
    try testing.expectEqualStrings("original answer", partial.history.items[6].result.value.text);
    var full = try j.restore(gpa, .{});
    defer full.deinit();
    try testing.expectEqual(4, full.receipts.items.len);
    try testing.expectEqualStrings("original answer", full.history.items[3].assistant);
    try testing.expectEqualStrings("new input", full.history.items[7].user.text);
    try testing.expectEqualStrings("original answer", full.history.items[6].result.value.text);
}

test "history records use decimal strings for cross-language IDs" {
    const gpa = testing.allocator;
    const row: Record = .{ .seq = "1", .id = "1", .type = "receipt", .receipt = .{ .input = .{ .id = @fromBackingInt(std.math.maxInt(u64)), .text = "hi" }, .turn = @fromBackingInt(7) } };
    const bytes = try std.json.Stringify.valueAlloc(gpa, row, .{});
    defer gpa.free(bytes);
    try testing.expectEqualStrings(
        \\{"v":1,"seq":"1","id":"1","type":"receipt","receipt":{"input":{"id":"18446744073709551615","text":"hi"},"turn":"7"},"message":null,"image":null,"overflow":null}
    , bytes);
    const parsed = try std.json.parseFromSlice(Record, gpa, bytes, .{});
    defer parsed.deinit();
    try testing.expectEqual(row.receipt.?.input.id, parsed.value.receipt.?.input.id);
}

test "a hundred thousand records restore only the compacted window and preserve sequence positions" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    const id: core.ThreadId = @fromBackingInt(88);
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, id);
        defer j.deinit(gpa);
        const checkpoint = try cbor.encode(gpa, Checkpoint{
            .history_count = 100000,
            .receipt_count = 0,
            .receipts = &.{},
            .context_state = .{ .through_seq = 99990, .summary = "earlier messages" },
            .phase = .idle,
            .attempt = 1,
            .parallel = &.{},
            .slot_images = &.{},
            .actual = null,
            .script = null,
            .now_ms = 0,
            .operation = 1,
            .turn = 1,
            .options = .{},
            .actions = &.{},
            .next = 0,
            .consumed = 0,
        });
        defer gpa.free(checkpoint);
        try @import("disk.zig").installWindowFixture(&j.disk.?, checkpoint);
    }
    var j = try Journal.open(gpa, testing.io, tmp.dir, id);
    defer j.deinit(gpa);
    var t = try j.restoreWindow(gpa, .{});
    defer t.deinit();
    try testing.expectEqual(100000, t.history.items.len);
    try testing.expectEqualStrings("", t.history.items[99989].assistant);
    try testing.expectEqualStrings("reply 99991", t.history.items[99990].assistant);
    try testing.expectEqualStrings("reply 100000", t.history.items[99999].assistant);
    const reads = j.disk.?.history_reads;
    try testing.expectEqual(2, reads.segments);
    try testing.expectEqual(2 * 136 * 168, reads.bytes);
}
