//! Store-backed Thread driver, recovery, compaction commit and latest-window fork (RFC-0004).
//! Authoritative state is always `journal/*.jsonl`; `checkpoint.json` is an
//! optional rebuildable cache folded with the exact same `Thread.apply(event)`.
const std = @import("std");
const ids = @import("ids.zig");
const ev = @import("events.zig");
const core = @import("thread.zig");
const storage = @import("storage.zig");
const disk_mod = @import("disk.zig");
const blobs_mod = @import("blobs.zig");
const logs = @import("shell_log.zig");
const Allocator = std.mem.Allocator;

pub const Disk = disk_mod.Disk;
pub const Roots = disk_mod.Roots;

pub const Evidence = struct {
    active_model: ?[]const u8 = null,
    next_model: ?[]const u8 = null,
    instructions: ?ids.Digest = null,
    expected_file: ?struct { ticket: core.Ticket, digest: ids.Digest } = null,
};

pub const Journal = struct {
    store: storage.Store,
    disk: ?Disk = null,
    archive_index: ArchiveIndex = .{},
    evidence: Evidence = .{},
    checkpoint_interval: u64 = 32,
    commits_since_checkpoint: u64 = 0,

    pub fn init(id: core.ThreadId) Journal {
        return .{ .store = .{ .thread = id } };
    }

    pub fn open(gpa: Allocator, io: std.Io, dir: std.Io.Dir, id: core.ThreadId) !Journal {
        var j = init(id);
        j.disk = try Disk.open(gpa, io, dir, id);
        return j;
    }

    pub fn deinit(self: *Journal, gpa: Allocator) void {
        if (self.disk) |*d| {
            self.archive_index.points.deinit(d.gpa);
            d.deinit();
        }
        self.store.deinit(gpa);
    }

    pub fn headSeq(self: *const Journal) u64 {
        return if (self.disk) |d| d.head_seq else self.store.head_seq;
    }

    pub fn checkWriter(self: *const Journal) !void {
        if (self.disk) |*d| try d.checkWriter();
    }

    fn readBlobBytes(self: *const Journal, gpa: Allocator, digest: ids.Digest) ![]u8 {
        if (self.disk) |*d| return d.readBlob(gpa, digest);
        const bytes = try self.store.getBlob(digest);
        return gpa.dupe(u8, bytes);
    }

    fn hydrateBlob(self: *const Journal, t: *core.Thread, key: ids.Digest) !void {
        if (t.blob_store.blobs.contains(key)) return;
        const bytes = try self.readBlobBytes(t.gpa, key);
        defer t.gpa.free(bytes);
        _ = try t.blob_store.put(t.gpa, bytes);
    }

    fn hydrateResult(self: *const Journal, t: *core.Thread, result: ?ev.Result) !void {
        const r = result orelse return;
        if (r.image_ref) |ref| try self.hydrateBlob(t, ref.digest.bytes);
    }

    fn hydrateCheckpointBlobs(self: *const Journal, t: *core.Thread, cp: ev.Checkpoint) !void {
        for (cp.messages) |m| if (m == .result) try self.hydrateResult(t, m.result.value);
        try self.hydrateResult(t, cp.actual);
        for (cp.parallel) |slot| try self.hydrateResult(t, slot.result);
        if (cp.script) |sc| for (sc.images) |ref| try self.hydrateBlob(t, ref.digest.bytes);
    }

    /// Restore a Thread from authoritative `journal/*.jsonl`, accelerating with
    /// `checkpoint.json` only when valid, matching `thread_id`, and `endSeq <= headSeq`.
    /// Missing, corrupt, unknown-version or ahead-of-head checkpoints fall back
    /// cleanly to full folding from Seq 1 via `Thread.apply(event)`.
    pub fn restore(self: *Journal, gpa: Allocator, options: core.Options) !core.Thread {
        return self.restoreImpl(gpa, options, false);
    }

    pub fn restoreWindow(self: *Journal, gpa: Allocator, options: core.Options) !core.Thread {
        return self.restoreImpl(gpa, options, true);
    }

    fn restoreImpl(self: *Journal, gpa: Allocator, options: core.Options, windowed: bool) !core.Thread {
        try self.checkWriter();
        var opts = options;
        opts.durable = true;
        const head_seq = self.headSeq();

        // Try accelerated checkpoint path first.
        if (head_seq > 0) {
            const cp_bytes: ?[]u8 = if (self.disk) |*d|
                try Disk.readCheckpointBytes(gpa, d.io, d.dir)
            else if (self.store.checkpoint) |bytes|
                try gpa.dupe(u8, bytes)
            else
                null;
            if (cp_bytes) |raw| {
                defer gpa.free(raw);
                var cp_arena = std.heap.ArenaAllocator.init(gpa);
                defer cp_arena.deinit();
                if (ev.Checkpoint.decode(cp_arena.allocator(), raw, self.store.thread)) |cp| {
                    if ((windowed or cp.omittedThrough == 0) and cp.endSeq.value <= head_seq and cp.endSeq.value > 0) {
                        var candidate = try core.Thread.initWithOptions(gpa, self.store.thread, opts);
                        errdefer candidate.deinit();
                        if (self.tryRestoreFromCheckpoint(&candidate, cp, head_seq)) |_| {
                            try candidate.markRestored();
                            return candidate;
                        } else |err| switch (err) {
                            error.OutOfMemory, error.UnsupportedVersion => return err,
                            else => {
                                // Checkpoint stale/mismatched/corrupt: discard and fold full journal!
                                candidate.deinit();
                            },
                        }
                    }
                } else |_| {
                    // Corrupt or unknown-version checkpoint cache: discard and fold full journal!
                }
            }
        }

        // Full authoritative fold from Seq 1 through head_seq via unified `apply(event)`.
        var t = try core.Thread.initWithOptions(gpa, self.store.thread, opts);
        errdefer t.deinit();
        if (head_seq > 0) {
            try self.foldRange(&t, 1, head_seq, null);
        }
        try t.markRestored();
        return t;
    }

    fn tryRestoreFromCheckpoint(self: *Journal, t: *core.Thread, cp: ev.Checkpoint, head_seq: u64) !void {
        try self.hydrateCheckpointBlobs(t, cp);
        try t.loadCheckpoint(cp);
        const checkpoint_len = t.history_ids.end(t.history.items.len);
        if (cp.endSeq.value < head_seq) {
            try self.foldRange(t, cp.endSeq.value + 1, head_seq, null);
        }
        const authoritative = if (self.disk) |d| d.prefix_digest else self.store.prefix_digest;
        if (!std.mem.eql(u8, &t.prefix_digest, &authoritative)) {
            return error.CheckpointMismatch;
        }
        if (self.disk) |d| try self.archive_index.restore(d.gpa, cp, checkpoint_len);
    }

    fn foldRange(self: *Journal, t: *core.Thread, from_seq: u64, up_to_seq: u64, scan: ?*Scan) !void {
        // Keep transient decoding bounded to one segment and one event batch.
        if (self.disk) |*d| {
            for (d.segments.items, 0..) |seg, i| {
                const last = if (i + 1 < d.segments.items.len) d.segments.items[i + 1].start_seq - 1 else d.head_seq;
                if (last < from_seq) continue;
                if (seg.start_seq > up_to_seq) break;
                var page = std.heap.ArenaAllocator.init(t.gpa);
                defer page.deinit();
                const lines = try d.readBatches(page.allocator(), @max(from_seq, seg.start_seq), @min(up_to_seq, last));
                try self.foldLines(t, lines, scan);
            }
        } else {
            for (self.store.batches.items) |batch| {
                if (batch.end_seq < from_seq) continue;
                if (batch.expected_seq >= up_to_seq) break;
                try self.foldLines(t, &.{batch.jsonl}, scan);
            }
        }
        if (t.applied_seq != up_to_seq) return error.Corrupt;
    }

    fn foldLines(self: *Journal, t: *core.Thread, lines: []const []const u8, scan: ?*Scan) !void {
        for (lines) |line| {
            var scratch = std.heap.ArenaAllocator.init(t.gpa);
            defer scratch.deinit();
            const batch = try ev.decodeBatch(scratch.allocator(), line);
            if (batch.endSeq.value <= t.applied_seq) continue;
            if (batch.expectedSeq.value != t.applied_seq or !std.mem.eql(u8, &batch.previous.bytes, &t.prefix_digest)) return error.Corrupt;
            if (scan == null) for (batch.blobs) |ref| try self.hydrateBlob(t, ref.bytes);
            for (batch.events) |event| {
                if (scan) |reader| {
                    // Expiry comes from the live log index. Compaction changes
                    // the projection only. Always verify the entire selected range.
                    if (reader.done() or event.data == .compacted or event.data == .output_expired) {
                        t.applied_seq = event.seq.value;
                        continue;
                    }
                }
                // History projection never resumes a script or inspects its attachments.
                var projected = event;
                if (scan != null and projected.data == .script_checkpoint) projected.data.script_checkpoint.images = &.{};
                try t.apply(projected);
                if (scan) |reader| if (event.data == .turn_finished) {
                    reader.completed += t.history.items.len;
                    try reader.visit(self, t.history.items);
                    t.discardScannedTurn();
                };
            }
            t.committed_seq = batch.endSeq.value;
            t.prefix_digest = ev.advancePrefixDigest(t.prefix_digest, batch.digest.bytes);
            if (scan) |reader| if (reader.build) |index| {
                if (batch.events[batch.events.len - 1].data == .turn_finished and reader.completed > index.end()) {
                    try index.record(self.disk.?.gpa, t, reader.completed);
                }
            };
        }
    }

    /// Resume any pending work after `restore()`, driving any commit/load Effects.
    pub fn resumePending(self: *Journal, t: *core.Thread, now_ms: u64) ![]const core.Effect {
        try self.checkWriter();
        return self.driveStorage(t, try t.resumePending(), now_ms, .none);
    }

    /// Materialize full history only on an explicit request at a committed
    /// idle boundary. Ordinary history tools use a temporary view instead.
    pub fn hydrate(self: *Journal, t: *core.Thread) !void {
        if (t.history_ids.cut == 0) return;
        try self.checkIdle(t);
        const full = try self.restore(t.gpa, t.options);
        t.deinit();
        t.* = full;
    }

    const history = @import("history.zig");

    // A script often reads a search hit immediately. Keep only a bounded set
    // of small rendered records, scoped to the current host delivery.
    const Cache = struct {
        entries: [16]struct { id: usize, text: []const u8 } = undefined,
        count: usize = 0,
        arena: std.heap.ArenaAllocator,
    };

    // Stable points are at least one stride apart. The final point tracks
    // the latest completed turn until it too becomes stable.
    const ArchiveIndex = struct {
        const Point = ev.Checkpoint.ArchivePoint;
        const stride = 512;
        points: std.ArrayList(Point) = .empty,

        fn end(self: *const ArchiveIndex) usize {
            return if (self.points.items.len == 0) 0 else self.points.getLast().position;
        }

        fn record(self: *ArchiveIndex, gpa: Allocator, reader: *const core.Thread, position: usize) !void {
            if (position <= self.end() or position > 262143) return;
            if (self.points.items.len == 0) try self.points.append(gpa, .{ .tools = reader.options.effectiveTools() });
            const point = Point{ .position = position, .seq = .{ .value = reader.committed_seq }, .prefix = .{ .bytes = reader.prefix_digest }, .tools = reader.active_tools };
            const n = self.points.items.len;
            if (n > 1 and self.end() - self.points.items[n - 2].position < stride) {
                self.points.items[n - 1] = point;
            } else try self.points.append(gpa, point);
        }

        // Ignore a malformed optional index without losing the window.
        fn restore(self: *ArchiveIndex, gpa: Allocator, cp: ev.Checkpoint, len: usize) !void {
            const points = cp.archive orelse return;
            if (points.len < 2 or points.len > 2 + 262143 / stride) return;
            if (points[0].position != 0 or points[0].seq.value != 0 or !std.mem.allEqual(u8, &points[0].prefix.bytes, 0)) return;
            for (points[1..], 0..) |point, i| {
                const prev = points[i];
                if (point.position <= prev.position or point.position > len or point.seq.value <= prev.seq.value or point.seq.value > cp.endSeq.value) return;
                if (i + 2 < points.len and point.position - prev.position < stride) return;
            }
            if (points[points.len - 1].position <= self.end()) return;
            try self.points.ensureTotalCapacity(gpa, points.len);
            self.points.clearRetainingCapacity();
            self.points.appendSliceAssumeCapacity(points);
        }

        fn locate(self: *const ArchiveIndex, target: usize) ?struct { start: Point, end: Point } {
            if (target == 0 or target > self.end()) return null;
            var lo: usize = 0;
            var hi = self.points.items.len - 1;
            while (lo + 1 < hi) {
                const mid = lo + (hi - lo) / 2;
                if (self.points.items[mid].position < target) lo = mid else hi = mid;
            }
            return .{ .start = self.points.items[lo], .end = self.points.items[hi] };
        }
    };

    const Scan = struct {
        live: *const core.Thread,
        cache: *Cache,
        arena: Allocator,
        action: core.Action,
        search: ?history.Search = null,
        target: usize,
        seen: usize = 0,
        result: ?core.Result = null,
        completed: usize = 0,
        build: ?*ArchiveIndex = null,

        fn done(self: *const Scan) bool {
            // Finish the batch that crosses the cut before recording its digest.
            if (self.build) |index| return index.end() >= self.live.history_ids.cut;
            return self.seen >= self.target;
        }

        fn visit(self: *Scan, j: *Journal, messages: []const core.Message) !void {
            const map = self.live.history_ids;
            var scratch = std.heap.ArenaAllocator.init(self.live.gpa);
            defer scratch.deinit();
            for (messages) |message| {
                if (self.seen >= self.target) break;
                self.seen += 1;
                const id = map.boundary + self.seen;
                if (self.search) |*search| {
                    _ = scratch.reset(.retain_capacity);
                    if (!try search.add(scratch.allocator(), id, message)) continue;
                    if (self.cache.count == self.cache.entries.len or self.seen > map.cut) continue;
                } else if (self.seen != self.target) continue;

                var m = message;
                if (m == .result) {
                    for (self.live.shell_logs.items) |entry| {
                        if (entry.message == self.seen and entry.expired_seq != 0) m.result.value.output_expired = true;
                    }
                }
                if (self.search != null) {
                    const text = history.render(scratch.allocator(), m, id) catch |err| switch (err) {
                        error.RecordTooLarge => continue,
                        else => return err,
                    };
                    if (text.len <= 4096) {
                        self.cache.entries[self.cache.count] = .{ .id = id, .text = try self.cache.arena.allocator().dupe(u8, text) };
                        self.cache.count += 1;
                    }
                } else if (std.mem.startsWith(u8, self.action.read.path, "blob://")) {
                    if (!self.live.active_model.capabilities.image_input) return error.ImageInputUnsupported;
                    if (self.action.read.offset != 1 or self.action.read.limit != 2000) return error.ImageRangeUnsupported;
                    if (m != .result) return error.NotFound;
                    const ref = m.result.value.image_ref orelse return error.NotFound;
                    const bytes = try j.readBlobBytes(self.arena, ref.digest.bytes);
                    const img = try @import("model.zig").Image.inspect(bytes) orelse return error.InvalidImage;
                    if (img.width != ref.width or img.height != ref.height or img.format != ref.format) return error.InvalidImage;
                    self.result = .{ .outcome = .ok, .image = img };
                } else {
                    const text = try history.render(scratch.allocator(), m, id);
                    self.result = .{ .outcome = .ok, .text = try self.arena.dupe(u8, text) };
                }
            }
        }
    };

    fn queryArchive(self: *Journal, t: *core.Thread, cache: *Cache, arena: Allocator, action: core.Action) !core.Result {
        const map = t.history_ids;
        if (t.history.items.len <= map.count) return error.Corrupt;
        const suffix = t.history.items[map.count .. t.history.items.len - 1];
        var scan = Scan{ .live = t, .cache = cache, .arena = arena, .action = action, .target = map.cut };
        defer if (scan.search) |*search| search.docs.deinit(t.gpa);
        if (action == .external) {
            const query = std.json.parseFromSliceLeaky(history.Query, arena, action.external.arguments, .{}) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => return .{ .outcome = .failed, .text = @errorName(err) },
            };
            scan.search = try history.Search.init(arena, .{ .boundary = map.boundary }, map.cut + suffix.len, query.query, query.offset, query.limit);
            // Growing the hit list in the request arena would retain every
            // previous capacity alongside the snippets until the query ends.
            scan.search.?.doc_allocator = t.gpa;
            scan.target = @min(map.cut, scan.search.?.through);
        } else {
            const path = action.read.path;
            const blob = std.mem.startsWith(u8, path, "blob://");
            const id = try history.parseReference(path, if (blob) "blob://" else "history://");
            if (!blob) for (cache.entries[0..cache.count]) |entry| {
                if (entry.id == id) return .{ .outcome = .ok, .text = entry.text };
            };
            scan.target = id - map.boundary;
        }
        var reader = try core.Thread.initWithOptions(t.gpa, t.id, t.options);
        defer reader.deinit();
        const disk = if (self.disk) |*d| d else null;
        if (disk) |d| {
            if (d.head_seq != t.committed_seq or !std.mem.eql(u8, &d.prefix_digest, &t.prefix_digest)) return error.Corrupt;
        }
        const range = if (scan.search == null) self.archive_index.locate(scan.target) else null;
        if (range) |span| {
            reader.applied_seq = span.start.seq.value;
            reader.committed_seq = span.start.seq.value;
            reader.prefix_digest = span.start.prefix.bytes;
            reader.active_tools = span.start.tools;
            scan.seen = span.start.position;
            try self.foldRange(&reader, span.start.seq.value + 1, span.end.seq.value, &scan);
            if (!std.mem.eql(u8, &reader.prefix_digest, &span.end.prefix.bytes)) return error.Corrupt;
        } else {
            var candidate: ArchiveIndex = .{};
            defer if (disk) |d| candidate.points.deinit(d.gpa);
            if (disk != null and self.archive_index.end() < map.cut) scan.build = &candidate;
            try self.foldRange(&reader, 1, t.committed_seq, &scan);
            if (!std.mem.eql(u8, &reader.prefix_digest, &t.prefix_digest)) return error.Corrupt;
            if (candidate.end() > self.archive_index.end()) {
                scan.build = null;
                std.mem.swap(ArchiveIndex, &candidate, &self.archive_index);
            }
        }
        try scan.visit(self, reader.history.items);
        if (scan.seen != scan.target) return error.Corrupt;
        if (scan.search) |*search| {
            scan.target = search.through;
            try scan.visit(self, suffix);
            return .{ .outcome = .ok, .text = try search.finish() };
        }
        return scan.result orelse error.NotFound;
    }

    fn resolveHistory(self: *Journal, t: *core.Thread, cache: *Cache, call: core.Invocation, now_ms: u64) ![]const core.Effect {
        var scratch = std.heap.ArenaAllocator.init(t.gpa);
        defer scratch.deinit();
        const value = self.queryArchive(t, cache, scratch.allocator(), call.action) catch |err| switch (err) {
            error.InvalidQuery, error.InvalidCursor, error.HistoryTooLarge, error.NotFound, error.ImageInputUnsupported, error.ImageRangeUnsupported, error.RecordTooLarge => core.Result{ .outcome = .failed, .text = @errorName(err) },
            else => return err,
        };
        return t.step(.{ .now_ms = now_ms, .data = .{ .result = .{ .tool_result = .{ .ticket = call.ticket, .value = value } } } });
    }

    /// Drive one delivery through `Thread.step`, synchronously executing any
    /// emitted `commit` and `load` Effects against the backing Store.
    pub fn step(self: *Journal, t: *core.Thread, delivery: core.Delivery, fault: storage.Fault) ![]const core.Effect {
        try self.checkWriter();
        return self.driveStorage(t, try t.step(delivery), delivery.now_ms, fault);
    }

    pub fn driveStorage(self: *Journal, t: *core.Thread, initial: []const core.Effect, now_ms: u64, fault: storage.Fault) ![]const core.Effect {
        var cache = Cache{ .arena = std.heap.ArenaAllocator.init(t.gpa) };
        defer cache.arena.deinit();
        var effects = initial;
        var active_fault = fault;
        while (effects.len > 0) {
            if (effects.len == 1 and effects[0] == .tool and t.needsArchive(effects[0].tool.action)) {
                effects = try self.resolveHistory(t, &cache, effects[0].tool, now_ms);
                continue;
            }
            if (effects.len == 1 and effects[0] == .commit) {
                const c = effects[0].commit;
                const reply = try self.executeCommit(t.gpa, c, active_fault);
                active_fault = .none;
                effects = try t.step(.{ .now_ms = now_ms, .data = .{ .result = reply } });
                if (reply == .committed) {
                    if (self.disk) |d| if (t.phase == .idle and t.staged.items.len == 0) {
                        const position = t.history_ids.end(t.history.items.len);
                        self.archive_index.record(d.gpa, t, position) catch {};
                    };
                    self.commits_since_checkpoint += 1;
                    if (self.checkpoint_interval > 0 and self.commits_since_checkpoint >= self.checkpoint_interval) {
                        self.saveCheckpoint(t) catch {};
                        self.commits_since_checkpoint = 0;
                    }
                }
                continue;
            }
            if (effects.len == 1 and effects[0] == .load) {
                var scratch = std.heap.ArenaAllocator.init(t.gpa);
                defer scratch.deinit();
                const reply = try self.executeLoad(t.gpa, scratch.allocator(), effects[0].load);
                effects = try t.step(.{ .now_ms = now_ms, .data = .{ .result = reply } });
                continue;
            }
            break;
        }
        return effects;
    }

    fn executeCommit(self: *Journal, gpa: Allocator, c: core.CommitEffect, fault: storage.Fault) !core.HostResult {
        if (self.disk) |*d| {
            d.commit(c.expected_seq, c.end_seq, c.digest, c.jsonl, c.blobs, fault) catch |err| switch (err) {
                error.OutcomeUnknown => return .{ .commit_failed = .{ .ticket = c.ticket, .outcome = .unknown } },

                else => return err,
            };
            return .{ .committed = .{
                .ticket = c.ticket,
                .expected_seq = c.expected_seq,
                .end_seq = c.end_seq,
                .digest = c.digest,
            } };
        }
        return self.store.handleEffect(gpa, gpa, .{ .commit = c }, fault);
    }

    fn executeLoad(self: *Journal, gpa: Allocator, arena: Allocator, ld: core.LoadEffect) !core.HostResult {
        if (self.disk) |*d| {
            return switch (ld.target) {
                .head => .{ .loaded = .{ .ticket = ld.ticket, .result = .{ .head = .{
                    .seq = d.head_seq,
                    .last_digest = d.last_digest,
                    .prefix_digest = d.prefix_digest,
                } } } },
                .checkpoint => if (try Disk.readCheckpointBytes(gpa, d.io, d.dir)) |bytes| blk: {
                    defer gpa.free(bytes);
                    break :blk .{ .loaded = .{ .ticket = ld.ticket, .result = .{ .checkpoint = try arena.dupe(u8, bytes) } } };
                } else .{ .loaded = .{ .ticket = ld.ticket, .result = .missing } },
                .batches => |rng| .{ .loaded = .{ .ticket = ld.ticket, .result = .{ .batches = .{
                    .head_seq = d.head_seq,
                    .lines = try d.readBatches(arena, rng.from_seq, rng.up_to_seq),
                } } } },
                .receipt => |q| blk: {
                    const lines = try d.readBatches(arena, 1, @min(q.up_to_seq, d.head_seq));
                    var entry: ?core.LoadedReceipt = null;
                    outer: for (lines) |line| {
                        const batch = try ev.decodeBatch(arena, line);
                        for (batch.events) |item| {
                            if (item.seq.value > q.up_to_seq) break :outer;
                            if (item.data == .input_accepted and item.data.input_accepted.input == q.input) {
                                const acc = item.data.input_accepted;
                                entry = .{
                                    .input = acc.input,
                                    .turn = acc.turn,
                                    .text = try arena.dupe(u8, acc.text),
                                    .pipe_offset = acc.pipe_offset,
                                    .seq = item.seq.value,
                                };
                                break :outer;
                            }
                        }
                    }
                    break :blk .{ .loaded = .{ .ticket = ld.ticket, .result = .{ .receipt = .{
                        .head_seq = d.head_seq,
                        .entry = entry,
                    } } } };
                },
                .blob => |dig| blk: {
                    const bytes = d.readBlob(gpa, dig) catch |err| switch (err) {
                        error.Corrupt => break :blk .{ .loaded = .{ .ticket = ld.ticket, .result = .corrupt } },
                        else => break :blk .{ .loaded = .{ .ticket = ld.ticket, .result = .failed } },
                    };
                    defer gpa.free(bytes);
                    break :blk .{ .loaded = .{ .ticket = ld.ticket, .result = .{ .blob = try arena.dupe(u8, bytes) } } };
                },
            };
        }
        return self.store.handleEffect(gpa, arena, .{ .load = ld }, .none);
    }

    /// Write optional rebuildable `checkpoint.json` cache at current committed Seq.
    pub fn saveCheckpoint(self: *Journal, t: *const core.Thread) !void {
        t.requireStorageReady() catch return;
        if (t.staged.items.len != 0) return;
        const json_bytes = if (self.disk == null)
            try t.exportCheckpoint(t.gpa)
        else if (self.archive_index.end() == 0)
            try t.windowCheckpoint(t.gpa)
        else
            @import("checkpoint.zig").encode(t, t.gpa, t.context_state.through_seq, self.archive_index.points.items) catch |err| switch (err) {
                error.CheckpointTooLarge => try t.windowCheckpoint(t.gpa),
                else => return err,
            };
        defer t.gpa.free(json_bytes);
        if (self.disk) |*d| {
            try d.writeCheckpoint(json_bytes);
        } else {
            try self.store.saveCheckpoint(t.gpa, json_bytes);
        }
    }

    /// Commit a validated RFC-0005 compaction summary atomically to the Journal.
    pub fn commitCompaction(
        self: *Journal,
        t: *core.Thread,
        now_ms: u64,
        through_seq: usize,
        pins: []const usize,
        summary: []const u8,
        guard: @import("context.zig").GainGuard,
        instruction_revision: u64,
    ) !void {
        try self.checkWriter();
        try t.requireStorageReady();
        if (t.staged.items.len != 0) return error.PendingCommit;
        const absolute_pins = try t.gpa.alloc(usize, pins.len);
        defer t.gpa.free(absolute_pins);
        for (pins, absolute_pins) |pin, *out| {
            if (pin == 0 or pin > through_seq) return error.InvalidWindow;
            out.* = t.history_ids.absolute(pin);
        }
        const previous = t.context_state.through_seq;
        if (through_seq < previous or through_seq > t.locations.items.len) return error.InvalidWindow;
        if (through_seq != 0 and through_seq < t.history.items.len and
            (t.history.items[through_seq - 1] == .call or t.history.items[through_seq] == .result)) return error.InvalidWindow;
        // Parallel results are projected in declaration order. The last
        // projected result may have committed before an earlier sibling.
        var covered = t.covered_event;
        for (t.locations.items[previous..through_seq]) |location| covered = @max(covered, location.seq.value);
        const seq = try std.math.add(u64, t.committed_seq, 1);
        const event: ev.PersistedEvent = .{
            .seq = .{ .value = seq },
            .now_ms = .{ .value = now_ms },
            .data = .{ .compacted = .{
                .through_position = t.history_ids.end(through_seq),
                .through_seq = .{ .value = covered },
                .pins = absolute_pins,
                .summary = summary,
                .guard = guard,
                .instruction_revision = instruction_revision,
            } },
        };
        const encoded = try ev.encodeBatch(t.gpa, t.prefix_digest, t.committed_seq, &.{event}, &.{});
        defer t.gpa.free(encoded.jsonl);
        if (self.disk) |*d| {
            try d.commit(encoded.expected_seq, encoded.end_seq, encoded.digest, encoded.jsonl, &.{}, .none);
        } else {
            _ = try self.store.commit(t.gpa, encoded.expected_seq, encoded.end_seq, encoded.digest, encoded.jsonl, &.{});
        }
        try t.apply(event);
        t.committed_seq = encoded.end_seq;
        t.prefix_digest = ev.advancePrefixDigest(t.prefix_digest, encoded.digest);
        self.saveCheckpoint(t) catch {};
    }

    pub fn checkIdle(self: *const Journal, t: *const core.Thread) !void {
        try self.checkWriter();
        try t.requireStorageReady();
        if (t.staged.items.len != 0) return error.PendingCommit;
        if (t.phase != .idle or t.compacting) return error.TurnActive;
        if (self.store.thread != t.id or self.headSeq() != t.committed_seq) return error.StaleWriter;
    }

    /// RFC-0004 latest-window fork: copies ONLY latest summary, pinned originals,
    /// unsummarized messages, and their live blobs/shell logs into an independent child Thread.
    pub fn forkNamed(
        self: *Journal,
        t: *const core.Thread,
        dest: *Journal,
        options: core.Options,
        dest_root: ?[]const u8,
    ) !core.Thread {
        try self.checkIdle(t);
        try dest.checkWriter();
        if (dest.headSeq() != 0) return error.AlreadyStarted;
        const gpa = t.gpa;
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        const a = scratch.allocator();

        var child_opts = options;
        child_opts.durable = true;
        var child = try core.Thread.initWithOptions(gpa, dest.store.thread, child_opts);
        errdefer child.deinit();

        const state = t.context_state;
        const through = state.through_seq;
        const pins = state.pins;
        var window_msgs: std.ArrayList(ev.ForkMessage) = .empty;
        var blob_digests: std.ArrayList(ids.HexDigest) = .empty;
        var blob_entries: std.ArrayList(ev.BlobEntry) = .empty;
        var child_logs: std.ArrayList(ev.ShellLogRecord) = .empty;

        var citations: std.ArrayList(u64) = .empty;
        const summary = try remapSummary(a, t, &citations);
        var new_pos: usize = 0;
        for (t.history.items, 1..) |m, seq| {
            if (seq <= through and std.mem.findScalar(usize, pins, seq) == null) continue;
            new_pos += 1;
            const loc = t.locations.items[seq - 1];
            const src: core.Source = .{ .thread = t.id, .turn = loc.turn, .seq = loc.seq };
            var msg_copy = m;
            if (msg_copy == .result) {
                if (msg_copy.result.value.image) |img| {
                    const dig = try blobs_mod.digest(img.data);
                    try blob_digests.append(a, .{ .bytes = dig });
                    try blob_entries.append(a, .{ .digest = dig, .bytes = img.data });
                    msg_copy.result.value.detachImage(dig);
                }
                // Copy live shell logs belonging to this window message.
                for (t.shell_logs.items) |entry| {
                    if (entry.message != t.history_ids.absolute(seq)) continue;
                    if (entry.expired_seq != 0) {
                        msg_copy.result.value.output_expired = true;
                        msg_copy.result.value.output_path = null;
                        continue;
                    }
                    if (self.disk != null and dest.disk != null) {
                        try logs.copy(entry, &self.disk.?, &dest.disk.?);
                        var copied = entry;
                        copied.message = new_pos;
                        copied.record_seq = 1 + citations.items.len + new_pos;
                        try child_logs.append(a, copied);
                        if (dest_root) |root| {
                            msg_copy.result.value.output_path = try logs.path(a, root, copied);
                        }
                    }
                }
            }
            try window_msgs.append(a, .{ .message = msg_copy, .source = src });
        }

        const new_pins: []const usize = switch (pins.len) {
            0 => &.{},
            1 => &.{1},
            2 => &.{ 1, 2 },
            else => return error.InvalidWindow,
        };
        const events = try a.alloc(ev.PersistedEvent, 1 + citations.items.len + window_msgs.items.len);
        events[0] = .{
            .seq = .{ .value = 1 },
            .now_ms = .{ .value = t.now_ms },
            .data = .{ .forked = .{ .source_thread = t.id, .turn = core.TurnId.fromU64(t.turn), .citations = citations.items.len, .summary = summary, .pins = new_pins, .shell_logs = child_logs.items } },
        };
        for (citations.items, 1..) |ref, i| events[i] = .{
            .seq = .{ .value = i + 1 },
            .now_ms = .{ .value = t.now_ms },
            .data = .{ .citation = .{ .thread = t.id, .reference = .{ .value = ref } } },
        };
        for (window_msgs.items, 1 + citations.items.len..) |msg, i| events[i] = .{
            .seq = .{ .value = i + 1 },
            .now_ms = .{ .value = t.now_ms },
            .data = .{ .inherited = msg },
        };
        const encoded = try ev.encodeBatch(gpa, @splat(0), 0, events, blob_digests.items);
        defer gpa.free(encoded.jsonl);
        for (blob_entries.items) |be| _ = try child.blob_store.put(gpa, be.bytes);
        for (events) |event| try child.apply(event);
        if (dest.disk) |*d| {
            try d.commit(0, encoded.end_seq, encoded.digest, encoded.jsonl, blob_entries.items, .none);
        } else {
            _ = try dest.store.commit(gpa, 0, encoded.end_seq, encoded.digest, encoded.jsonl, blob_entries.items);
        }
        child.committed_seq = encoded.end_seq;
        child.prefix_digest = ev.advancePrefixDigest(child.prefix_digest, encoded.digest);
        dest.saveCheckpoint(&child) catch {};
        return child;
    }

    /// Return metadata for the result event. Only apply() updates the log index.
    pub fn recordShell(self: *Journal, t: *const core.Thread, output: @import("shell_output.zig").Output, deadline: ?u64) !?ev.ShellLogRecord {
        if (output.save_error != null or output.path == null) return null;
        const entry: ev.ShellLogRecord = .{
            .id = output.id,
            .digest = .{ .bytes = output.digest },
            .size = output.total_bytes,
            .message = t.history_ids.end(t.history.items.len) + 1,
            .record_seq = try std.math.add(u64, t.applied_seq, 1),
            .deadline = deadline,
        };
        const disk = if (self.disk) |*d| d else return error.NativeStoreRequired;
        try logs.verify(entry, disk);
        return entry;
    }

    /// Check if a path targets an expired or damaged shell log belonging to this Thread.
    pub fn checkOutput(self: *Journal, t: *const core.Thread, target_path: []const u8) !void {
        const base = std.fs.path.basenamePosix(target_path);
        for (t.shell_logs.items) |entry| {
            const fname = logs.entryName(entry);
            if (!std.mem.eql(u8, base, &fname)) continue;
            if (entry.expired_seq != 0) return error.OutputExpired;
            if (self.disk) |*d| try logs.verify(entry, d);
            return;
        }
    }

    /// Append `output_expired` journal records for eligible expired shell logs while idle,
    /// then physically unlink confirmed files.
    pub fn maintainOutputs(self: *Journal, t: *core.Thread, now_ms: u64) !usize {
        if (t.phase != .idle or t.shell_logs.items.len == 0) return 0;
        try self.checkWriter();
        var scratch = std.heap.ArenaAllocator.init(t.gpa);
        defer scratch.deinit();
        const a = scratch.allocator();
        var ev_list: std.ArrayList(ev.PersistedEvent) = .empty;
        var seq = t.committed_seq;
        for (t.shell_logs.items) |entry| {
            if (entry.expired_seq != 0) continue;
            const dl = entry.deadline orelse continue;
            if (now_ms < dl) continue;
            // Only expire logs already covered by compaction and not pinned!
            if (entry.message > t.history_ids.end(t.context_state.through_seq)) continue;
            if (for (t.context_state.pins) |pin| {
                if (t.history_ids.absolute(pin) == entry.message) break true;
            } else false) continue;
            seq += 1;
            try ev_list.append(a, .{
                .seq = .{ .value = seq },
                .now_ms = .{ .value = now_ms },
                .data = .{ .output_expired = .{
                    .target_seq = entry.record_seq,
                    .reference = entry.id,
                    .digest = entry.digest,
                } },
            });
        }
        if (ev_list.items.len > 0) {
            const encoded = try ev.encodeBatch(t.gpa, t.prefix_digest, t.committed_seq, ev_list.items, &.{});
            defer t.gpa.free(encoded.jsonl);
            if (self.disk) |*d| {
                try d.commit(encoded.expected_seq, encoded.end_seq, encoded.digest, encoded.jsonl, &.{}, .none);
            } else {
                _ = try self.store.commit(t.gpa, encoded.expected_seq, encoded.end_seq, encoded.digest, encoded.jsonl, &.{});
            }
            for (ev_list.items) |item| try t.apply(item);
            t.committed_seq = encoded.end_seq;
            t.prefix_digest = ev.advancePrefixDigest(t.prefix_digest, encoded.digest);
            self.saveCheckpoint(t) catch {};
        }
        if (self.disk) |*d| return logs.collect(d, t.shell_logs.items);
        return 0;
    }
};

