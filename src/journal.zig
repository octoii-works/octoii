//! Commit-gated Thread transitions and recovery.
const Roots = @import("disk.zig").Roots;
const Disk = @import("disk.zig").Disk;
const cbor = @import("state_cbor.zig");
const Image = @import("model.zig").Image;
const std = @import("std");
const core = @import("thread.zig");
const store = @import("storage.zig");
const blobs = @import("blobs.zig");
const logs = @import("shell_log.zig");
const Script = @import("script.zig").Script;
const js = @import("codemode.zig");
const Allocator = std.mem.Allocator;

const ReceiptKey = struct {
    position: usize = 0,
    id: core.InputId,
    turn: core.TurnId,
    seq: u64,
    digest: blobs.Digest,
};

pub const Evidence = struct {
    // Non-secret model names for native lookup. Options carry the identity
    // that the host must independently reproduce before sending a request.
    active_model: ?[]const u8 = null,
    next_model: ?[]const u8 = null,
    instructions: ?blobs.Digest = null,
    expected_file: ?struct { ticket: core.Ticket, digest: blobs.Digest } = null,
};

const Checkpoint = struct {
    history_ids: @import("history.zig").Ids = .{},
    outputs: []const logs.Entry = &.{},
    evidence: Evidence = .{},
    attempt: u32,
    receipts: []const ReceiptKey,
    markers: []const u64,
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
    origins: []const @import("model.zig").Origin = &.{},
    next: usize,
    options: core.Options,
    next_binding: ?core.ModelBinding = null,
    actual: ?core.Result,
    actual_image: ?blobs.Ref = null,
    script: ?struct {
        parent: core.Ticket,
        input: js.Input,
        entries: []const js.Entry,
        cursor: u16,
        pending: ?Script.Pending,
        images: []Image,
        refs: []const blobs.Ref,
    },
};

pub const Attempt = struct {
    ticket: core.Ticket,
    purpose: enum { conversation, summary } = .conversation,
    chunk: ?usize = null,
    model_id: ?u64 = null,
    failure: ?core.Failure = null,
    usage: @import("model.zig").Usage,
};

// Unarchived attempts are bounded and travel with the checkpoint. The next
// message stores them once, without changing model or history positions.
const Saved = struct {
    version: u8 = 11,
    config_revision: u64 = 0,
    state: Checkpoint,
    retry: core.Retry,
    reports: []const Attempt,

    fn decode(arena: Allocator, bytes: []const u8) !Saved {
        if (bytes.len == 0) return error.Corrupt;
        if (bytes[0] != 0x85) return error.UnsupportedVersion;
        const saved = try cbor.decode(Saved, arena, bytes);
        if (saved.version != 11) return error.UnsupportedVersion;
        if (saved.retry.count > core.Retry.max_retries or saved.retry.spent_ms > core.Retry.max_wait_ms or saved.reports.len > 256 or
            (saved.retry.due_ms != null and (saved.state.phase != .model_request or saved.retry.count == 0))) return error.Corrupt;
        return saved;
    }
};

const Marker = union(enum) {
    configuration: struct { revision: u64, provider: []const u8, deferred: bool, tools: core.ToolSet },
    compaction: struct { through_seq: usize, summary_digest: []const u8 },
    turn_finished: struct { turn: core.TurnId, outcome: core.Outcome },
};

