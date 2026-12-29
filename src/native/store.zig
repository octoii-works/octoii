//! One writer per Thread. All I/O runs in the host, outside Thread.step.
const std = @import("std");
const ids = @import("../ids.zig");
const storage = @import("../storage.zig");
const codec = storage.codec;
const files = @import("attachments.zig");
const Io = std.Io;
const Dir = Io.Dir;
const Allocator = std.mem.Allocator;

const syncDir = files.syncDir;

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
    retiring: ?struct { head: [32]u8, blob: ?storage.Blob, log: ?Cursor } = null,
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

    const Cursor = struct {
        parent: ids.CallId,
        offset: usize,
        fn of(state: storage.State) ?Cursor {
            const ex = state.execution orelse return null;
            const f = ex.tool orelse return null;
            const script = f.script orelse return null;
            return .{ .parent = f.ticket.id, .offset = script.offset };
        }
        fn filename(c: Cursor, buf: *[32]u8) []const u8 {
            return std.fmt.bufPrint(buf, "{d}.jsonl", .{@backingInt(c.parent)}) catch unreachable;
        }
    };
    const Current = struct { log: ?Cursor, code_store: ?storage.Blob, bytes: []const u8, position: storage.Position, compaction: ?storage.Location };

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
        return .{ .log = Cursor.of(state), .code_store = state.code_store, .bytes = bytes, .position = state.position, .compaction = state.compaction };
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

    fn readLog(self: *DiskStore, a: Allocator, cursor: Cursor) ![]const u8 {
        if (cursor.offset == 0 or cursor.offset > @import("../codemode/log.zig").limit) return error.Corrupt;
        const dir = try self.dir.openDir(self.io, "executions", .{ .follow_symlinks = false });
        defer dir.close(self.io);
        var buf: [32]u8 = undefined;
        const file = try dir.openFile(self.io, cursor.filename(&buf), .{ .follow_symlinks = false });
        defer file.close(self.io);
        if (try file.length(self.io) < cursor.offset) return error.Corrupt;
        const bytes = try a.alloc(u8, cursor.offset);
        if (try file.readPositionalAll(self.io, bytes, 0) != bytes.len or bytes[bytes.len - 1] != '\n') return error.Corrupt;
        return bytes;
    }

    fn appendLog(self: *DiskStore, prior: ?Cursor, next: ?Cursor, append: ?storage.Append) !void {
        const entry = append orelse {
            if (next != null and !std.meta.eql(prior, next)) return error.InvalidCommit;
            return;
        };
        const cursor = next orelse return error.InvalidCommit;
        const start = if (prior != null and prior.?.parent == entry.parent) prior.?.offset else 0;
        if (entry.parent != cursor.parent or start != entry.offset or cursor.offset > @import("../codemode/log.zig").limit or
            start >= cursor.offset or cursor.offset - start != entry.bytes.len or entry.bytes[entry.bytes.len - 1] != '\n') return error.InvalidCommit;
        const dir = try self.dir.createDirPathOpen(self.io, "executions", .{ .open_options = .{ .follow_symlinks = false } });
        defer dir.close(self.io);
        var buf: [32]u8 = undefined;
        const path = cursor.filename(&buf);
        if (start == 0) dir.deleteFile(self.io, path) catch |err| if (err != error.FileNotFound) return err;
        const file = if (start == 0) try dir.createFile(self.io, path, .{ .exclusive = true }) else try dir.openFile(self.io, path, .{ .mode = .read_write, .follow_symlinks = false });
        defer file.close(self.io);
        const stat = try file.stat(self.io);
        if (stat.kind != .file or stat.nlink != 1 or stat.size < start) return error.Corrupt;
        if (stat.size != start) try file.setLength(self.io, start);
        try file.writePositionalAll(self.io, entry.bytes, start);
        try file.sync(self.io);
        try syncDir(dir, self.io);
        try syncDir(self.dir, self.io);
    }

    fn retireLog(self: *DiskStore, prior: Cursor) void {
        const dir = self.dir.openDir(self.io, "executions", .{ .follow_symlinks = false }) catch return;
        defer dir.close(self.io);
        var buf: [32]u8 = undefined;
        dir.deleteFile(self.io, prior.filename(&buf)) catch return;
    }

    fn readBlob(self: *DiskStore, a: Allocator, ref: storage.Blob) ![]const u8 {
        const file = try self.dir.openFile(self.io, &std.fmt.bytesToHex(ref.digest, .lower), .{ .follow_symlinks = false });
        defer file.close(self.io);
        if (try file.length(self.io) != ref.size) return error.Corrupt;
        const data = try a.alloc(u8, ref.size);
        if (try file.readPositionalAll(self.io, data, 0) != data.len or !std.meta.eql(digest(data), ref.digest)) return error.Corrupt;
        return data;
    }

    fn publishBlob(self: *DiskStore, a: Allocator, ref: storage.Blob, data: []const u8) !void {
        if (data.len != ref.size or !std.meta.eql(digest(data), ref.digest)) return error.InvalidCommit;
        if (self.readBlob(a, ref)) |prior| {
            if (!std.mem.eql(u8, prior, data)) return error.Conflict;
            return;
        } else |err| if (err != error.FileNotFound) return err;
        self.dir.deleteFile(self.io, "blob.tmp") catch |err| if (err != error.FileNotFound) return err;
        const file = try self.dir.createFile(self.io, "blob.tmp", .{ .exclusive = true });
        defer file.close(self.io);
        try file.writePositionalAll(self.io, data, 0);
        try file.sync(self.io);
        try self.dir.rename("blob.tmp", self.dir, &std.fmt.bytesToHex(ref.digest, .lower), self.io);
        try syncDir(self.dir, self.io);
    }

    /// Supply this directory only when the execution environment can read it.
    pub fn outputDirectory(self: *DiskStore, a: Allocator) ![]const u8 {
        const dir = try self.dir.createDirPathOpen(self.io, "outputs", .{ .open_options = .{ .follow_symlinks = false } });
        defer dir.close(self.io);
        return dir.realPathFileAlloc(self.io, ".", a);
    }

    pub fn readAttachment(self: *DiskStore, a: Allocator, kind: storage.Attachment.Kind, hex: []const u8) ![]const u8 {
        if (hex.len != 64) return error.InvalidDigest;
        for (hex) |ch| if (!std.ascii.isHex(ch) or std.ascii.isUpper(ch)) return error.InvalidDigest;
        const dir = try self.dir.openDir(self.io, storage.Attachment.directory(kind), .{ .follow_symlinks = false });
        defer dir.close(self.io);
        const file = try dir.openFile(self.io, hex, .{ .follow_symlinks = false, .lock = .shared, .lock_nonblocking = true });
        defer file.close(self.io);
        const stat = try file.stat(self.io);
        if (stat.kind != .file or stat.nlink != 1 or stat.size > 16 * 1024 * 1024) return error.Corrupt;
        const bytes = try a.alloc(u8, @intCast(stat.size));
        if (try file.readPositionalAll(self.io, bytes, 0) != bytes.len or !std.mem.eql(u8, hex, &std.fmt.bytesToHex(digest(bytes), .lower))) return error.Corrupt;
        return bytes;
    }

    /// Explicit maintenance only. Walk committed rows, including the active
    /// suffix, before unlinking anything. Unreferenced files are not evidence.
    pub fn collectOutputs(self: *DiskStore, gpa: Allocator, position: storage.Position, timestamp: u64) !usize {
        try self.checkWriter();
        if (self.retiring != null) return error.Busy;
        var arena = std.heap.ArenaAllocator.init(gpa);
        defer arena.deinit();
        const a = arena.allocator();
        const published = try self.current(a) orelse return 0;
        try self.checkBase(published, position);
        const state = try codec.decodeState(a, published.bytes);
        if (state.execution != null or state.summary != null or state.preparation != null) return error.Busy;
        const from = try self.windowStart(a, published);
        if (std.meta.eql(from, storage.Location{})) return 0;
        const dir = try self.dir.openDir(self.io, "outputs", .{ .follow_symlinks = false });
        defer dir.close(self.io);
        const root = try dir.realPathFileAlloc(self.io, ".", a);
        const store = if (state.code_store) |ref| try self.readBlob(a, ref) else "";
        var candidates: files.Candidates = .empty;
        defer candidates.deinit(gpa);
        const buffer = try gpa.alloc(u8, codec.max_segment);
        defer gpa.free(buffer);
        var row_arena = std.heap.ArenaAllocator.init(gpa);
        defer row_arena.deinit();
        const scratch = row_arena.allocator();
        for (1..position.segment + 1) |n| {
            const file = try self.segment(@intCast(n), false);
            defer file.close(self.io);
            const end = if (n == position.segment) position.offset else try file.length(self.io);
            if (end == 0 or end > buffer.len or (n == from.segment and from.offset > end)) return error.Corrupt;
            if (n == from.segment) try self.checkBoundary(file, from.offset);
            const data = buffer[0..@intCast(end)];
            if (try file.readPositionalAll(self.io, data, 0) != end or data[data.len - 1] != '\n') return error.Corrupt;
            var lines = std.mem.splitScalar(u8, data[0 .. data.len - 1], '\n');
            while (lines.next()) |line| {
                defer _ = row_arena.reset(.{ .retain_with_limit = 128 * 1024 });
                const loc: storage.Location = .{ .segment = @intCast(n), .offset = @intFromPtr(line.ptr) - @intFromPtr(data.ptr) };
                if (!loc.before(from)) files.pinMentions(&candidates, line);
                const row = try codec.decodeLine(scratch, line);
                if (row.data != .message or row.data.message != .tool_result) continue;
                const ref = try storage.outputs.managed(row.data.message.tool_result) orelse continue;
                try storage.outputs.checkPath(scratch, ref, root);
                var buf: [64]u8 = undefined;
                const key = ref.file.filename(&buf);
                const keep = !loc.before(from) or ref.expires == null or ref.expires.? > timestamp;
                if (candidates.getPtr(key)) |prior| {
                    if (!std.meta.eql(prior.file, ref.file)) return error.Corrupt;
                    prior.keep = prior.keep or keep;
                } else {
                    if (candidates.count() >= codec.max_rows) return error.HistoryLimit;
                    try candidates.put(gpa, try a.dupe(u8, key), .{ .file = ref.file, .keep = keep });
                }
            }
        }
        try self.checkWriter();
        try self.checkBase(try self.current(a), position);
        var total: usize = 0;
        files.pinMentions(&candidates, store);
        var it = candidates.iterator();
        while (it.next()) |entry| {
            const key = entry.key_ptr.*;
            if (entry.value_ptr.keep) continue;
            const file = files.checked(dir, self.io, entry.value_ptr.file, null, true) catch |err| switch (err) {
                error.FileNotFound, error.WouldBlock => continue,
                else => return err,
            };
            defer file.close(self.io);
            try dir.deleteFile(self.io, key);
            total += 1;
        }
        if (total != 0) try syncDir(dir, self.io);
        return total;
    }

    pub fn copyImports(self: *DiskStore, parent: *DiskStore, c: storage.Commit) !void {
        if (c.id != self.id or self.id == parent.id or self.head != null or c.expected != null) return error.InvalidCommit;
        try parent.checkWriter();
        try self.checkWriter();
        if (self.dir.statFile(self.io, "state.json", .{ .follow_symlinks = false })) |_| return error.Conflict else |err| if (err != error.FileNotFound) return err;
        try files.copy(parent.dir, parent.io, self.dir, self.io, c.imports);
    }

    pub fn saveImage(self: *DiskStore, a: Allocator, data: []const u8) !void {
        try self.checkWriter();
        try self.attachments(a, &.{storage.Attachment.init(.image, data)}, true);
    }

    fn attachments(self: *DiskStore, a: Allocator, items: []const storage.Attachment, write: bool) !void {
        var left: usize = 16 * 1024 * 1024;
        for (items) |item| {
            if (item.bytes.len > left or !std.meta.eql(digest(item.bytes), item.digest)) return error.InvalidCommit;
            left -= item.bytes.len;
            const hex = std.fmt.bytesToHex(item.digest, .lower);
            const folder = storage.Attachment.directory(item.kind);
            const dir = if (write) try self.dir.createDirPathOpen(self.io, folder, .{ .open_options = .{ .follow_symlinks = false } }) else try self.dir.openDir(self.io, folder, .{ .follow_symlinks = false });
            defer dir.close(self.io);
            if (item.path) |path| {
                const root = try dir.realPathFileAlloc(self.io, ".", a);
                if (!std.mem.eql(u8, path, try std.fs.path.join(a, &.{ root, &hex }))) return error.InvalidPath;
            }
            if (self.readAttachment(a, item.kind, &hex)) |prior| {
                if (!std.mem.eql(u8, prior, item.bytes)) return error.Conflict;
            } else |err| {
                if (!write or err != error.FileNotFound) return err;
                var nonce: [16]u8 = undefined;
                self.io.random(&nonce);
                const tmp = std.fmt.bytesToHex(nonce, .lower) ++ ".tmp";
                const file = try dir.createFile(self.io, tmp, .{ .exclusive = true, .permissions = .fromMode(0o600) });
                defer file.close(self.io);
                errdefer dir.deleteFile(self.io, tmp) catch {};
                try file.writePositionalAll(self.io, item.bytes, 0);
                try file.sync(self.io);
                try dir.renamePreserve(tmp, dir, &hex, self.io);
            }
            try syncDir(dir, self.io);
        }
        if (items.len != 0) try syncDir(self.dir, self.io);
    }

    // Never scan arbitrary digest-like files. Only retire the exact previous
    // Store reference after the replacement state and its directory are synced.
    fn retireConfirmed(self: *DiskStore, a: Allocator) void {
        const old = self.retiring orelse return;
        if (self.head == null or !std.meta.eql(old.head, self.head.?)) return;
        self.retiring = null;
        if (old.log) |cursor| self.retireLog(cursor);
        const ref = old.blob orelse return;
        const hex = std.fmt.bytesToHex(ref.digest, .lower);
        const file = self.dir.openFile(self.io, &hex, .{ .follow_symlinks = false }) catch return;
        defer file.close(self.io);
        const stat = file.stat(self.io) catch return;
        if (stat.kind != .file or stat.nlink != 1 or stat.size != ref.size) return;
        const data = a.alloc(u8, ref.size) catch return;
        defer a.free(data);
        if ((file.readPositionalAll(self.io, data, 0) catch return) != data.len or !std.meta.eql(digest(data), ref.digest)) return;
        const named = self.dir.statFile(self.io, &hex, .{ .follow_symlinks = false }) catch return;
        if (named.kind != .file or named.inode != stat.inode or named.nlink != 1) return;
        self.dir.deleteFile(self.io, &hex) catch return;
    }

    fn verify(self: *DiskStore, arena: Allocator, old: ?Current, c: storage.Commit) !storage.Loaded {
        if (c.id != self.id) return error.WrongThread;
        if (old) |published| {
            if (positionEqual(published.position, c.position)) {
                if (!std.mem.eql(u8, published.bytes, c.state)) return error.Conflict;
                if (c.execution_log) |append| {
                    const cursor = published.log orelse return error.Conflict;
                    const data = try self.readLog(arena, cursor);
                    if (cursor.parent != append.parent or append.offset > data.len or !std.mem.eql(u8, data[append.offset..], append.bytes)) return error.Conflict;
                }
                try files.verify(self.dir, self.io, c.imports);
                try self.attachments(arena, c.attachments, false);
                if (published.code_store) |ref| _ = try self.readBlob(arena, ref);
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
                self.retireConfirmed(arena);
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
            if ((end == 0 and n != 1) or end > length or end > codec.max_segment or offset > end) return error.Corrupt;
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
        return .{ .ticket = request.ticket, .result = .{ .snapshot = .{ .execution_log = if (published.log) |cursor| try self.readLog(arena, cursor) else null, .code_store = if (published.code_store) |ref| try self.readBlob(arena, ref) else null, .state = published.bytes, .segments = segments, .start = start } } };
    }

    pub fn commit(self: *DiskStore, arena: Allocator, c: storage.Commit) !storage.Receipt {
        if (c.id != self.id) return error.WrongThread;
        try self.checkWriter();
        const old = try self.current(arena);
        try self.checkBase(old, c.expected);
        const candidate = try codec.decodeState(arena, c.state);
        const base = c.expected orelse storage.Position{};
        if ((old == null and c.history.len == 0 and candidate.config.revision == 0) or candidate.id != self.id or !positionEqual(candidate.position, c.position) or
            try std.math.add(u64, base.revision, 1) != c.position.revision or
            c.history.len > codec.max_segment or (c.history.len != 0 and c.history[c.history.len - 1] != '\n')) return error.InvalidCommit;
        const roll = base.offset != 0 and base.offset + c.history.len > codec.max_segment;
        if (c.position.segment != base.segment + @as(u32, @intFromBool(roll)) or
            c.position.offset != c.start() + c.history.len) return error.InvalidCommit;

        const prior_log = if (old) |head| head.log else null;
        const next_log = Cursor.of(candidate);
        try files.verify(self.dir, self.io, c.imports);
        try self.attachments(arena, c.attachments, true);
        try self.appendLog(prior_log, next_log, c.execution_log);
        if (c.code_store) |data| {
            try self.publishBlob(arena, candidate.code_store orelse return error.InvalidCommit, data);
        } else if (candidate.code_store != null and (old == null or !std.meta.eql(old.?.code_store, candidate.code_store))) return error.InvalidCommit;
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
        if (c.history.len != 0 or old == null) {
            var buf: [32]u8 = undefined;
            const target = name(&buf, c.position.segment);
            // A preference-only first commit already created an empty segment.
            // Keep that published file in place while appending the first prompt.
            const create = old == null or roll;
            if (create) {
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
            const file = if (create)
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
        self.retiring = .{ .head = digest(c.state), .blob = if (old != null and !std.meta.eql(old.?.code_store, candidate.code_store)) old.?.code_store else null, .log = if (prior_log != null and (next_log == null or prior_log.?.parent != next_log.?.parent)) prior_log else null };
        if (self.interrupt == .after_rename) {
            self.interrupt = null;
            return error.OutcomeUnknown;
        }
        try syncDir(self.dir, self.io);
        try self.checkWriter();
        self.head = digest(c.state);
        self.retireConfirmed(arena);
        return c.receipt();
    }
};