const testing = std.testing;

test "valid checkpoint + tail and full fold from Seq 1 produce identical Thread state" {
    const gpa = testing.allocator;
    const tid = core.ThreadId.fromU128(101);
    var j = Journal.init(tid);
    defer j.deinit(gpa);
    const opts: core.Options = .{
        .model = .{ .name = "local/demo", .provider = .{ .name = "local", .version = 1, .protocol = .external } },
        .workspace = .{},
        .durable = true,
        .before_tool_call = .mutations,
    };
    var t = try core.Thread.initWithOptions(gpa, tid, opts);
    defer t.deinit();

    // Turn 1: prompt -> model -> reply
    const e1 = try j.step(&t, .{ .now_ms = 1, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(1), .text = "first" } } } }, .none);
    const req1 = e1[1].model.ticket;
    _ = try j.step(&t, .{ .now_ms = 2, .data = .{ .result = .{ .model_response = .{ .ticket = req1, .value = .{ .text = "reply1" } } } } }, .none);
    try j.saveCheckpoint(&t);

    // Turn 2: prompt -> model -> edit hook pending (after checkpoint!)
    j.checkpoint_interval = 0; // Keep checkpoint at Turn 1 while Turn 2 appends tail!
    const e2 = try j.step(&t, .{ .now_ms = 3, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(2), .text = "second" } } } }, .none);
    const req2 = e2[1].model.ticket;
    const fv = core.FileVersion.fromU128(1).formatHex();
    const edit_args = "{\"path\":\"a.txt\",\"version\":\"" ++ fv ++ "\",\"old\":\"x\",\"new\":\"y\"}";
    const e3 = try j.step(&t, .{ .now_ms = 4, .data = .{ .result = .{ .model_response = .{
        .ticket = req2,
        .value = .{ .calls = &.{.{ .name = "edit", .arguments = edit_args }} },
    } } } }, .none);
    try testing.expect(e3[0] == .hook);

    // Restore WITH valid checkpoint + tail
    var from_cp = try j.restore(gpa, opts);
    defer from_cp.deinit();
    try testing.expectEqual(t.committed_seq, from_cp.committed_seq);
    try testing.expectEqual(t.phase, from_cp.phase);
    try testing.expectEqual(t.turn, from_cp.turn);
    try testing.expectEqual(t.operation, from_cp.operation);
    try testing.expectEqual(t.history.items.len, from_cp.history.items.len);

    // Corrupt checkpoint and restore WITHOUT checkpoint (full fold from Seq 1)
    try j.store.saveCheckpoint(gpa, "{corrupt");
    var from_full = try j.restore(gpa, opts);
    defer from_full.deinit();
    try testing.expectEqual(from_cp.committed_seq, from_full.committed_seq);
    try testing.expectEqual(from_cp.phase, from_full.phase);
    try testing.expectEqual(from_cp.turn, from_full.turn);
    try testing.expectEqual(from_cp.operation, from_full.operation);
    try testing.expectEqual(from_cp.history.items.len, from_full.history.items.len);
    try testing.expectEqual(from_cp.pending().?.ticket, from_full.pending().?.ticket);
}