const Record = struct {
    marker: ?Marker = null,
    v: u8 = 1,
    seq: []const u8,
    id: []const u8,
    type: []const u8,
    receipt: ?core.Receipt = null,
    message: ?core.Message = null,
    image: ?blobs.Ref = null,
    overflow: ?blobs.Ref = null,
    source: ?core.Source = null,
    attempts: []const Attempt = &.{},
    outputs: []const logs.Entry = &.{},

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
                    // The append-only receipt records acceptance. Injection
                    // may happen much later and belongs to the checkpoint.
                    if (comptime @TypeOf(value) == core.Receipt and std.mem.eql(u8, field, "position")) continue;
                    if (comptime @TypeOf(value) == Record and (std.mem.eql(u8, field, "attempts") or std.mem.eql(u8, field, "outputs"))) {
                        const items = @field(value, field);
                        if (items.len != 0) {
                            try writer.objectField(field);
                            try writer.beginArray();
                            for (items) |item| try writeField(writer, item);
                            try writer.endArray();
                        }
                    } else if (comptime @TypeOf(value) == Record and (std.mem.eql(u8, field, "source") or std.mem.eql(u8, field, "marker"))) {
                        if (@field(value, field)) |source| {
                            try writer.objectField(field);
                            try writeField(writer, source);
                        }
                    } else if (comptime @TypeOf(value) == core.Input and std.mem.eql(u8, field, "pipe_offset")) {
                        if (value.pipe_offset) |offset| {
                            try writer.objectField(field);
                            try writer.write(offset);
                        }
                    } else {
                        try writer.objectField(field);
                        try writeField(writer, @field(value, field));
                    }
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
    outputs: std.ArrayList(logs.Entry) = .empty,
    expiring: ?u64 = null,
    reports: std.ArrayList(Attempt) = .empty,
    evidence: Evidence = .{},
    store_data: store.Store,
    disk: ?Disk = null,
    needs_restore: bool = false,
    index: std.ArrayList(ReceiptKey) = .empty,
    markers: std.ArrayList(u64) = .empty,
    saved_config: u64 = 0,
    saved_cut: usize = 0,
    saved_summary: ?blobs.Digest = null,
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
    exchange: struct {
        phase: enum { idle, receipt, commit, probe, confirmed } = .idle,
        operation: u64 = 0,
        awaiting: bool = false,
        page: u64 = 0,
        receipt: usize = 0,
    } = .{},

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

    /// A summary-only fork has no message segment. Inspect the published
    /// checkpoint without taking a writer lease or replaying any history.
    pub fn hasSummary(gpa: Allocator, io: std.Io, dir: std.Io.Dir, id: core.ThreadId) !bool {
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        const a = scratch.allocator();
        const checkpoint = try Disk.inspectCheckpoint(a, io, dir, id);
        if (checkpoint.len == 0) return false;
        return (try Saved.decode(a, checkpoint)).state.context_state.summary.len != 0;
    }

    pub fn activeModel(gpa: Allocator, io: std.Io, dir: std.Io.Dir, id: core.ThreadId) !?[]const u8 {
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        const a = scratch.allocator();
        const checkpoint = try Disk.inspectCheckpoint(a, io, dir, id);
        if (checkpoint.len == 0) return null;
        const state = (try Saved.decode(a, checkpoint)).state;
        if (state.phase == .idle) return null;
        const name = state.evidence.active_model orelse return null;
        _ = try @import("config.zig").splitModel(name);
        return try gpa.dupe(u8, name);
    }

    pub fn checkWriter(self: *const Journal) !void {
        if (self.blocked) return error.PendingCommit;
        if (self.needs_restore) return error.RestoreRequired;
        if (self.disk) |*disk| try disk.checkWriter();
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
        self.outputs.deinit(gpa);
        self.index.deinit(gpa);
        self.markers.deinit(gpa);
        self.reports.deinit(gpa);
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

    fn append(self: *Journal, gpa: Allocator, arena: Allocator, buf: *std.ArrayList(u8), seq: *u64, receipt: ?core.Receipt, message: ?core.Message, source: ?core.Source, attempts: []const Attempt, outputs: []const logs.Entry) !void {
        seq.* = try std.math.add(u64, seq.*, 1);
        const key = try std.fmt.allocPrint(arena, "{d}", .{seq.*});
        var row: Record = .{ .seq = key, .id = key, .type = if (message) |msg| @tagName(msg) else "receipt", .receipt = receipt, .message = message, .source = source, .attempts = attempts, .outputs = outputs };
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

    fn appendMarker(self: *Journal, gpa: Allocator, arena: Allocator, buf: *std.ArrayList(u8), seq: *u64, marker: Marker) !void {
        if (self.markers.items.len >= 262143) return error.HistoryLimit;
        seq.* = try std.math.add(u64, seq.*, 1);
        const key = try std.fmt.allocPrint(arena, "{d}", .{seq.*});
        const row: Record = .{ .seq = key, .id = key, .type = @tagName(marker), .marker = marker };
        const line = try std.json.Stringify.valueAlloc(arena, row, .{});
        if (line.len >= store.max_line or buf.items.len + line.len + 1 > store.max_page) return error.PageTooLarge;
        try buf.appendSlice(gpa, line);
        try buf.append(gpa, '\n');
        try self.markers.append(gpa, seq.*);
    }

    fn summaryDigest(t: *const core.Thread) ?blobs.Digest {
        if (t.context_state.summary.len == 0) return null;
        var digest: blobs.Digest = undefined;
        std.crypto.hash.Blake3.hash(t.context_state.summary, &digest, .{});
        return digest;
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
            try self.append(gpa, arena, &buf, &seq, receipt, null, null, &.{}, &.{});
            self.index.appendAssumeCapacity(.{ .seq = seq, .id = receipt.input.id, .turn = receipt.turn, .digest = try blobs.digest(receipt.input.text) });
        }
        if (t.consumed < self.consumed or t.consumed > t.receipts.items.len) return error.Corrupt;
        for (self.consumed..t.consumed) |i| self.index.items[i].position = t.receipts.items[i].position;
        if (self.expiring) |now| {
            for (self.outputs.items) |*entry| {
                if (!due(entry.*, t, now)) continue;
                seq = try std.math.add(u64, seq, 1);
                entry.expired_seq = seq;
                try buf.appendSlice(gpa, try logs.tombstone(arena, entry.*));
                try buf.append(gpa, '\n');
                if (buf.items.len > store.max_page) return error.PageTooLarge;
            }
        }
        var output_start = self.outputs.items.len;
        while (output_start > 0 and self.outputs.items[output_start - 1].message > self.history_count) output_start -= 1;
        for (t.history.items[self.history_count..], self.history_count + 1..) |msg, pos| {
            const from = output_start;
            while (output_start < self.outputs.items.len and self.outputs.items[output_start].message == pos) : (output_start += 1) {
                if (msg != .result) return error.Corrupt;
                self.outputs.items[output_start].record = try std.math.add(u64, seq, 1);
            }
            try self.append(gpa, arena, &buf, &seq, null, msg, t.inherited.get(pos), if (pos == self.history_count + 1) self.reports.items else &.{}, self.outputs.items[from..output_start]);
        }
        const marker_count = self.markers.items.len;
        errdefer self.markers.shrinkRetainingCapacity(marker_count);
        if (t.config_revision != self.saved_config) {
            const binding = t.next_binding orelse core.ModelBinding.from(t.options);
            try self.appendMarker(gpa, arena, &buf, &seq, .{ .configuration = .{
                .revision = t.config_revision,
                .provider = &std.fmt.bytesToHex(binding.provider_identity, .lower),
                .deferred = t.next_binding != null,
                .tools = t.options.tools,
            } });
        }
        const summary = summaryDigest(t);
        if (t.context_state.through_seq != self.saved_cut or !std.meta.eql(summary, self.saved_summary)) {
            const digest = std.fmt.bytesToHex(summary orelse @as(blobs.Digest, @splat(0)), .lower);
            try self.appendMarker(gpa, arena, &buf, &seq, .{ .compaction = .{
                .through_seq = t.context_state.through_seq,
                .summary_digest = if (summary != null) &digest else "",
            } });
        }
        for (self.withheld[0..self.count]) |effect| {
            if (effect == .finished) try self.appendMarker(gpa, arena, &buf, &seq, .{ .turn_finished = .{
                .turn = effect.finished.turn,
                .outcome = effect.finished.outcome,
            } });
        }
        const slots = try arena.dupe(core.Slot, t.parallel);
        const slot_images = try arena.alloc(?blobs.Ref, slots.len);
        for (slots, slot_images) |*slot, *ref| {
            ref.* = null;
            if (slot.result) |*value| if (value.image) |*img| {
                ref.* = try self.putBlob(gpa, img.data);
                img.data = "";
            };
        }
        if (t.next_binding == null) {
            if (self.evidence.next_model) |model| self.evidence.active_model = model;
            self.evidence.next_model = null;
        }
        var state: Checkpoint = .{
            .outputs = self.outputs.items,
            .history_ids = t.history_ids,
            .evidence = self.evidence,
            .attempt = t.attempt,
            .receipts = self.index.items,
            .markers = self.markers.items,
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
            .next_binding = t.next_binding,
            .actions = t.actions,
            .origins = t.origins,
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
            state.script = .{ .parent = s.parent, .input = s.input, .cursor = s.cursor, .entries = s.entries.items, .pending = s.pending, .images = images, .refs = refs };
        }
        if (state.actual) |*value| {
            if (value.image) |*image| {
                state.actual_image = try self.putBlob(gpa, image.data);
                image.data = "";
            }
        }
        const checkpoint = try cbor.encode(gpa, Saved{ .config_revision = t.config_revision, .state = state, .retry = t.retry, .reports = if (t.history.items.len == self.history_count) self.reports.items else &.{} });
        errdefer gpa.free(checkpoint);
        if (checkpoint.len > store.max_checkpoint) return error.CheckpointTooLarge;
        const after = try store.advance(gpa, cursor, buf.items);
        return .{ .thread = t.id, .expected_revision = base, .revision = target, .commit_id = @fromBackingInt(target), .before = cursor, .after = after, .jsonl = try buf.toOwnedSlice(gpa), .checkpoint = checkpoint };
    }

    /// Register only a completed, durable log produced by the native shell.
    /// Its owning message may be produced later when a parent script ends.
    pub fn recordShell(self: *Journal, t: *core.Thread, ticket: core.Ticket, output: @import("shell.zig").Output, deadline: ?u64) !void {
        try self.checkWriter();
        const disk = if (self.disk) |*disk| disk else return error.NativeStoreRequired;
        if (t.journal_generation != self.generation or (t.phase != .tool and t.phase != .resolving_mutation) or !std.meta.eql(ticket, t.ticket()) or
            t.id != self.store_data.thread or self.history_count != t.history.items.len) return error.WrongThread;
        const action = if (t.script) |script| (script.pending orelse return error.WrongThread).action else t.actions[t.next - 1];
        if (action != .shell) return error.WrongThread;
        if (output.save_error != null or output.path == null) return;
        for (self.outputs.items) |previous| if (std.mem.eql(u8, &previous.id, &output.id)) return error.DuplicateLog;
        if (self.outputs.items.len >= 32768) return error.HistoryLimit;
        const entry = logs.Entry{ .id = output.id, .digest = output.digest, .size = output.total_bytes, .message = self.history_count + 1, .deadline = deadline };
        const dir = try logs.directory(disk, false);
        defer dir.close(disk.io);
        if (!std.mem.eql(u8, std.fs.path.basenamePosix(output.path.?), &entry.name())) return error.InvalidPath;
        try entry.verify(disk);
        try logs.sync(dir, disk.io);
        try logs.sync(disk.dir, disk.io);
        try self.outputs.append(t.gpa, entry);
    }

    fn due(entry: logs.Entry, t: *const core.Thread, now: u64) bool {
        const deadline = entry.deadline orelse return false;
        return now >= deadline and entry.expired_seq == 0 and entry.record != 0 and
            entry.message <= t.context_state.through_seq and std.mem.findScalar(usize, t.context_state.pins, entry.message) == null;
    }

    fn hideExpired(t: *core.Thread, entries: []const logs.Entry) void {
        for (entries) |entry| {
            if (entry.expired_seq == 0) continue;
            const item = &t.history.items[entry.message - 1];
            if (item.* != .result) continue;
            const value = &item.result.value;
            const path = value.output_path orelse continue;
            if (!std.mem.eql(u8, std.fs.path.basenamePosix(path), &entry.name())) continue;
            t.gpa.free(path);
            value.output_path = null;
            value.output_expired = true;
        }
    }

    /// Publish tombstones before unlinking. A pending publication must be
    /// reconciled with publish(), just like a normal Thread transition.
    pub fn expireOutputs(self: *Journal, t: *core.Thread, now: u64, fault: store.Fault) !void {
        try self.checkIdle(t);
        try self.checkWriter();
        if (t.compacting) return error.Busy;
        const disk = if (self.disk) |*d| d else return error.NativeStoreRequired;
        var found = false;
        for (self.outputs.items) |entry| {
            if (!due(entry, t, now)) continue;
            try entry.verify(disk);
            found = true;
        }
        if (!found) return;
        const cursor = disk.head.state.cursor.seq;
        self.expiring = now;
        self.blocked = true;
        self.count = 0;
        errdefer if (self.pending == null) {
            for (self.outputs.items) |*entry| {
                if (entry.expired_seq > cursor) entry.expired_seq = 0;
            }
            self.expiring = null;
            self.blocked = false;
            t.storage_blocked = false;
        };
        _ = try self.publish(t, fault);
    }

    pub fn checkOutput(self: *Journal, a: Allocator, path: []const u8) !void {
        const name = std.fs.path.basenamePosix(path);
        if (name.len != 42 or !std.mem.startsWith(u8, name, "shell-")) return;
        const disk = if (self.disk) |*d| d else return;
        for (self.outputs.items) |entry| {
            if (!std.mem.eql(u8, &entry.name(), name)) continue;
            const root = try disk.dir.realPathFileAlloc(disk.io, ".", a);
            defer a.free(root);
            const expected = try logs.path(a, root, entry);
            defer a.free(expected);
            if (std.mem.eql(u8, path, expected)) return entry.verify(disk);
        }
    }

    pub fn collectOutputs(self: *Journal) !usize {
        try self.checkWriter();
        const disk = if (self.disk) |*d| d else return error.NativeStoreRequired;
        return logs.collect(disk, self.outputs.items);
    }

    pub const Output = union(enum) { storage: store.Effect, actions: []const core.Effect };

    /// Use an in-memory journal as a mirror of an asynchronous host. A
    /// successful begin owns the event. The host retains queued later events.
    pub fn begin(self: *Journal, t: *core.Thread, event: core.Event) !Output {
        if (self.disk != null) return error.AsyncHostRequired;
        try self.checkWriter();
        if (t.journal_generation != self.generation or t.id != self.store_data.thread) return error.StaleWriter;
        if (self.exchange.operation == std.math.maxInt(u64)) return error.Overflow;
        if (event.data == .input) {
            const input = event.data.input;
            for (self.index.items, 0..) |key, i| {
                if (key.id != input.id) continue;
                if (i >= t.receipts.items.len) return error.WrongThread;
                const saved = t.receipts.items[i].input;
                if (saved.id != input.id or saved.pipe_offset != input.pipe_offset or !std.mem.eql(u8, saved.text, input.text)) return error.InputConflict;
                self.exchange.page = try self.store_data.pageAt(key.seq);
                self.exchange.receipt = i;
                self.exchange.phase = .receipt;
                self.blocked = true;
                t.storage_blocked = true;
                return self.continueStorage(t);
            }
        }
        const status = t.status();
        try self.stage(t, event);
        t.committed_status = status;
        t.storage_blocked = true;
        self.exchange.phase = .commit;
        return self.continueStorage(t);
    }

    /// Retry only after a failed reply or local allocation failure. An
    /// unanswered commit first requires an explicit unknown-outcome event.
    pub fn continueStorage(self: *Journal, t: *core.Thread) !Output {
        const x = &self.exchange;
        if (x.phase == .idle or !self.blocked) return error.NoPendingCommit;
        if (x.awaiting) return error.Busy;
        if (t.id != self.store_data.thread or t.journal_generation != self.generation or !t.storage_blocked) return error.StaleWriter;
        if (x.phase == .confirmed) {
            errdefer t.committed_status = null;
            const actions = try self.publishLocal(t, .none);
            x.phase = .idle;
            return .{ .actions = actions };
        }
        errdefer t.committed_status = null;
        if (x.phase == .commit and self.pending == null) self.pending = try self.prepare(t);
        x.operation = try std.math.add(u64, x.operation, 1);
        x.awaiting = true;
        const request = self.storageIdentity();
        return .{ .storage = switch (x.phase) {
            .receipt => .{ .load = .{ .request = request, .target = .{ .page = x.page } } },
            .probe => .{ .load = .{ .request = request, .target = .head } },
            .commit => .{ .commit = .{ .request = request, .change = self.pending.?, .attachments = &self.attachments } },
            else => unreachable,
        } };
    }

    fn storageIdentity(self: *const Journal) store.Request {
        return .{ .thread = self.store_data.thread, .operation = @fromBackingInt(self.exchange.operation), .revision = self.revision() };
    }

    pub fn storageReply(self: *Journal, t: *core.Thread, event: store.Event) !Output {
        const x = &self.exchange;
        if (!x.awaiting or !std.meta.eql(self.storageIdentity(), event.identity())) return error.StaleReply;
        if (t.id != self.store_data.thread or t.journal_generation != self.generation or !t.storage_blocked) return error.StaleWriter;
        switch (event) {
            .committed => |reply| {
                if (x.phase != .commit) return error.UnexpectedReply;
                const c = self.pending.?;
                const ack = reply.ack;
                if (ack.thread != c.thread or ack.commit_id != c.commit_id or ack.revision != c.revision or !std.meta.eql(ack.cursor, c.after)) return error.CommitConflict;
                x.phase = .confirmed;
            },
            .commit_failed => |failure| {
                if (x.phase != .commit) return error.UnexpectedReply;
                x.awaiting = false;
                t.committed_status = null;
                if (failure.outcome == .unpublished) return error.CommitFailed;
                x.phase = .probe;
            },
            .loaded => |reply| {
                if (x.phase != .receipt and x.phase != .probe) return error.UnexpectedReply;
                x.awaiting = false;
                switch (reply.result) {
                    .failed => return error.LoadFailed,
                    .expired => return error.Expired,
                    .missing => return error.NotFound,
                    .corrupt => return error.Corrupt,
                    .page => |page| {
                        if (x.phase != .receipt) return error.UnexpectedReply;
                        const expected = try self.store_data.load(.{ .thread = t.id, .operation = reply.request.operation, .revision = reply.request.revision, .page_revision = x.page });
                        if (!std.meta.eql(page.request, expected.request)) return error.StaleReply;
                        if (page.commit_id != expected.commit_id or !std.meta.eql(page.cursor, expected.cursor) or
                            !std.meta.eql(page.page_start, expected.page_start) or !std.meta.eql(page.page_end, expected.page_end) or
                            !std.mem.eql(u8, page.jsonl, expected.jsonl) or !std.mem.eql(u8, page.checkpoint, expected.checkpoint)) return error.Corrupt;
                        const key = self.index.items[x.receipt];
                        self.withheld[0] = .{ .accepted = .{ .input = key.id, .turn = key.turn } };
                        x.phase = .idle;
                        self.blocked = false;
                        t.storage_blocked = false;
                        return .{ .actions = self.withheld[0..1] };
                    },
                    .head => |head| {
                        if (x.phase != .probe) return error.UnexpectedReply;
                        const c = self.pending.?;
                        if (std.meta.eql(head, store.Head{ .revision = c.revision, .cursor = c.after, .digest = c.digest() })) {
                            x.phase = .confirmed;
                        } else if (std.meta.eql(head, try self.store_data.headState())) {
                            x.phase = .commit;
                            return error.CommitFailed;
                        } else return error.CommitConflict;
                    },
                }
            },
        }
        x.awaiting = false;
        return self.continueStorage(t);
    }

    /// Drive this thread exclusively via this journal. A failed save blocks
    /// further input until publish succeeds; never submit the event twice.
    pub fn step(self: *Journal, t: *core.Thread, event: core.Event, fault: store.Fault) ![]const core.Effect {
        try self.stage(t, event);
        return self.publish(t, fault);
    }

    fn stage(self: *Journal, t: *core.Thread, event: core.Event) !void {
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
        const report: ?Attempt = if (t.phase != .model_request or t.retry.due_ms != null) null else switch (event.data) {
            .response => |r| if (std.meta.eql(r.ticket, t.ticket())) .{ .ticket = r.ticket, .usage = r.value.usage, .model_id = r.value.usage_basis } else null,
            .model_failed => |f| if (std.meta.eql(f.ticket, t.ticket())) .{ .ticket = f.ticket, .usage = f.usage, .failure = f.reason } else null,
            .interrupted => |id| if (std.meta.eql(id, t.ticket())) .{ .ticket = id, .usage = .{}, .failure = .interrupted } else null,
            else => null,
        };
        if (report != null) try self.reserveReport(t.gpa);
        const effects = try t.step(event);
        if (report) |entry| self.reports.appendAssumeCapacity(entry);
        self.count = effects.len;
        @memcpy(self.withheld[0..effects.len], effects);
        self.blocked = true;
    }

    fn reserveReport(self: *Journal, gpa: Allocator) !void {
        if (self.reports.items.len >= 256) return error.AttemptLimit;
        try self.reports.ensureUnusedCapacity(gpa, 1);
    }

    /// Freeze the exact transport body before the first dispatch. Credentials
    /// and connection settings are not part of this byte string.
    pub fn bindRequest(self: *Journal, t: *core.Thread, ticket: core.Ticket, bytes: []const u8) !void {
        if (self.blocked) return error.PendingCommit;
        if (self.needs_restore or self.generation != t.journal_generation) return error.StaleWriter;
        if (t.id != self.store_data.thread or t.phase != .model_request or !std.meta.eql(ticket, t.ticket()) or
            t.retry.due_ms != null or self.history_count != t.history.items.len or self.receipt_count != t.receipts.items.len) return error.InvalidRequest;
        var hash: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(bytes, &hash, .{});
        if (t.retry.fingerprint) |previous| {
            if (!std.mem.eql(u8, &previous, &hash)) return error.RequestChanged;
            return;
        }
        t.retry.fingerprint = hash;
        self.count = 0;
        self.blocked = true;
        _ = self.publish(t, .none) catch |err| switch (err) {
            error.OutcomeUnknown => try self.publish(t, .none),
            else => return err,
        };
    }

    /// Record a summary or overflow attempt before issuing a replacement.
    pub fn recordAttempt(self: *Journal, t: *core.Thread, report: Attempt) !void {
        if (self.blocked) return error.PendingCommit;
        if (self.needs_restore or self.generation != t.journal_generation) return error.StaleWriter;
        if (t.id != self.store_data.thread or !std.meta.eql(t.ticket(), report.ticket) or
            self.history_count != t.history.items.len or self.receipt_count != t.receipts.items.len) return error.WrongThread;
        try self.reserveReport(t.gpa);
        self.reports.appendAssumeCapacity(report);
        self.count = 0;
        self.blocked = true;
        _ = self.publish(t, .none) catch |err| switch (err) {
            error.OutcomeUnknown => try self.publish(t, .none),
            else => return err,
        };
    }

    pub fn checkIdle(self: *Journal, t: *const core.Thread) !void {
        if (self.blocked) return error.PendingCommit;
        if (self.needs_restore) return error.RestoreRequired;
        if (t.journal_generation != self.generation) return error.StaleWriter;
        if (t.phase != .idle or t.id != self.store_data.thread or t.history.items.len != self.history_count or
            t.receipts.items.len != self.receipt_count or t.consumed != self.receipt_count) return error.WrongThread;
    }

    /// The destination is private staging storage. Only expose it after
    /// this function returns a fully restored, independently owned Thread.
    pub fn forkInto(self: *Journal, t: *core.Thread, dest: *Journal, options: core.Options) !core.Thread {
        return self.forkNamed(t, dest, options, null);
    }

    /// The CLI stages a new directory under a temporary name. Publish paths
    /// using the final root, never the staging directory's temporary name.
    pub fn forkNamed(self: *Journal, t: *core.Thread, dest: *Journal, options: core.Options, final_root: ?[]const u8) !core.Thread {
        try self.checkIdle(t);
        if (t.turn == 0 or (t.history.items.len == 0 and t.context_state.summary.len == 0)) return error.EmptyThread;
        if (t.compacting) return error.Busy;
        if (dest.store_data.thread == t.id or dest.revision() != 0 or dest.blocked or dest.needs_restore) return error.InvalidDestination;
        // restoreWindow already loaded exactly the required messages. Never
        // hydrate covered rows or resolve their attachments while forking.
        try self.checkWriter();
        var scratch = std.heap.ArenaAllocator.init(t.gpa);
        defer scratch.deinit();
        const a = scratch.allocator();
        const raw = if (self.disk) |d| d.head.state.checkpoint else (try self.store_data.load(.{
            .thread = t.id,
            .revision = self.revision(),
            .operation = t.ticket().operation,
        })).checkpoint;
        const committed = (try Saved.decode(a, raw)).state;
        const selection = committed.context_state;
        if (committed.phase != .idle or committed.history_count != t.history.items.len or
            committed.turn != t.turn or !std.meta.eql(committed.history_ids, t.history_ids) or
            selection.through_seq != t.context_state.through_seq or
            !std.mem.eql(usize, selection.pins, t.context_state.pins) or
            !std.mem.eql(u8, selection.summary, t.context_state.summary)) return error.UncommittedWindow;
        const cut = selection.through_seq;
        const pins = selection.pins;
        if (cut > t.history.items.len or cut < t.history_ids.count() or pins.len > 2) return error.InvalidWindow;
        if (cut > 0 and selection.summary.len == 0) return error.InvalidWindow;
        for (pins, 0..) |pin, i| {
            if (pin == 0 or pin > cut or t.history.items[pin - 1] != .user or
                (i != 0 and pins[i - 1] >= pin)) return error.InvalidWindow;
        }
        const suffix = t.history.items[cut..];
        try self.checkCut(t);
        const messages = try a.alloc(core.Message, pins.len + suffix.len);
        for (pins, 0..) |pin, i| messages[i] = t.history.items[pin - 1];
        @memcpy(messages[pins.len..], suffix);
        var remapped_pins = [_]usize{ 1, 2 };
        var log_index: usize = 0;
        var staged = core.Thread.initWithOptions(t.gpa, dest.store_data.thread, options);
        // History and summary are borrowed during the copy only. Each image
        // is interned in the destination blob store by prepare().
        defer staged.inherited.deinit(t.gpa);
        staged.history_ids = .{
            .boundary = t.history_ids.upper(cut),
            .first = if (pins.len >= 1) t.history_ids.id(pins[0]) else 0,
            .second = if (pins.len == 2) t.history_ids.id(pins[1]) else 0,
        };
        try staged.history_ids.validate(messages.len);
        staged.context_state = .{ .through_seq = pins.len, .pins = remapped_pins[0..pins.len], .summary = selection.summary };
        staged.config_revision = t.config_revision;
        staged.operation = t.operation;
        staged.turn = t.turn;
        staged.now_ms = t.now_ms;
        var receipt: usize = 0;
        var turn: ?core.TurnId = null;
        var image_bytes: usize = 0;
        var open_call: ?core.OperationId = null;
        for (messages, 1..) |message, seq| {
            if (open_call) |expected| {
                if (message != .result or message.result.id != expected) return error.InvalidWindow;
                open_call = null;
            } else if (message == .call) {
                open_call = message.call.id;
            } else if (message == .result) return error.InvalidWindow;
            const original = if (seq <= pins.len) pins[seq - 1] else cut + seq - pins.len;
            while (log_index < self.outputs.items.len and self.outputs.items[log_index].message < original) log_index += 1;
            while (log_index < self.outputs.items.len and self.outputs.items[log_index].message == original) : (log_index += 1) {
                var entry = self.outputs.items[log_index];
                if (entry.expired_seq != 0) continue;
                if (message != .result) return error.Corrupt;
                const src = if (self.disk) |*d| d else return error.NativeStoreRequired;
                const dst = if (dest.disk) |*d| d else return error.NativeStoreRequired;
                try src.checkWriter();
                try entry.copy(src, dst);
                const old = try logs.path(a, try src.dir.realPathFileAlloc(src.io, ".", a), entry);
                const replacement = try logs.path(a, final_root orelse try dst.dir.realPathFileAlloc(dst.io, ".", a), entry);
                const result = &messages[seq - 1].result.value;
                if (result.output_path) |path| {
                    if (std.mem.eql(u8, old, path)) result.output_path = replacement;
                }
                if (std.mem.indexOf(u8, result.text, old) != null) {
                    result.text = try std.mem.replaceOwned(u8, a, result.text, old, replacement);
                }
                entry.message = seq;
                entry.record = 0;
                try dest.outputs.append(t.gpa, entry);
            }
            if (seq == pins.len + 1 and message != .user and !t.inherited.contains(original)) {
                // A complete tool batch may end the summary partway through a
                // turn. The suffix then starts after its input. Find that input
                // in the receipt index without reading any covered message.
                for (t.receipts.items[0..t.consumed], 0..) |r, i| {
                    if (r.position > cut) break;
                    if (r.position == 0) continue;
                    turn = r.turn;
                    receipt = i + 1;
                }
                if (receipt == 0) return error.MissingReceipt;
            }
            if (message == .user) turn = try t.inputTurn(original, message.user.id, &receipt);
            const origin = t.inherited.get(original) orelse core.Source{ .thread = t.id, .turn = turn orelse return error.MissingReceipt };
            try staged.inherited.put(t.gpa, seq, origin);
            if (message == .result) if (message.result.value.image) |img| {
                image_bytes += img.data.len;
            };
            const last = seq == messages.len;
            if (last and open_call != null) return error.InvalidWindow;
            if (!last and seq - dest.history_count < 256 and image_bytes < 4 * 1024 * 1024) continue;
            staged.history.items = messages[0..seq];
            dest.count = 0;
            dest.blocked = true;
            _ = try dest.publish(&staged, .none);
            image_bytes = 0;
        }
        if (messages.len == 0) {
            dest.blocked = true;
            _ = try dest.publish(&staged, .none);
        }
        return dest.restoreWindow(t.gpa, options);
    }

    // Check new cuts before publishing. A restored window can have placeholders
    // before its committed boundary, which must never trigger a history read.
    fn checkCut(self: *const Journal, t: *const core.Thread) !void {
        const cut = t.context_state.through_seq;
        const items = t.history.items;
        if (cut < self.deferred_through or cut > items.len) return error.InvalidWindow;
        if (cut == items.len) return;
        if (items[cut] == .result) return error.InvalidWindow;
        if (cut == self.deferred_through or items[cut] != .call) return;
        switch (items[cut - 1]) {
            .reply, .assistant, .call => return error.InvalidWindow,
            .result => |r| if (!r.batch_end) return error.InvalidWindow,
            .user => {},
        }
    }

    pub fn saveIdle(self: *Journal, t: *core.Thread) !void {
        try self.checkIdle(t);
        try self.checkCut(t);
        self.count = 0;
        self.blocked = true;
        _ = try self.publish(t, .none);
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
        try self.checkCut(t);
        self.withheld[0] = effect;
        self.count = 1;
        self.blocked = true;
        return self.publish(t, fault);
    }

    pub fn publish(self: *Journal, t: *core.Thread, fault: store.Fault) ![]const core.Effect {
        if (self.exchange.phase != .idle) return error.PendingCommit;
        return self.publishLocal(t, fault);
    }

    fn publishLocal(self: *Journal, t: *core.Thread, fault: store.Fault) ![]const core.Effect {
        if (!self.blocked) return error.NoPendingCommit;
        if (self.needs_restore) return error.RestoreRequired;
        if (t.journal_generation != self.generation) return error.StaleWriter;
        if (t.id != self.store_data.thread) return error.WrongThread;
        // No callback may observe a dispatchable candidate after a failed
        // publication, even via the direct Thread API.
        errdefer t.storage_blocked = true;
        if (self.pending == null) self.pending = try self.prepare(t);
        const change = self.pending.?;
        if (self.disk) |*d| {
            try d.commit(change, &self.attachments, fault);
            self.attachments.deinit(t.gpa);
        } else {
            const published = self.store_data.uncertain and try self.store_data.reconcile(change) == .published;
            if (!published) _ = try self.store_data.commitWithFault(t.gpa, change, fault);
        }
        if (self.history_count < t.history.items.len) self.reports.clearRetainingCapacity();
        self.saved_config = t.config_revision;
        self.saved_cut = t.context_state.through_seq;
        self.saved_summary = summaryDigest(t);
        self.history_count = t.history.items.len;
        self.receipt_count = t.receipts.items.len;
        self.consumed = t.consumed;
        if (self.expiring != null) {
            hideExpired(t, self.outputs.items);
            self.expiring = null;
        }
        const n = self.count;
        self.clear(t.gpa);
        self.blocked = false;
        t.storage_blocked = false;
        t.committed_status = null;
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
        var drops: std.ArrayList(logs.Entry) = .empty;
        defer drops.deinit(gpa);
        if (self.revision() != 0) {
            const state = (try Saved.decode(arena, disk.head.state.checkpoint)).state;
            for (state.outputs) |entry| if (entry.expired_seq != 0) try drops.append(gpa, entry);
            std.mem.sort(logs.Entry, drops.items, {}, logs.before);
            if (state.actual_image) |r| try live.put(gpa, r.digest, {});
            for (state.slot_images) |maybe| if (maybe) |r| try live.put(gpa, r.digest, {});
            if (state.script) |s| for (s.refs) |r| try live.put(gpa, r.digest, {});
        }
        var seq: u64 = 0;
        var drop: usize = 0;
        for (0..disk.head.state.segments.len) |i| {
            const data = try disk.page(gpa, self.revision(), i + 1);
            defer gpa.free(data);
            var lines = std.mem.tokenizeScalar(u8, data, '\n');
            while (lines.next()) |line| {
                _ = scratch.reset(.retain_capacity);
                seq += 1;
                if (drop < drops.items.len and drops.items[drop].expired_seq == seq) {
                    if (!std.mem.eql(u8, line, try logs.tombstone(arena, drops.items[drop]))) return error.Corrupt;
                    drop += 1;
                    continue;
                }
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
        if (drop != drops.items.len) return error.Corrupt;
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
                if (action == .read and @import("history.zig").internal(action.read.path)) return true;
            }
        }
        if (t.script != null) return true;
        if (t.phase != .model_request and t.phase != .idle) for (t.actions) |action| {
            if (action == .execute or (action == .read and @import("history.zig").internal(action.read.path))) return true;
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
        if (row.marker != null) return error.Corrupt;
        if ((row.receipt == null) == (row.message == null) or row.v != 1) return error.Corrupt;
        return row;
    }

    /// Read one accepted input without hydrating the compacted prefix.
    pub fn receiptAt(self: *Journal, t: *core.Thread, i: usize) !core.Receipt {
        if (self.blocked) return error.PendingCommit;
        if (self.needs_restore or t.journal_generation != self.generation or t.id != self.store_data.thread) return error.StaleWriter;
        if (i >= self.index.items.len or i >= t.receipts.items.len) return error.NotFound;
        if (self.deferred_through != 0 and t.receipts.items[i].input.text.len == 0)
            try self.loadReceipt(t, i, self.index.items[i]);
        return t.receipts.items[i];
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
        if (r.input.pipe_offset) |offset| {
            if (offset >= r.input.text.len or r.input.text[offset] != '\n') return error.Corrupt;
        }
        if (r.input.id != key.id or r.turn != key.turn or !std.mem.eql(u8, &key.digest, &try blobs.digest(r.input.text))) return error.Corrupt;
        if (t.receipts.items[i].input.text.len != 0) return;
        const text = try t.gpa.dupe(u8, r.input.text);
        t.gpa.free(t.receipts.items[i].input.text);
        t.receipts.items[i].input.text = text;
        t.receipts.items[i].input.pipe_offset = r.input.pipe_offset;
    }

    /// Keep global message positions even for a compacted prefix. No skipped
    /// row is submitted to a model or appended back into the immutable log.
    fn loadRows(self: *Journal, t: *core.Thread, keys: []const ReceiptKey, markers: []const u64, through: usize, hydrate_only: bool, outputs: []const logs.Entry) !void {
        const rev = self.revision();
        const gpa = t.gpa;
        const arena = t.batches.items[0].allocator();
        var drops: std.ArrayList(logs.Entry) = .empty;
        defer drops.deinit(gpa);
        for (outputs) |entry| if (entry.expired_seq != 0) try drops.append(gpa, entry);
        std.mem.sort(logs.Entry, drops.items, {}, logs.before);
        var marker: usize = 0;
        var drop: usize = 0;
        var output_index: usize = 0;
        var seq: u64 = 0;
        var receipt: usize = 0;
        var message: usize = 0;
        const pages = if (self.disk) |d| d.head.state.segments.len else self.store_data.entries.items.len;
        for (0..pages) |page_index| {
            if (self.disk) |d| {
                const end = d.head.state.segments[page_index].seq;
                var next = receipt;
                while (next < keys.len and keys[next].seq <= end) next += 1;
                var skipped = drop;
                while (skipped < drops.items.len and drops.items[skipped].expired_seq <= end) skipped += 1;
                var marked = marker;
                while (marked < markers.len and markers[marked] <= end) marked += 1;
                if (end < next + skipped + marked) return error.Corrupt;
                const last = std.math.cast(usize, end - next - skipped - marked) orelse return error.Corrupt;
                if (last > t.history.items.len) return error.Corrupt;
                const pinned = for (t.context_state.pins) |pin| {
                    if (pin > message and pin <= last) break true;
                } else false;
                if (!hydrate_only and last <= through and !pinned and next <= t.consumed) {
                    seq = end;
                    marker = marked;
                    drop = skipped;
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
                if (marker < markers.len and markers[marker] == seq) {
                    var scratch = std.heap.ArenaAllocator.init(gpa);
                    defer scratch.deinit();
                    const row = try std.json.parseFromSliceLeaky(Record, scratch.allocator(), line, .{});
                    const data = row.marker orelse return error.Corrupt;
                    if (row.v != 1 or row.receipt != null or row.message != null or row.image != null or row.overflow != null or
                        !std.mem.eql(u8, row.type, @tagName(data)) or !std.mem.eql(u8, row.id, row.seq) or
                        (std.fmt.parseInt(u64, row.seq, 10) catch return error.Corrupt) != seq) return error.Corrupt;
                    marker += 1;
                    continue;
                }
                if (drop < drops.items.len and drops.items[drop].expired_seq == seq) {
                    const expected = try logs.tombstone(gpa, drops.items[drop]);
                    defer gpa.free(expected);
                    if (!std.mem.eql(u8, line, expected)) return error.Corrupt;
                    drop += 1;
                    continue;
                }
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
                while (output_index < outputs.len and outputs[output_index].message < message) output_index += 1;
                for (row.outputs) |ref| {
                    if (saved != .result or output_index == outputs.len or ref.record != seq or ref.message != message) return error.Corrupt;
                    var expected = outputs[output_index];
                    expected.expired_seq = 0;
                    if (!std.meta.eql(ref, expected)) return error.Corrupt;
                    output_index += 1;
                }
                if (output_index < outputs.len and outputs[output_index].message == message) return error.Corrupt;
                if (row.source) |source| {
                    if (source.thread == t.id or @backingInt(source.turn) == 0 or @backingInt(source.turn) > t.turn) return error.Corrupt;
                    try t.inherited.put(gpa, message, source);
                }
                if (saved == .result) {
                    if (row.image) |ref| {
                        if (saved.result.value.image == null) return error.Corrupt;
                        const data = try self.copyBlob(gpa, ref);
                        defer gpa.free(data);
                        saved.result.value.image.?.data = data;
                        saved.result.value = try t.copyStoredResult(saved.result.value);
                    } else saved.result.value = try t.copyStoredResult(saved.result.value);
                }
                dest.* = saved;
            }
        }
        if (message != t.history.items.len or receipt != keys.len or drop != drops.items.len or marker != markers.len) return error.Corrupt;
        for (keys) |key| {
            if (key.position == 0) continue;
            if (!hydrate_only and key.position <= through and std.mem.findScalar(usize, t.context_state.pins, key.position) == null) continue;
            const saved = t.history.items[key.position - 1];
            if (saved != .user or saved.user.id != key.id or t.inherited.contains(key.position)) return error.Corrupt;
        }
        hideExpired(t, outputs);
    }

    /// Materialize the entire prefix before direct host history access.
    pub fn hydrate(self: *Journal, t: *core.Thread) !void {
        if (self.blocked) return error.PendingCommit;
        if (self.needs_restore or t.journal_generation != self.generation or t.id != self.store_data.thread) return error.StaleWriter;
        if (self.deferred_through == 0) return;
        try self.loadRows(t, self.index.items, self.markers.items, self.deferred_through, true, self.outputs.items);
        self.deferred_through = 0;
    }

    fn readSaved(self: *const Journal, arena: Allocator) !Saved {
        if (self.blocked) return error.PendingCommit;
        const rev = self.revision();
        if (rev == 0) return error.NotFound;
        const checkpoint = if (self.disk) |d| d.head.state.checkpoint else (try self.store_data.load(.{ .thread = self.store_data.thread, .revision = rev, .operation = @fromBackingInt(0) })).checkpoint;
        return Saved.decode(arena, checkpoint);
    }

    pub const RestoreRequirements = struct {
        phase: core.Phase,
        options: core.Options,
        next_binding: ?core.ModelBinding,
    };

    /// Inspect the saved binding catalog without taking over a writer or
    /// dispatching work. Compare against trusted registrations before restore.
    /// All decoded names and schemas belong to the caller's arena.
    pub fn restoreRequirements(self: *const Journal, arena: Allocator) !RestoreRequirements {
        const state = (try self.readSaved(arena)).state;
        return .{ .phase = state.phase, .options = state.options, .next_binding = state.next_binding };
    }

    pub fn restoreWindow(self: *Journal, gpa: Allocator, options: core.Options) !core.Thread {
        return self.restoreImpl(gpa, options, true);
    }

    /// Restore into a new instance without replaying external actions.
    pub fn restore(self: *Journal, gpa: Allocator, options: core.Options) !core.Thread {
        return self.restoreImpl(gpa, options, false);
    }

    fn restoreImpl(self: *Journal, gpa: Allocator, options: core.Options, windowed: bool) !core.Thread {
        const id = self.store_data.thread;
        var t = core.Thread.initWithOptions(gpa, id, options);
        errdefer t.deinit();
        try t.batches.append(gpa, std.heap.ArenaAllocator.init(gpa));
        const arena = t.batches.items[0].allocator();
        const saved = try self.readSaved(arena);
        const state = saved.state;
        try state.history_ids.validate(state.history_count);
        if (state.history_ids.count() > state.context_state.through_seq) return error.Corrupt;
        t.history_ids = state.history_ids;
        t.config_revision = saved.config_revision;
        if (state.phase == .idle and state.next_binding != null) return error.Corrupt;
        t.next_binding = state.next_binding;
        t.retry = saved.retry;
        try self.reports.ensureTotalCapacity(gpa, saved.reports.len);
        for (saved.reports) |entry| if (entry.ticket.thread != id) return error.Corrupt;
        // Only an idle Thread may start a new turn with a changed model or tool policy.
        var original = state.options;
        if (state.phase == .idle) {
            original.provider_identity = options.provider_identity;
            original.image_input = options.image_input;
            original.tools = options.tools;
        }
        if (!std.mem.eql(u8, try cbor.encode(arena, original), try cbor.encode(arena, options))) return error.BindingMismatch;
        if ((state.phase == .parallel) != (state.parallel.len != 0) or
            (state.phase == .after and state.actual == null) or
            (state.actual_image != null and state.actual == null)) return error.Corrupt;
        if (state.script) |script| {
            if ((script.pending == null and state.phase != .parallel and state.phase != .timer) or script.entries.len > js.max_calls or script.images.len > 2) return error.Corrupt;
            if (script.cursor >= js.max_jobs or script.cursor % js.slice_jobs != 0) return error.Corrupt;
            if (state.phase == .timer and (script.cursor == 0 or script.pending != null)) return error.Corrupt;
            if (!std.mem.eql(u8, script.input.engine_version, js.contract)) return error.ReplayConflict;
        } else if (state.phase == .timer) return error.Corrupt;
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
        if (state.origins.len != 0 and state.origins.len != state.actions.len) return error.Corrupt;
        t.origins = state.origins;
        t.next = state.next;
        if (state.script) |s| {
            if (s.images.len != s.refs.len or s.parent.thread != id) return error.Corrupt;
            for (s.images, s.refs) |*image, ref| image.data = try self.copyBlob(arena, ref);
            const restored = try arena.create(Script);
            restored.* = .{ .parent = s.parent, .input = s.input, .cursor = s.cursor, .pending = s.pending, .images = s.images };
            try restored.entries.appendSlice(arena, s.entries);
            for (s.entries) |entry| restored.bytes += entry.settlement.len;
            t.script = restored;
            if (t.phase != .timer) try restored.verifyResume(gpa, t.parallel);
        }
        if (state.receipt_count != state.receipts.len or t.consumed > state.receipts.len or t.next > t.actions.len or state.history_count > 262143 or t.context_state.through_seq > state.history_count) return error.Corrupt;
        for (t.context_state.pins) |pin| if (pin == 0 or pin > state.history_count) return error.Corrupt;
        if (state.outputs.len > 32768 or (self.disk == null and state.outputs.len != 0)) return error.Corrupt;
        const removed = if (self.disk) |d| try logs.validate(gpa, state.outputs, state.history_count, d.head.state.cursor.seq, state.phase == .idle) else 0;
        if (state.markers.len > 262143) return error.Corrupt;
        const last_seq = state.history_count + state.receipt_count + removed + state.markers.len;
        var last_marker: u64 = 0;
        for (state.markers) |position| {
            if (position <= last_marker or position > last_seq) return error.Corrupt;
            last_marker = position;
        }
        try self.markers.ensureTotalCapacity(gpa, state.markers.len);
        try self.outputs.ensureTotalCapacity(gpa, state.outputs.len);
        try t.receipts.ensureTotalCapacity(gpa, state.receipts.len);
        if (t.phase == .idle and t.consumed != state.receipts.len) return error.Corrupt;
        try t.queued_ids.ensureTotalCapacity(gpa, state.receipts.len - t.consumed);
        var prev: u64 = 0;
        var prior_position: usize = 0;
        for (state.receipts, 0..) |key, i| {
            if (i >= t.consumed) {
                if (key.position != 0 or @backingInt(key.turn) != t.turn) return error.Corrupt;
                t.queued_ids.appendAssumeCapacity(key.id);
            } else if (key.position != 0) {
                if (key.position <= prior_position or key.position > state.history_count) return error.Corrupt;
                prior_position = key.position;
            }
            if (key.seq <= prev or key.seq > last_seq) return error.Corrupt;
            prev = key.seq;
            t.receipts.appendAssumeCapacity(.{ .input = .{ .id = key.id, .text = "" }, .turn = key.turn, .position = key.position });
        }
        try t.history.resize(gpa, state.history_count);
        @memset(t.history.items, .{ .assistant = "" });
        const through = if (windowed and self.disk != null) t.context_state.through_seq else 0;
        try self.loadRows(&t, state.receipts, state.markers, through, false, state.outputs);
        try self.index.ensureTotalCapacity(gpa, state.receipts.len);
        if (t.phase == .timer or t.phase == .parallel or t.phase == .after or t.phase == .hook or t.phase == .uncertain or t.phase == .resolving_mutation) {
            if (t.next == 0 and t.phase != .parallel) return error.Corrupt;
            if (t.phase != .parallel and (t.history.items.len == 0 or t.history.getLast() != .call)) return error.Corrupt;
            // Cancellation and serial dispatch use infallible appends after admission.
            try t.history.ensureUnusedCapacity(gpa, 1 + 2 * t.actions.len + t.receipts.items.len - t.consumed);
        }
        self.generation = if (self.disk) |*d| try d.nextGeneration() else try std.math.add(u64, self.generation, 1);
        self.consumed = t.consumed;
        self.saved_config = t.config_revision;
        self.saved_cut = t.context_state.through_seq;
        self.saved_summary = summaryDigest(&t);
        self.history_count = t.history.items.len;
        self.receipt_count = t.receipts.items.len;
        self.outputs.clearRetainingCapacity();
        self.outputs.appendSliceAssumeCapacity(state.outputs);
        self.markers.clearRetainingCapacity();
        self.markers.appendSliceAssumeCapacity(state.markers);
        self.index.clearRetainingCapacity();
        self.index.appendSliceAssumeCapacity(state.receipts);
        self.reports.clearRetainingCapacity();
        self.reports.appendSliceAssumeCapacity(saved.reports);
        self.evidence = state.evidence;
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

test "restore a script hook without reissuing its completed read" {
    const gpa = testing.allocator;
    const opts: core.Options = .{ .before_tool_call = .all };
    var t = core.Thread.initWithOptions(gpa, @fromBackingInt(1), opts);
    defer t.deinit();
    var j = Journal.init(t.id);
    defer j.deinit(gpa);
    const ticket = (try j.step(&t, start, .none))[1].request_model.ticket;
    const call = @import("model.zig").Call{ .name = "execute", .arguments =
        \\{"code":"const r=await tools.read({path:'a'});await tools.write({path:'b',content:r.structuredContent.text,version:0});return r.structuredContent.text"}
    };
    const parent = (try j.step(&t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .calls = &.{call} } } } }, .none))[0].run_hook;
    const read = (try j.step(&t, .{ .now_ms = 3, .data = .{ .hook_resolved = .{ .ticket = parent.ticket, .outcome = .proceed } } }, .none))[0].run_hook;
    _ = try j.step(&t, .{ .now_ms = 4, .data = .{ .hook_resolved = .{ .ticket = read.ticket, .outcome = .proceed } } }, .none);
    const pending = (try j.step(&t, .{ .now_ms = 5, .data = .{ .tool_result = .{ .ticket = read.ticket, .value = .{ .text = "old", .outcome = .ok } } } }, .none))[0].run_hook;
    try testing.expectError(error.BindingMismatch, j.restore(gpa, .{}));
    var restored = try j.restore(gpa, opts);
    defer restored.deinit();
    try testing.expectEqual(.waiting, restored.status());
    const dispatched = (try j.step(&restored, .{ .now_ms = 6, .data = .{ .hook_resolved = .{ .ticket = pending.ticket, .outcome = .proceed } } }, .none))[0].invoke_tool;
    try testing.expectEqualStrings("old", dispatched.action.write.content);
    const result = (try j.step(&restored, .{ .now_ms = 7, .data = .{ .tool_result = .{ .ticket = dispatched.ticket, .value = .{ .outcome = .ok } } } }, .none))[0].request_model;
    try testing.expectEqual(3, result.messages.len);
    try testing.expectEqualStrings("\"old\"", result.messages[2].result.value.text);
    var again = try j.restore(gpa, opts);
    defer again.deinit();
    try testing.expectEqual(1, (try j.step(&again, start, .none)).len);
    try testing.expectEqualStrings("\"old\"", again.history.items[2].result.value.text);
}

test "restore after execution runs only the result hook" {
    const gpa = testing.allocator;
    const opts: core.Options = .{ .after_tool_call = .all };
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
    const retry: core.Event = .{ .now_ms = 5, .data = .{ .input = .{ .id = @fromBackingInt(2), .text = "question" } } };
    const rev = j.revision();
    const before = partial.ticket();
    const history = j.disk.?.history;
    try history.rename("000001.jsonl", history, "offline", testing.io);
    try testing.expectError(error.Corrupt, j.step(&partial, retry, .none));
    try testing.expectEqual(rev, j.revision());
    try testing.expectEqual(before, partial.ticket());
    try testing.expectEqual(3, partial.receipts.items.len);
    try history.rename("offline", history, "000001.jsonl", testing.io);
    const duplicate = (try j.step(&partial, retry, .none))[0].accepted;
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
        const checkpoint = try cbor.encode(gpa, Saved{ .retry = .{}, .reports = &.{}, .state = .{
            .markers = &.{},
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
        } });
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

test "fork copies completed history and image dependencies without parent receipts" {
    const gpa = testing.allocator;
    var child = Journal.init(@fromBackingInt(202));
    defer child.deinit(gpa);
    const bytes = @embedFile("codec/fixtures/red.png");
    {
        var original = Journal.init(@fromBackingInt(101));
        defer original.deinit(gpa);
        var parent = core.Thread.initWithOptions(gpa, @fromBackingInt(101), .{ .seed = 123 });
        defer parent.deinit();
        try testing.expectError(error.EmptyThread, original.forkInto(&parent, &child, .{}));
        const ticket = (try original.step(&parent, start, .none))[1].request_model.ticket;
        try testing.expectError(error.WrongThread, original.forkInto(&parent, &child, .{}));
        const call = @import("model.zig").Call{ .name = "read", .arguments = "{\"path\":\"p\"}" };
        const invoke = (try original.step(&parent, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .calls = &.{call} } } } }, .none))[0].invoke_tool;
        const request = (try original.step(&parent, .{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = invoke.ticket, .value = .{ .outcome = .ok, .image = (try Image.inspect(bytes)).? } } } }, .none))[0].request_model;
        _ = try original.step(&parent, .{ .now_ms = 4, .data = .{ .response = .{ .ticket = request.ticket, .value = .{ .text = "done" } } } }, .none);
        var branch = try original.forkInto(&parent, &child, .{});
        defer branch.deinit();
        try testing.expectEqual(1, branch.options.seed);
        try testing.expectEqual(0, branch.receipts.items.len);
        try testing.expectEqual(parent.id, branch.inherited.get(3).?.thread);
        try testing.expectEqual(4, parent.history.items.len);
    }
    var text_only = try child.restore(gpa, .{ .image_input = false });
    defer text_only.deinit();
    const stored = try @import("history.zig").attachment(text_only.history.items, "blob://c3");
    try testing.expectEqualSlices(u8, bytes, stored.data);
    var restored = try child.restore(gpa, .{});
    defer restored.deinit();
    try testing.expectEqualSlices(u8, bytes, restored.history.items[2].result.value.image.?.data);
    const new = try child.step(&restored, .{ .now_ms = 5, .data = .{ .input = .{ .id = @fromBackingInt(1), .text = "different" } } }, .none);
    try testing.expectEqual(2, new.len);
    try testing.expectEqual(5, new[1].request_model.messages.len);
    try testing.expectEqual(restored.id, new[1].request_model.ticket.thread);
    try testing.expectEqual(1, restored.receipts.items.len);
    var cursor: usize = 0;
    try testing.expectEqual(1, @backingInt(try restored.inputTurn(1, @fromBackingInt(1), &cursor)));
    try testing.expectEqual(2, @backingInt(try restored.inputTurn(5, @fromBackingInt(1), &cursor)));
}

