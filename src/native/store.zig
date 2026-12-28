//! One writer per Thread. All I/O runs in the host, outside Thread.step.
const std = @import("std");
const ids = @import("../ids.zig");
const storage = @import("../storage.zig");
const codec = storage.codec;
const Io = std.Io;
const Dir = Io.Dir;
const Allocator = std.mem.Allocator;

fn syncDir(dir: Dir, io: Io) !void {
    const f: Io.File = .{ .handle = dir.handle, .flags = .{ .nonblocking = false } };
    try f.sync(io);
}

fn name(buf: *[32]u8, n: u32) []const u8 {
    return std.fmt.bufPrint(buf, "{d:0>6}.jsonl", .{n}) catch unreachable;
}

fn digest(bytes: []const u8) [32]u8 {
    var sum: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(bytes, &sum, .{});
    return sum;
}

fn positionEqual(a: ?storage.Position, b: ?storage.Position) bool {
    return std.meta.eql(a, b);
}

pub const DiskStore = struct {
    id: ids.ThreadId,
    io: Io,
    dir: Dir,
    history: Dir,
    lock: Io.File,
    head: ?[32]u8 = null,
    // Only this lock holder may clean up its own interrupted first creation.
    first_write: ?[32]u8 = null,
    /// Single-shot fault injection for tests of the two publication boundaries.
    interrupt: ?enum { after_history, after_rename } = null,

    pub fn open(io: Io, parent: Dir, id: ids.ThreadId) !DiskStore {
        _ = try ids.ThreadId.parse(&id.hex());
        const dir = try parent.createDirPathOpen(io, &id.hex(), .{ .open_options = .{ .iterate = true, .follow_symlinks = false } });
        errdefer dir.close(io);
        const lock = dir.createFile(io, "writer.lock", .{ .read = true, .truncate = false, .lock = .exclusive, .lock_nonblocking = true }) catch |err| switch (err) {
            error.WouldBlock => return error.WriterBusy,
            else => return err,
        };
        errdefer lock.close(io);
        const history = try dir.createDirPathOpen(io, "history", .{ .open_options = .{ .iterate = true, .follow_symlinks = false } });
        errdefer history.close(io);
        try syncDir(dir, io);
        const parent_handle = try parent.openDir(io, ".", .{ .iterate = true });
        defer parent_handle.close(io);
        try syncDir(parent_handle, io);
        return .{ .id = id, .io = io, .dir = dir, .history = history, .lock = lock };
    }

    pub fn deinit(self: *DiskStore) void {
        self.history.close(self.io);
        self.lock.close(self.io);
        self.dir.close(self.io);
        self.* = undefined;
    }

    fn checkWriter(self: *DiskStore) !void {
        const named = try self.dir.statFile(self.io, "writer.lock", .{ .follow_symlinks = false });
        const held = try self.lock.stat(self.io);
        if (named.kind != .file or named.inode != held.inode or held.nlink != 1) return error.StaleWriter;
        if (self.dir.openFile(self.io, "writer.lock", .{ .lock = .shared, .lock_nonblocking = true, .follow_symlinks = false })) |probe| {
            probe.close(self.io);
            return error.StaleWriter;
        } else |err| if (err != error.WouldBlock) return err;
    }

    const Current = struct { bytes: []const u8, position: storage.Position, compaction: ?storage.Location };

    fn current(self: *DiskStore, arena: Allocator) !?Current {
        const file = self.dir.openFile(self.io, "state.json", .{ .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound => return null,
            else => return err,
        };
        defer file.close(self.io);
        const len = try file.length(self.io);
        if (len == 0 or len > codec.max_state) return error.Corrupt;
        const bytes = try arena.alloc(u8, @intCast(len));
        if (try file.readPositionalAll(self.io, bytes, 0) != len) return error.Corrupt;
        const state = try codec.decodeState(arena, bytes);
        if (state.id != self.id) return error.WrongThread;
        return .{ .bytes = bytes, .position = state.position, .compaction = state.compaction };
    }

    fn checkBase(self: *DiskStore, old: ?Current, expected: ?storage.Position) !void {
        if (!positionEqual(if (old) |o| o.position else null, expected)) return error.Conflict;
        const hash: ?[32]u8 = if (old) |o| digest(o.bytes) else null;
        if (!std.meta.eql(hash, self.head)) return error.Conflict;
    }

    fn segment(self: *DiskStore, number: u32, writable: bool) !Io.File {
        var buf: [32]u8 = undefined;
        const file = try self.history.openFile(self.io, name(&buf, number), .{
            .mode = if (writable) .read_write else .read_only,
            .follow_symlinks = false,
        });
        errdefer file.close(self.io);
        const stat = try file.stat(self.io);
        if (stat.kind != .file or stat.nlink != 1) return error.Corrupt;
        return file;
    }

    fn verify(self: *DiskStore, arena: Allocator, old: ?Current, c: storage.Commit) !storage.Loaded {
        if (c.id != self.id) return error.WrongThread;
        if (old) |published| {
            if (positionEqual(published.position, c.position)) {
                if (!std.mem.eql(u8, published.bytes, c.state)) return error.Conflict;
                const file = try self.segment(c.position.segment, true);
                defer file.close(self.io);
                if (try file.length(self.io) < c.position.offset) return error.Corrupt;
                const actual = try arena.alloc(u8, c.history.len);
                if (try file.readPositionalAll(self.io, actual, c.start()) != actual.len or
                    !std.mem.eql(u8, actual, c.history)) return error.Conflict;
                try file.sync(self.io);
                try syncDir(self.history, self.io);
                try syncDir(self.dir, self.io);
                try self.checkWriter();
                self.head = digest(c.state);
                return .{ .ticket = c.ticket, .result = .{ .verified = c.receipt() } };
            }
        }
        try self.checkBase(old, c.expected);
        return .{ .ticket = c.ticket, .result = .unpublished };
    }

    /// Returned bytes belong to the caller's arena. Never inspect an
    /// unreferenced segment or a line beyond the published offset.
    fn windowStart(self: *DiskStore, arena: Allocator, published: Current) !storage.Location {
        const pointer = published.compaction orelse return .{};
        const file = try self.segment(pointer.segment, false);
        defer file.close(self.io);
        const length = if (pointer.segment == published.position.segment) published.position.offset else try file.length(self.io);
        if (pointer.offset >= length or length > codec.max_segment) return error.Corrupt;
        try self.checkBoundary(file, pointer.offset);
        const data = try arena.alloc(u8, @intCast(@min(codec.max_line, length - pointer.offset)));
        var used: usize = 0;
        while (used < data.len) {
            const chunk = data[used..][0..@min(4096, data.len - used)];
            if (try file.readPositionalAll(self.io, chunk, pointer.offset + used) != chunk.len) return error.Corrupt;
            if (std.mem.findScalar(u8, chunk, '\n')) |end| {
                const row = try codec.decodeLine(arena, data[0 .. used + end]);
                if (row.data != .compaction or pointer.before(row.data.compaction.from)) return error.Corrupt;
                return row.data.compaction.from;
            }
            used += chunk.len;
        }
        return error.Corrupt;
    }

    fn checkBoundary(self: *DiskStore, file: Io.File, offset: u64) !void {
        var prev: [1]u8 = undefined;
        if (offset != 0 and (try file.readPositionalAll(self.io, &prev, offset - 1) != 1 or prev[0] != '\n')) return error.Corrupt;
    }

    // Request IDs are rare. Scan only on a cache miss, never at startup.
    fn lookup(self: *DiskStore, a: Allocator, q: storage.Lookup) !?[]const u8 {
        if (q.before.segment == 0 or q.before.segment > q.position.segment or q.before.offset > codec.max_segment or
            q.key.len == 0 or q.key.len > 1024) return error.InvalidLookup;
        const escaped = try std.json.Stringify.valueAlloc(a, q.key, .{});
        const needle = try std.mem.concat(a, u8, &.{ "\"requestId\":", escaped });
        const buf = try a.alloc(u8, codec.max_segment);
        defer a.free(buf);
        for (1..@as(usize, q.before.segment) + 1) |n| {
            const file = try self.segment(@intCast(n), false);
            defer file.close(self.io);
            const limit = if (n == q.before.segment) q.before.offset else try file.length(self.io);
            if (limit > buf.len) return error.Corrupt;
            const data = buf[0..@intCast(limit)];
            if (try file.readPositionalAll(self.io, data, 0) != limit or (limit > 0 and data[data.len - 1] != '\n')) return error.Corrupt;
            var lines = std.mem.splitScalar(u8, data, '\n');
            while (lines.next()) |line| {
                if (std.mem.find(u8, line, needle) == null) continue;
                const row = try codec.decodeLine(a, line);
                if (row.request_id) |key| if (std.mem.eql(u8, key, q.key)) return try a.dupe(u8, line);
            }
        }
        return null;
    }

    pub fn load(self: *DiskStore, arena: Allocator, request: storage.Load) !storage.Loaded {
        if (request.id != self.id) return error.WrongThread;
        try self.checkWriter();
        const old = try self.current(arena);
        if (request.verify) |c| {
            if (!std.meta.eql(request.ticket, c.ticket) or c.history.len > codec.max_segment) return error.InvalidCommit;
            return self.verify(arena, old, c);
        }
        const published = old orelse return error.NotFound;
        if (request.lookup) |q| {
            try self.checkBase(old, q.position);
            if (published.compaction == null or published.compaction.?.before(q.before)) return error.InvalidLookup;
            return .{ .ticket = request.ticket, .result = .{ .lookup = try self.lookup(arena, q) } };
        }
        const pos = published.position;
        const start = try self.windowStart(arena, published);
        const segments = try arena.alloc([]const u8, pos.segment - start.segment + 1);
        var remaining: usize = codec.max_history;
        for (segments, start.segment..) |*dest, n| {
            const file = try self.segment(@intCast(n), false);
            defer file.close(self.io);
            const length = try file.length(self.io);
            const end = if (n == pos.segment) pos.offset else length;
            const offset: u64 = if (n == start.segment) start.offset else 0;
            if (end == 0 or end > length or end > codec.max_segment or offset > end) return error.Corrupt;
            try self.checkBoundary(file, offset);
            const bytes = end - offset;
            if (bytes > remaining) return error.HistoryLimit;
            remaining -= @intCast(bytes);
            const data = try arena.alloc(u8, @intCast(bytes));
            if (bytes != 0 and (try file.readPositionalAll(self.io, data, offset) != bytes or data[data.len - 1] != '\n')) return error.Corrupt;
            dest.* = data;
        }
        try self.checkWriter();
        self.head = digest(published.bytes);
        return .{ .ticket = request.ticket, .result = .{ .snapshot = .{ .state = published.bytes, .segments = segments, .start = start } } };
    }

    pub fn commit(self: *DiskStore, arena: Allocator, c: storage.Commit) !storage.Receipt {
        if (c.id != self.id) return error.WrongThread;
        try self.checkWriter();
        const old = try self.current(arena);
        try self.checkBase(old, c.expected);
        const candidate = try codec.decodeState(arena, c.state);
        const base = c.expected orelse storage.Position{};
        if ((old == null and c.history.len == 0) or candidate.id != self.id or !positionEqual(candidate.position, c.position) or
            try std.math.add(u64, base.revision, 1) != c.position.revision or
            c.history.len > codec.max_segment or (c.history.len != 0 and c.history[c.history.len - 1] != '\n')) return error.InvalidCommit;
        const roll = base.offset != 0 and base.offset + c.history.len > codec.max_segment;
        if (c.position.segment != base.segment + @as(u32, @intFromBool(roll)) or
            c.position.offset != c.start() + c.history.len) return error.InvalidCommit;

        // A failed append can leave even a complete JSON line past the cut.
        // Trim it before appending or sealing the previous file.
        if (old != null) {
            const prior = try self.segment(base.segment, true);
            defer prior.close(self.io);
            const len = try prior.length(self.io);
            if (len < base.offset) return error.Corrupt;
            if (len > base.offset) {
                try prior.setLength(self.io, base.offset);
                try prior.sync(self.io);
            }
        }
        if (c.history.len != 0) {
            var buf: [32]u8 = undefined;
            const target = name(&buf, c.position.segment);
            if (c.start() == 0) {
                if (old == null) {
                    if (self.first_write) |prior| {
                        if (!std.meta.eql(prior, digest(c.history))) return error.Conflict;
                    } else {
                        // Without a published state we cannot tell abandoned
                        // data from a thread whose state was accidentally lost.
                        var it = self.history.iterate();
                        if (try it.next(self.io) != null) return error.MissingState;
                    }
                }
                if (old != null or self.first_write != null)
                    self.history.deleteFile(self.io, target) catch |err| if (err != error.FileNotFound) return err;
            }
            const file = if (c.start() == 0)
                try self.history.createFile(self.io, target, .{ .exclusive = true })
            else
                try self.segment(c.position.segment, true);
            defer file.close(self.io);
            if (old == null) self.first_write = digest(c.history);
            try file.writePositionalAll(self.io, c.history, c.start());
            try file.sync(self.io);
            try syncDir(self.history, self.io);
        }
        if (self.interrupt == .after_history) {
            self.interrupt = null;
            return error.OutcomeUnknown;
        }
        self.dir.deleteFile(self.io, "state.tmp") catch |err| if (err != error.FileNotFound) return err;
        const file = try self.dir.createFile(self.io, "state.tmp", .{ .exclusive = true });
        defer file.close(self.io);
        try file.writePositionalAll(self.io, c.state, 0);
        try file.sync(self.io);
        try self.checkWriter();
        try self.dir.rename("state.tmp", self.dir, "state.json", self.io);
        if (self.interrupt == .after_rename) {
            self.interrupt = null;
            return error.OutcomeUnknown;
        }
        try syncDir(self.dir, self.io);
        try self.checkWriter();
        self.head = digest(c.state);
        return c.receipt();
    }
};