test "uncommitted reads replay on restart while committed mutations reconcile without re-execution" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    const io = testing.io;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    const tid = core.ThreadId.fromU128(202);
    const opts: core.Options = .{
        .model = .{ .name = "local/demo", .provider = .{ .name = "local", .version = 1, .protocol = .external } },
        .workspace = .{},
        .durable = true,
    };

    var edit_ticket: core.Ticket = undefined;
    {
        var j = try Journal.open(gpa, io, tmp.dir, tid);
        defer j.deinit(gpa);
        var t = try core.Thread.initWithOptions(gpa, tid, opts);
        defer t.deinit();
        const e1 = try j.step(&t, .{ .now_ms = 1, .data = .{ .command = .{ .prompt = .{ .id = core.InputId.fromU64(1), .text = "edit" } } } }, .none);
        const fv = core.FileVersion.fromU128(1).formatHex();
        const e2 = try j.step(&t, .{ .now_ms = 2, .data = .{ .result = .{ .model_response = .{
            .ticket = e1[1].model.ticket,
            .value = .{ .calls = &.{.{ .name = "edit", .arguments = "{\"path\":\"f\",\"version\":\"" ++ fv ++ "\",\"old\":\"a\",\"new\":\"b\"}" }} },
        } } } }, .none);
        edit_ticket = e2[0].tool.ticket;
        // Simulate crash AFTER tool_intent committed and BEFORE tool_result recorded!
    }

    var j2 = try Journal.open(gpa, io, tmp.dir, tid);
    defer j2.deinit(gpa);
    var restored = try j2.restore(gpa, opts);
    defer restored.deinit();
    try testing.expectEqual(core.Status.waiting, restored.status());
    const resumed = try restored.resumePending();
    try testing.expectEqual(1, resumed.len);
    try testing.expect(resumed[0] == .tool);
    try testing.expect(resumed[0].tool.reconcile);
    try testing.expectEqual(edit_ticket, resumed[0].tool.ticket);
}