test "backoff survives lost acknowledgement and stale packets cannot dispatch" {
    const gpa = testing.allocator;
    var journal = Journal.init(@fromBackingInt(720));
    defer journal.deinit(gpa);
    var t = core.Thread.init(gpa, @fromBackingInt(720));
    defer t.deinit();
    const first = (try journal.step(&t, start, .none))[1].request_model;
    try journal.bindRequest(&t, first.ticket, "original");
    const failure: core.Event = .{ .now_ms = 20, .data = .{ .model_failed = .{ .ticket = first.ticket, .reason = .rate_limit, .retry_after_ms = 900, .usage = .{ .input = 27 } } } };
    try testing.expectError(error.OutcomeUnknown, journal.step(&t, failure, .lost_ack));
    const wait = (try journal.publish(&t, .none))[0].wait_model;
    try testing.expectEqual(920, wait.due_ms);
    try testing.expectEqual(first.ticket.operation, wait.ticket.operation);
    try testing.expectEqual(2, wait.ticket.attempt);
    var again = try journal.restore(gpa, .{});
    defer again.deinit();
    const pending = try journal.step(&again, .{ .now_ms = 200, .data = .resume_pending }, .none);
    try testing.expectEqual(wait, pending[0].wait_model);
    const early = try journal.step(&again, .{ .now_ms = 919, .data = .{ .retry_due = wait.ticket } }, .none);
    try testing.expectEqual(0, early.len);
    const stale: core.Event = .{ .now_ms = 920, .data = .{ .response = .{ .ticket = first.ticket, .value = .{ .text = "stale", .usage = .{ .input = 99 } } } } };
    try testing.expectEqual(0, (try journal.step(&again, stale, .none)).len);
    _ = try journal.step(&again, .{ .now_ms = 920, .data = .{ .input = .{ .id = @fromBackingInt(2), .text = "new instruction" } } }, .none);
    const ready = (try journal.step(&again, .{ .now_ms = 920, .data = .{ .retry_due = wait.ticket } }, .none))[0].request_model;
    try testing.expectEqual(1, ready.messages.len);
    try testing.expectError(error.RequestChanged, journal.bindRequest(&again, ready.ticket, "new"));
    try journal.bindRequest(&again, ready.ticket, "original");
    try testing.expectEqual(0, (try journal.step(&again, stale, .none)).len);
    try testing.expectEqual(1, journal.reports.items.len);
    try testing.expectEqual(27, journal.reports.items[0].usage.input.?);
    const next = (try journal.step(&again, .{ .now_ms = 930, .data = .{ .response = .{ .ticket = ready.ticket, .value = .{ .text = "done", .usage = .{ .input = 42 } } } } }, .none))[0].request_model;
    try testing.expectEqual(3, next.messages.len);
    try testing.expectEqualStrings("new instruction", next.messages[2].user.text);
    try testing.expectEqual(0, journal.reports.items.len);
    try testing.expect(again.retry.fingerprint == null);
    try testing.expectEqual(1, again.retry.count);
    const exhausted = try journal.step(&again, .{ .now_ms = 999, .data = .{ .model_failed = .{ .ticket = next.ticket, .reason = .rate_limit, .retry_after_ms = 9500 } } }, .none);
    try testing.expectEqual(.failed, exhausted[0].finished.outcome);
}

test "a configuration commit survives a lost acknowledgement and leaves the Turn idle" {
    const gpa = testing.allocator;
    var thread = core.Thread.init(gpa, @fromBackingInt(7));
    defer thread.deinit();
    var journal = Journal.init(thread.id);
    defer journal.deinit(gpa);
    const patch: core.Configuration = .{
        .tools = .{ .edit = false },
        .binding = .{ .provider_identity = @splat(42), .image_input = false },
    };
    try testing.expectError(error.OutcomeUnknown, journal.step(&thread, .{ .now_ms = 1, .data = .{ .configure = patch } }, .lost_ack));
    try testing.expectEqual(0, (try journal.publish(&thread, .none)).len);
    try testing.expectEqual(0, thread.turn);
    try testing.expectEqual(1, thread.config_revision);
    try testing.expect(!thread.options.image_input and !thread.options.tools.edit);
    var restored = try journal.restoreWindow(gpa, thread.options);
    defer restored.deinit();
    try testing.expectEqual(1, restored.config_revision);
    try testing.expectEqual(.idle, restored.status());

    const ticket = (try journal.step(&restored, start, .none))[1].request_model.ticket;
    const revision = journal.revision();
    try testing.expectEqual(0, (try journal.step(&restored, .{ .now_ms = 2, .data = .{ .configure = patch } }, .none)).len);
    try testing.expectEqual(revision + 1, journal.revision());
    try testing.expectEqual(2, restored.config_revision);
    try testing.expectEqual(ticket, restored.ticket());
    _ = try journal.step(&restored, .{ .now_ms = 3, .data = .{ .tools_changed = .{ .read = false } } }, .none);
    try testing.expectEqual(3, restored.config_revision);
    try testing.expect(!restored.options.tools.read);
    try testing.expectEqual(ticket, restored.ticket());

    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const state = (try journal.store_data.load(.{ .thread = thread.id, .revision = journal.revision(), .operation = ticket.operation })).checkpoint;
    var current = try Saved.decode(arena.allocator(), state);
    current.version = 255;
    const invalid = try cbor.encode(arena.allocator(), current);
    try testing.expectError(error.UnsupportedVersion, Saved.decode(arena.allocator(), invalid));
}