/// Give each distinct ancestor citation a local event before the inherited
/// messages. Citations preserve attribution without exposing omitted history.
fn remapSummary(a: Allocator, t: *const core.Thread, refs: *std.ArrayList(u64)) ![]const u8 {
    const Summary = @import("context.zig").Summary;
    const state = t.context_state;
    if (state.summary.len == 0) return "";
    const parsed = try Summary.parseBounded(a, state.summary, t.history_ids.upper(state.through_seq));
    defer parsed.deinit();
    var mapped = parsed.value;
    var ids_by_source: std.AutoHashMapUnmanaged(u64, u64) = .empty;
    inline for (@typeInfo(Summary).@"struct".field_names) |field| {
        const entries = try a.dupe(Summary.Entry, @field(parsed.value, field));
        for (entries) |*entry| {
            const sources = try a.dupe(u64, entry.sources);
            for (sources) |*ref| {
                for (state.pins) |pin| if (t.history_ids.id(pin) == ref.*) return error.InvalidSource;
                const indexed = try ids_by_source.getOrPut(a, ref.*);
                if (!indexed.found_existing) {
                    try refs.append(a, ref.*);
                    indexed.value_ptr.* = 1 + refs.items.len;
                }
                ref.* = indexed.value_ptr.*;
            }
            entry.sources = sources;
        }
        @field(mapped, field) = entries;
    }
    return std.json.Stringify.valueAlloc(a, mapped, .{});
}