test "an idle snapshot cannot split a model response or a parallel tool batch" {
    const gpa = testing.allocator;
    const tid: core.ThreadId = @fromBackingInt(204);
    var j = Journal.init(tid);
    defer j.deinit(gpa);
    var t = core.Thread.init(gpa, tid);
    defer t.deinit();
    const ticket = (try j.step(&t, start, .none))[1].request_model.ticket;
    const call = @import("model.zig").Call{ .name = "read", .arguments = "{\"path\":\"p\"}" };
    const batch = try j.step(&t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .text = "checking", .calls = &.{ call, call } } } } }, .none);
    const first = batch[0].invoke_tool.ticket;
    const second = batch[1].invoke_tool.ticket;
    _ = try j.step(&t, .{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = second, .value = .{ .outcome = .ok } } } }, .none);
    const next = (try j.step(&t, .{ .now_ms = 4, .data = .{ .tool_result = .{ .ticket = first, .value = .{ .outcome = .ok } } } }, .none))[0].request_model.ticket;
    _ = try j.step(&t, .{ .now_ms = 5, .data = .{ .response = .{ .ticket = next, .value = .{ .text = "done" } } } }, .none);
    const rev = j.revision();
    for (2..6) |cut| {
        t.context_state = .{ .through_seq = cut, .summary = "past" };
        try testing.expectError(error.InvalidWindow, j.saveIdle(&t));
        try testing.expectEqual(rev, j.revision());
    }
    t.context_state.through_seq = 6;
    try j.saveIdle(&t);
    const later = (try j.step(&t, .{ .now_ms = 6, .data = .{ .input = .{ .id = @fromBackingInt(2), .text = "again" } } }, .none))[1].request_model.ticket;
    _ = try j.step(&t, .{ .now_ms = 7, .data = .{ .response = .{ .ticket = later, .value = .{ .text = "next" } } } }, .none);
    var dest = Journal.init(@fromBackingInt(205));
    defer dest.deinit(gpa);
    var child = try j.forkInto(&t, &dest, .{});
    defer child.deinit();
    try testing.expectEqual(3, child.history.items.len);
    try testing.expectEqualStrings("done", child.history.items[0].assistant);
    try testing.expectEqual(ticket.turn, child.inherited.get(1).?.turn);
    try testing.expectEqual(later.turn, child.inherited.get(3).?.turn);
}

test "internal results and their execute parent restore distinct hooks without replaying completed work" {
    const opts: core.Options = .{ .after_tool_call = .all };
    const gpa = testing.allocator;
    var t = core.Thread.initWithOptions(gpa, @fromBackingInt(701), opts);
    defer t.deinit();
    var j = Journal.init(t.id);
    defer j.deinit(gpa);
    const ticket = (try j.step(&t, start, .none))[1].request_model.ticket;
    const calls = [_]@import("model.zig").Call{
        .{ .name = "read", .arguments =
        \\{"path":"history://c1"}
        },
        .{ .name = "execute", .arguments =
        \\{"code":"const hits=await tools.history.search('Run');const item=await tools.read({path:hits.structuredContent.items[0].uri});return item.content[0].text"}
        },
    };
    var effect = (try j.step(&t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .calls = &calls } } } }, .none))[0];
    var parent: core.OperationId = undefined;
    var child: core.Ticket = undefined;
    for ([_][]const u8{ "first", "search", "child", "parent" }, 0..) |display, i| {
        const call = effect.run_after.call;
        switch (i) {
            0 => try testing.expect(call.action == .read and call.parent == null),
            1 => {
                try testing.expectEqualStrings("history.search", call.action.external.name);
                parent = call.parent.?;
            },
            2 => {
                try testing.expectEqual(parent, call.parent.?);
                try testing.expectEqualStrings("Run", effect.run_after.value.text);
                child = call.ticket;
            },
            3 => {
                try testing.expectEqual(parent, call.ticket.operation);
                try testing.expect(call.action == .execute and call.parent == null);
                try testing.expectEqualStrings("\"child\"", effect.run_after.value.text);
                try testing.expect(t.script == null);
            },
            else => unreachable,
        }
        const original = call.ticket;
        var restored = try j.restore(gpa, opts);
        errdefer restored.deinit();
        const resumed = (try j.step(&restored, .{ .now_ms = 3 + i * 2, .data = .resume_pending }, .none))[0].run_after;
        try testing.expectEqualDeep(effect.run_after, resumed);
        if (i == 3) {
            const stale = try j.step(&restored, .{ .now_ms = 9, .data = .{ .transformed = .{ .ticket = child, .text = "stale" } } }, .none);
            try testing.expectEqual(0, stale.len);
        }
        effect = (try j.step(&restored, .{ .now_ms = 4 + i * 2, .data = .{ .transformed = .{ .ticket = original, .text = display } } }, .none))[0];
        t.deinit();
        t = restored;
    }
    const request = effect.request_model;
    try testing.expect(@backingInt(request.ticket.operation) > @backingInt(child.operation));
    try testing.expectEqual(5, request.messages.len);
    try testing.expectEqualStrings("first", request.messages[2].result.value.text);
    try testing.expectEqual(parent, request.messages[4].result.id);
    try testing.expectEqualStrings("parent", request.messages[4].result.value.text);
}

test "a timer checkpoint after a write reconstructs only the remaining jobs" {
    const gpa = testing.allocator;
    var j = Journal.init(@fromBackingInt(732));
    defer j.deinit(gpa);
    var timer: core.Timer = undefined;
    {
        var t = core.Thread.init(gpa, j.store_data.thread);
        defer t.deinit();
        const ticket = (try j.step(&t, start, .none))[1].request_model.ticket;
        const call = @import("model.zig").Call{ .name = "execute", .arguments =
            \\{"code":"await tools.write({path:'a',content:'once',version:0});for(let i=0;i<280;i++) await 1;return 'done'"}
        };
        const issued = (try j.step(&t, .{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .calls = &.{call} } } } }, .none))[0].invoke_tool;
        try testing.expect(issued.action == .write);
        timer = (try j.step(&t, .{ .now_ms = 3, .data = .{ .tool_result = .{ .ticket = issued.ticket, .value = .{ .outcome = .ok } } } }, .none))[0].schedule_timer;
        try testing.expect(t.machine != null);
    }
    var restored = try j.restore(gpa, .{});
    defer restored.deinit();
    try testing.expect(restored.machine == null);
    try testing.expectEqual(timer, (try j.step(&restored, .{ .now_ms = 4, .data = .resume_pending }, .none))[0].schedule_timer);
    const second = (try j.step(&restored, .{ .now_ms = 5, .data = .{ .timer_fired = timer } }, .none))[0].schedule_timer;
    try testing.expectEqual(256, second.jobs);
    try testing.expectEqual(1, restored.script.?.entries.items.len);
    const final = (try j.step(&restored, .{ .now_ms = 6, .data = .{ .timer_fired = second } }, .none))[0].request_model;
    try testing.expectEqualStrings("\"done\"", final.messages[2].result.value.text);
}

test "unprocessed guidance survives a lost terminal acknowledgement and duplicate delivery" {
    const gpa = testing.allocator;
    const tid: core.ThreadId = @fromBackingInt(751);
    const guide: core.Event = .{ .now_ms = 2, .data = .{ .input = .{ .id = @fromBackingInt(99), .text = "unused" } } };
    const other: core.Event = .{ .now_ms = 3, .data = .{ .input = .{ .id = @fromBackingInt(2), .text = "second" } } };
    for ([_]bool{ false, true }) |cancel| {
        var j = Journal.init(tid);
        defer j.deinit(gpa);
        var t = core.Thread.init(gpa, tid);
        defer t.deinit();
        _ = try j.step(&t, start, .none);
        _ = try j.step(&t, guide, .none);
        _ = try j.step(&t, other, .none);
        try testing.expect(!t.isUnprocessed(1));
        var current = try j.restore(gpa, .{});
        defer current.deinit();
        const retry = (try j.step(&current, .{ .now_ms = 4, .data = .resume_pending }, .none))[0].request_model.ticket;
        const end: core.Event = .{ .now_ms = 5, .data = if (cancel) .{ .cancel = retry.turn } else .{ .interrupted = retry } };
        try testing.expectError(error.OutcomeUnknown, j.step(&current, end, .lost_ack));
        try testing.expectError(error.PendingCommit, j.receiptAt(&current, 1));
        const effects = try j.publish(&current, .none);
        const finished = effects[effects.len - 1].finished;
        try testing.expectEqualSlices(core.InputId, &.{ guide.data.input.id, other.data.input.id }, finished.unprocessed);
        try testing.expectError(error.NoPendingCommit, j.publish(&current, .none));
        var restored = try j.restore(gpa, .{});
        defer restored.deinit();
        try testing.expectEqual(1, restored.receipts.items[0].position);
        try testing.expect(restored.isUnprocessed(1) and restored.isUnprocessed(2));
        const duplicate = try j.step(&restored, guide, .none);
        try testing.expectEqual(1, duplicate.len);
        try testing.expectEqual(retry.turn, duplicate[0].accepted.turn);
        const next = (try j.step(&restored, .{ .now_ms = 6, .data = .{ .input = .{ .id = @fromBackingInt(3), .text = "continue" } } }, .none))[1].request_model;
        try testing.expectEqual(2, next.messages.len);
        try testing.expectEqualStrings("continue", next.messages[1].user.text);
        try testing.expectEqual(2, restored.receipts.items[3].position);
        const done = (try j.step(&restored, .{ .now_ms = 7, .data = .{ .response = .{ .ticket = next.ticket, .value = .{ .text = "ok" } } } }, .none))[0].finished;
        try testing.expectEqual(0, done.unprocessed.len);
    }
}

test "window restore reads one unprocessed receipt without pulling it into a fork" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    const tid: core.ThreadId = @fromBackingInt(752);
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    {
        var j = try Journal.open(gpa, testing.io, tmp.dir, tid);
        defer j.deinit(gpa);
        var t = core.Thread.init(gpa, tid);
        defer t.deinit();
        const ticket = (try j.step(&t, start, .none))[1].request_model.ticket;
        _ = try j.step(&t, .{ .now_ms = 2, .data = .{ .input = .{ .id = @fromBackingInt(2), .text = "unused\npipe", .pipe_offset = 6 } } }, .none);
        _ = try j.step(&t, .{ .now_ms = 3, .data = .{ .cancel = ticket.turn } }, .none);
        t.context_state = .{ .through_seq = 1, .summary = "previous", .pins = &.{1} };
        try j.saveIdle(&t);
    }
    var j = try Journal.open(gpa, testing.io, tmp.dir, tid);
    defer j.deinit(gpa);
    var t = try j.restoreWindow(gpa, .{});
    defer t.deinit();
    try testing.expect(t.isUnprocessed(1));
    try testing.expectEqualStrings("", t.receipts.items[1].input.text);
    const unused = try j.receiptAt(&t, 1);
    try testing.expectEqualStrings("unused\npipe", unused.input.text);
    try testing.expectEqual(6, unused.input.pipe_offset.?);
    try testing.expectEqualStrings("", t.receipts.items[0].input.text);
    try testing.expectEqual(1, j.deferred_through);
    var dest = Journal.init(@fromBackingInt(753));
    defer dest.deinit(gpa);
    var child = try j.forkInto(&t, &dest, .{});
    defer child.deinit();
    try testing.expectEqual(0, child.receipts.items.len);
    try testing.expectEqual(1, child.history.items.len);
    try testing.expectEqualStrings("Run", child.history.items[0].user.text);
}

test "terminal publication blocks direct entry until confirmation and releases the next turn once" {
    const gpa = testing.allocator;
    for ([_]store.Fault{ .before_publish, .lost_ack }) |fault| {
        var t = core.Thread.init(gpa, @fromBackingInt(754));
        defer t.deinit();
        var j = Journal.init(t.id);
        defer j.deinit(gpa);
        const ticket = (try j.step(&t, start, .none))[1].request_model.ticket;
        const done: core.Event = .{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .text = "finished" } } } };
        const queued: core.Event = .{ .now_ms = 3, .data = .{ .input = .{ .id = @fromBackingInt(2), .text = "new task" } } };
        try testing.expectError(error.OutcomeUnknown, j.step(&t, done, fault));
        try testing.expectEqual(.waiting, t.status());
        try testing.expectError(error.PendingCommit, t.step(queued));
        try testing.expectError(error.PendingCommit, t.cancel(3, ticket.turn));
        try testing.expectError(error.PendingCommit, t.reissue());
        try testing.expectError(error.PendingCommit, j.step(&t, queued, .none));
        try testing.expectEqual(1, t.turn);
        try testing.expectEqual(1, t.receipts.items.len);
        const published = try j.publish(&t, .none);
        try testing.expectEqual(1, published.len);
        try testing.expectEqual(.ok, published[0].finished.outcome);
        try testing.expectEqual(.idle, t.status());
        try testing.expectError(error.NoPendingCommit, j.publish(&t, .none));
        const next = try j.step(&t, queued, .none);
        try testing.expectEqual(2, next.len);
        try testing.expectEqual(2, @backingInt(next[1].request_model.ticket.turn));
        const original = next[0].accepted;
        const duplicate = try j.step(&t, queued, .none);
        try testing.expectEqual(1, duplicate.len);
        try testing.expectEqual(original, duplicate[0].accepted);
        try testing.expectEqual(.running, t.status());
    }
}

test "an unconfirmed hook is invisible until publication is reconciled" {
    const gpa = testing.allocator;
    var t = core.Thread.initWithOptions(gpa, @fromBackingInt(755), .{ .before_tool_call = .all, .after_tool_call = .all });
    defer t.deinit();
    var j = Journal.init(t.id);
    defer j.deinit(gpa);
    const request = (try j.step(&t, start, .none))[1].request_model.ticket;
    const call = @import("model.zig").Call{ .name = "read", .arguments = "{\"path\":\"file\"}" };
    const response: core.Event = .{ .now_ms = 2, .data = .{ .response = .{ .ticket = request, .value = .{ .calls = &.{call} } } } };
    try testing.expectError(error.OutcomeUnknown, j.step(&t, response, .lost_ack));
    try testing.expect(t.pending() == null);
    const hook = (try j.publish(&t, .none))[0].run_hook;
    try testing.expectEqual(hook.ticket, t.pending().?.ticket);
    const dispatch = (try j.step(&t, .{ .now_ms = 3, .data = .{ .hook_resolved = .{ .ticket = hook.ticket, .outcome = .proceed } } }, .none))[0].invoke_tool;
    const result: core.Event = .{ .now_ms = 4, .data = .{ .tool_result = .{ .ticket = dispatch.ticket, .value = .{ .outcome = .ok, .text = "observed" } } } };
    try testing.expectError(error.OutcomeUnknown, j.step(&t, result, .before_publish));
    try testing.expect(t.resumeAfter() == null);
    try testing.expectEqual(.waiting, t.status());
    const after = (try j.publish(&t, .none))[0].run_after;
    try testing.expectEqualDeep(after, t.resumeAfter().?.run_after);
}

test "model selection survives a lost acknowledgement, frozen retry and activation after steering" {
    const gpa = testing.allocator;
    const first: core.Options = .{ .provider_identity = @splat(11) };
    const second: core.Options = .{ .provider_identity = @splat(22), .image_input = false };
    var t = core.Thread.initWithOptions(gpa, @fromBackingInt(756), first);
    defer t.deinit();
    var j = Journal.init(t.id);
    defer j.deinit(gpa);
    const req = (try j.step(&t, start, .none))[1].request_model;
    try j.bindRequest(&t, req.ticket, "original");
    const patch: core.Configuration = .{ .tools = first.tools, .binding = core.ModelBinding.from(second) };
    try testing.expectError(error.OutcomeUnknown, j.step(&t, .{ .now_ms = 2, .data = .{ .configure = patch } }, .lost_ack));
    try testing.expectEqual(0, (try j.publish(&t, .none)).len);
    _ = try j.step(&t, .{ .now_ms = 3, .data = .{ .input = .{ .id = @fromBackingInt(2), .text = "extra" } } }, .none);
    const wait = (try j.step(&t, .{ .now_ms = 4, .data = .{ .model_failed = .{ .ticket = req.ticket, .reason = .temporary } } }, .none))[0].wait_model;
    try testing.expectError(error.BindingMismatch, j.restore(gpa, second));
    var retrying = try j.restore(gpa, first);
    defer retrying.deinit();
    try testing.expectEqual(wait, (try j.step(&retrying, .{ .now_ms = 5, .data = .resume_pending }, .none))[0].wait_model);
    const retry = (try j.step(&retrying, .{ .now_ms = wait.due_ms, .data = .{ .retry_due = wait.ticket } }, .none))[0].request_model;
    try testing.expectEqual(req.binding, retry.binding);
    try testing.expectEqual(req.config_revision, retry.config_revision);
    try testing.expectEqual(1, retry.messages.len);
    try j.bindRequest(&retrying, retry.ticket, "original");
    try testing.expectError(error.RequestChanged, j.bindRequest(&retrying, retry.ticket, "changed"));
    const value: @import("model.zig").Response = .{
        .text = "old answer",
        .items = &.{.{ .index = 0, .kind = .message, .parts = &.{.{ .kind = .text, .text = "old answer" }} }},
        .usage_basis = 8,
        .usage = .{ .input = 10 },
    };
    const next = (try j.step(&retrying, .{ .now_ms = 1000, .data = .{ .response = .{ .ticket = retry.ticket, .value = value } } }, .none))[0].request_model;
    try testing.expectEqual(core.ModelBinding.from(second), next.binding);
    try testing.expectEqual(1, next.config_revision);
    try testing.expectEqualSlices(u8, &first.provider_identity, &next.messages[1].reply.binding);
    try testing.expectEqualStrings("extra", next.messages[2].user.text);
    try testing.expect(retrying.context_state.measurement == null);
    try testing.expect(retrying.next_binding == null);
    try testing.expectError(error.BindingMismatch, j.restore(gpa, first));
    var active = try j.restore(gpa, second);
    defer active.deinit();
    const resumed = (try j.step(&active, .{ .now_ms = 1001, .data = .resume_pending }, .none))[0].request_model;
    try testing.expectEqual(next.binding, resumed.binding);
    try testing.expectEqual(next.ticket.operation, resumed.ticket.operation);
    try testing.expectEqual(3, resumed.messages.len);
}

test "a binding change takes effect with immediate tool revocation and never creates a turn" {
    var t = core.Thread.initWithOptions(testing.allocator, @fromBackingInt(757), .{ .before_tool_call = .all });
    defer t.deinit();
    const ticket = (try t.step(start))[1].request_model.ticket;
    const call = @import("model.zig").Call{ .name = "read", .arguments = "{\"path\":\"test\"}" };
    const hook = (try t.step(.{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .calls = &.{call} } } } }))[0].run_hook;
    const binding: core.ModelBinding = .{ .provider_identity = @splat(9), .image_input = false };
    const batch = try t.configure(3, .{ .tools = .{ .read = false }, .binding = binding });
    try testing.expectEqual(hook.ticket, batch[0].cancel_operation);
    try testing.expectEqual(binding, batch[1].request_model.binding);
    try testing.expectEqual(1, batch[1].request_model.config_revision);
    try testing.expect(!batch[1].request_model.tools.read);
    try testing.expectEqual(0, (try t.step(.{ .now_ms = 4, .data = .{ .hook_resolved = .{ .ticket = hook.ticket, .outcome = .proceed } } })).len);
    const later: core.ModelBinding = .{ .provider_identity = @splat(10), .image_input = true };
    _ = try t.configure(5, .{ .tools = t.options.tools, .binding = later });
    _ = try t.cancel(6, ticket.turn);
    try testing.expectEqual(.idle, t.status());
    try testing.expectEqual(1, t.turn);
    try testing.expectEqual(later, core.ModelBinding.from(t.options));
}
