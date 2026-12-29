//! One writer per Thread. All I/O runs in the host, outside Thread.step.
const std = @import("std");
const ids = @import("../ids.zig");
const storage = @import("../storage.zig");
const codec = storage.codec;
const creation = @import("creation.zig");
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
    // A busy lock probe alone cannot identify the owner after a handoff.
    // Fresh directories use the creation marker until publication.
    writer: ?[16]u8 = null,
    pending: ?creation.Pending = null,
    head: ?[32]u8 = null,
    confirming: bool = false,
    // Only this lock holder may clean up its own interrupted first creation.
    first_write: ?[32]u8 = null,
    staged: u32 = 0,
    /// Single-shot fault injection for tests of the two publication boundaries.
    interrupt: ?enum { after_history, after_rename } = null,

    pub const collectAbandoned = creation.collect;

    /// A fresh Thread stays outside the published namespace until its first receipt.
    pub fn create(io: Io, parent: Dir, id: ids.ThreadId) !DiskStore {
        _ = try ids.ThreadId.parse(&id.hex());
        if (parent.statFile(io, &id.hex(), .{ .follow_symlinks = false })) |_| return error.PathAlreadyExists else |err| if (err != error.FileNotFound) return err;
        try parent.createDir(io, &creation.name(id), .fromMode(0o700));
        errdefer parent.deleteDir(io, &creation.name(id)) catch {};
        const dir = try parent.openDir(io, &creation.name(id), .{ .iterate = true, .follow_symlinks = false });
        return acquire(io, parent, id, dir, true);
    }

    pub fn open(io: Io, parent: Dir, id: ids.ThreadId) !DiskStore {
        _ = try ids.ThreadId.parse(&id.hex());
        const dir = parent.openDir(io, &id.hex(), .{ .iterate = true, .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound => blk: {
                if (parent.statFile(io, &creation.name(id), .{ .follow_symlinks = false })) |_| return error.WriterBusy else |e| if (e != error.FileNotFound) return e;
                break :blk try parent.createDirPathOpen(io, &id.hex(), .{ .open_options = .{ .iterate = true, .follow_symlinks = false } });
            },
            else => return err,
        };
        return acquire(io, parent, id, dir, false);
    }

    fn acquire(io: Io, parent: Dir, id: ids.ThreadId, dir: Dir, fresh: bool) !DiskStore {
        errdefer dir.close(io);
        const lock = dir.createFile(io, "writer.lock", .{ .read = true, .truncate = false, .exclusive = fresh, .lock = .exclusive, .lock_nonblocking = true }) catch |err| switch (err) {
            error.WouldBlock => return error.WriterBusy,
            else => return err,
        };
        errdefer lock.close(io);
        var writer: ?[16]u8 = null;
        if (fresh) {
            try creation.mark(io, lock, id);
        } else {
            try creation.regular(io, dir, "writer.lock", lock);
            var nonce: [16]u8 = undefined;
            io.random(&nonce);
            try lock.writePositionalAll(io, &nonce, 0);
            writer = nonce;
        }
        const history = try dir.createDirPathOpen(io, "history", .{ .open_options = .{ .iterate = true, .follow_symlinks = false } });
        errdefer history.close(io);
        try syncDir(dir, io);
        const parent_handle = try parent.openDir(io, ".", .{ .iterate = true });
        errdefer parent_handle.close(io);
        try syncDir(parent_handle, io);
        if (!fresh) parent_handle.close(io);
        return .{ .id = id, .io = io, .dir = dir, .history = history, .lock = lock, .writer = writer, .pending = if (fresh) .{ .parent = parent_handle } else null };
    }

    pub fn deinit(self: *DiskStore) void {
        self.history.close(self.io);
        if (self.pending) |pending| {
            if (!pending.renamed) creation.discard(self.io, pending.parent, self.dir, self.lock, self.id) catch {};
            pending.parent.close(self.io);
        }
        self.lock.close(self.io);
        self.dir.close(self.io);
        self.* = undefined;
    }

    fn publishCreation(self: *DiskStore) !void {
        const pending = if (self.pending) |*p| p else return;
        try pending.publish(self.io, self.dir, self.id);
        self.lock.setLength(self.io, 0) catch {};
        pending.parent.close(self.io);
        self.pending = null;
    }

    fn checkWriter(self: *DiskStore) !void {
        const named = try self.dir.statFile(self.io, "writer.lock", .{ .follow_symlinks = false });
        const held = try self.lock.stat(self.io);
        if (named.kind != .file or named.inode != held.inode or held.nlink != 1) return error.StaleWriter;
        if (self.writer) |writer| {
            var actual: [16]u8 = undefined;
            if (try self.lock.readPositionalAll(self.io, &actual, 0) != actual.len or
                !std.mem.eql(u8, &writer, &actual)) return error.StaleWriter;
        } else if (self.pending == null and held.size != 0) return error.StaleWriter;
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
    const Current = struct { log: ?Cursor, bytes: []const u8, state: *const storage.State };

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
        const state = try arena.create(storage.State);
        state.* = try codec.decodeState(arena, bytes);
        if (state.id != self.id) return error.WrongThread;
        return .{ .log = Cursor.of(state.*), .bytes = bytes, .state = state };
    }

    fn checkBase(self: *DiskStore, old: ?Current, expected: ?storage.Position) !void {
        if (!positionEqual(if (old) |o| o.state.position else null, expected)) return error.Conflict;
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
        const file = try dir.openFile(self.io, cursor.filename(&buf), .{ .follow_symlinks = false, .lock = .shared, .lock_nonblocking = true });
        defer file.close(self.io);
        const stat = try file.stat(self.io);
        if (stat.kind != .file or stat.nlink != 1 or stat.size < cursor.offset) return error.Corrupt;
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
        if (start == 0) {
            var tmp = try dir.createFileAtomic(self.io, path, .{ .permissions = .fromMode(0o600) });
            defer tmp.deinit(self.io);
            try tmp.file.writePositionalAll(self.io, entry.bytes, 0);
            try tmp.file.sync(self.io);
            tmp.link(self.io) catch |err| switch (err) {
                error.PathAlreadyExists => {
                    // A retry can reuse the exact candidate. Never overwrite
                    // a different log just because its call ID matches.
                    var sum: [32]u8 = undefined;
                    const prior_file = try files.inspect(dir, self.io, path, entry.bytes.len, null, false, &sum);
                    defer prior_file.close(self.io);
                    if (!std.meta.eql(sum, digest(entry.bytes))) return error.Conflict;
                },
                else => return err,
            };
        } else {
            const file = try dir.openFile(self.io, path, .{ .mode = .read_write, .follow_symlinks = false, .lock = .exclusive, .lock_nonblocking = true });
            defer file.close(self.io);
            const stat = try file.stat(self.io);
            if (stat.kind != .file or stat.nlink != 1 or stat.size < start) return error.Corrupt;
            if (stat.size != start) try file.setLength(self.io, start);
            try file.writePositionalAll(self.io, entry.bytes, start);
            try file.sync(self.io);
        }
        try syncDir(dir, self.io);
        try syncDir(self.dir, self.io);
    }

    fn readBlob(self: *DiskStore, a: Allocator, ref: storage.Blob) ![]const u8 {
        const file = try self.dir.openFile(self.io, &std.fmt.bytesToHex(ref.digest, .lower), .{ .follow_symlinks = false, .lock = .shared, .lock_nonblocking = true });
        defer file.close(self.io);
        const stat = try file.stat(self.io);
        if (stat.kind != .file or stat.nlink != 1 or stat.size != ref.size) return error.Corrupt;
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
        try self.dir.renamePreserve("blob.tmp", self.dir, &std.fmt.bytesToHex(ref.digest, .lower), self.io);
        try syncDir(self.dir, self.io);
    }

    /// Supply this directory only when the execution environment can read it.
    pub fn outputDirectory(self: *DiskStore, a: Allocator) ![]const u8 {
        const dir = try self.dir.createDirPathOpen(self.io, "outputs", .{ .open_options = .{ .follow_symlinks = false } });
        defer dir.close(self.io);
        if (self.pending) |pending| {
            const base = try pending.parent.realPathFileAlloc(self.io, ".", a);
            defer a.free(base);
            return std.fs.path.join(a, &.{ base, &self.id.hex(), "outputs" });
        }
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

    fn track(candidates: *files.Candidates, gpa: Allocator, a: Allocator, scratch: Allocator, ref: storage.outputs.Managed, root: []const u8, active: bool, timestamp: u64) !void {
        try storage.outputs.checkPath(scratch, ref, root);
        var buf: [64]u8 = undefined;
        const key = ref.file.filename(&buf);
        const keep = active or ref.expires == null or ref.expires.? > timestamp;
        if (candidates.getPtr(key)) |prior| {
            if (!std.meta.eql(prior.file, ref.file)) return error.Corrupt;
            prior.keep = prior.keep or keep;
        } else {
            if (candidates.count() >= codec.max_rows) return error.HistoryLimit;
            try candidates.put(gpa, try a.dupe(u8, key), .{ .file = ref.file, .keep = keep });
        }
    }

    /// Explicit maintenance only. Walk committed rows, including the active
    /// suffix, before unlinking anything. Unreferenced files are not evidence.
    pub fn collectOutputs(self: *DiskStore, gpa: Allocator, position: storage.Position, timestamp: u64) !usize {
        try self.checkWriter();
        if (self.confirming) return error.Busy;
        var arena = std.heap.ArenaAllocator.init(gpa);
        defer arena.deinit();
        const a = arena.allocator();
        const published = try self.current(a) orelse return 0;
        try self.checkBase(published, position);
        const state = published.state;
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
                const result = row.data.message.tool_result;
                if (try storage.outputs.managed(result)) |ref|
                    try track(&candidates, gpa, a, scratch, ref, root, !loc.before(from), timestamp);
                for (try storage.outputs.nested(result)) |meta| {
                    if (try storage.outputs.shellRef(meta)) |ref|
                        try track(&candidates, gpa, a, scratch, ref, root, !loc.before(from), timestamp);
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
            try files.expire(dir, self.io, key);
            total += 1;
        }
        if (total != 0) try syncDir(dir, self.io);
        return total;
    }

    pub fn streamAttachment(self: *DiskStore, item: storage.outputs.Import, stream: *storage.outputs.Stream) !void {
        try self.checkWriter();
        const dir = try self.dir.openDir(self.io, if (item.kind == .image) "images" else "outputs", .{ .follow_symlinks = false });
        defer dir.close(self.io);
        const file = try files.checked(dir, self.io, item, stream, false);
        file.close(self.io);
    }

    pub fn copyImports(self: *DiskStore, source: anytype, c: storage.Commit) !void {
        if (c.id != self.id or self.head != null or c.expected != null) return error.InvalidCommit;
        if (@TypeOf(source) == *DiskStore) {
            if (self.id == source.id) return error.InvalidCommit;
            try source.checkWriter();
        }
        try self.checkWriter();
        if (self.dir.statFile(self.io, "state.json", .{ .follow_symlinks = false })) |_| return error.Conflict else |err| if (err != error.FileNotFound) return err;
        try files.copy(source, self.dir, self.io, c.imports);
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
            self.attachment(a, item, write) catch |err| {
                if (write and item.kind == .output) switch (err) {
                    error.NoSpaceLeft, error.ReadOnlyFileSystem, error.AccessDenied, error.PermissionDenied, error.NotDir, error.DiskQuota, error.FileTooBig, error.InputOutput => return error.OutputUnavailable,
                    else => {},
                };
                return err;
            };
        }
        if (items.len != 0) try syncDir(self.dir, self.io);
    }

    fn attachment(self: *DiskStore, a: Allocator, item: storage.Attachment, write: bool) !void {
        const hex = std.fmt.bytesToHex(item.digest, .lower);
        const folder = storage.Attachment.directory(item.kind);
        const dir = if (write) try self.dir.createDirPathOpen(self.io, folder, .{ .open_options = .{ .follow_symlinks = false } }) else try self.dir.openDir(self.io, folder, .{ .follow_symlinks = false });
        defer dir.close(self.io);
        if (item.path) |path| {
            const root = if (self.pending != null and item.kind == .output) try self.outputDirectory(a) else try dir.realPathFileAlloc(self.io, ".", a);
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
            if (item.kind == .output) try files.clearExpiry(dir, self.io, &hex);
            try dir.renamePreserve(tmp, dir, &hex, self.io);
        }
        try syncDir(dir, self.io);
    }

    // This is a cleanup hint only. It never participates in state selection.
    const Retirement = struct {
        head: [32]u8,
        blob: ?storage.Blob,
        log: ?struct { parent: ids.CallId, bytes: storage.Blob },
    };

    const Cleanup = struct {
        published: Retirement,
        abandoned: Retirement,
    };

    fn absent(self: *DiskStore, path: []const u8) !bool {
        _ = self.dir.statFile(self.io, path, .{ .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound => return true,
            else => return err,
        };
        return false;
    }

    fn planRetirement(self: *DiskStore, a: Allocator, prior: Current, next: storage.State, head: [32]u8, c: storage.Commit) !bool {
        var plan = Retirement{ .head = head, .blob = if (std.meta.eql(prior.state.code_store, next.code_store)) null else prior.state.code_store, .log = null };
        if (prior.log) |cursor| {
            const live = Cursor.of(next);
            if (live == null or live.?.parent != cursor.parent) {
                const dir = try self.dir.openDir(self.io, "executions", .{ .follow_symlinks = false });
                defer dir.close(self.io);
                var buf: [32]u8 = undefined;
                var sum: [32]u8 = undefined;
                const log = try files.inspect(dir, self.io, cursor.filename(&buf), cursor.offset, null, false, &sum);
                log.close(self.io);
                plan.log = .{ .parent = cursor.parent, .bytes = .{ .size = cursor.offset, .digest = sum } };
            }
        }
        // Authorize rollback only for new names. Shared history attachments
        // are intentionally excluded, even when the candidate supplies bytes.
        var abandoned = Retirement{ .head = self.head orelse return error.Conflict, .blob = null, .log = null };
        if (c.code_store != null) {
            const ref = next.code_store orelse return error.InvalidCommit;
            if (try self.absent(&std.fmt.bytesToHex(ref.digest, .lower))) abandoned.blob = ref;
        }
        if (c.execution_log) |log| if (log.offset == 0) {
            const cursor = Cursor.of(next) orelse return error.InvalidCommit;
            var buf: [32]u8 = undefined;
            const path = try std.fs.path.join(a, &.{ "executions", cursor.filename(&buf) });
            if (try self.absent(path)) abandoned.log = .{ .parent = cursor.parent, .bytes = .{ .size = log.bytes.len, .digest = digest(log.bytes) } };
        };
        if (plan.log == null and plan.blob == null and abandoned.blob == null and abandoned.log == null) return false;
        const bytes = try std.json.Stringify.valueAlloc(a, Cleanup{ .published = plan, .abandoned = abandoned }, .{});
        var tmp = try self.dir.createFileAtomic(self.io, "retire.json", .{ .permissions = .fromMode(0o600), .replace = true });
        defer tmp.deinit(self.io);
        try tmp.file.writePositionalAll(self.io, bytes, 0);
        try tmp.file.sync(self.io);
        try tmp.replace(self.io);
        try syncDir(self.dir, self.io);
        return true;
    }

    fn removeRetired(self: *DiskStore, dir: Dir, path: []const u8, ref: storage.Blob) !void {
        var sum: [32]u8 = undefined;
        const file = files.inspect(dir, self.io, path, ref.size, null, true, &sum) catch |err| switch (err) {
            error.FileNotFound => return,
            else => return err,
        };
        defer file.close(self.io);
        if (!std.meta.eql(sum, ref.digest)) return error.Corrupt;
        try dir.deleteFile(self.io, path);
        try syncDir(dir, self.io);
    }

    fn retireConfirmed(self: *DiskStore, a: Allocator, live: ?storage.Blob, cursor: ?Cursor) !void {
        const head = self.head orelse return;
        const file = try self.dir.openFile(self.io, "retire.json", .{ .follow_symlinks = false, .lock = .exclusive, .lock_nonblocking = true });
        defer file.close(self.io);
        const stat = try file.stat(self.io);
        if (stat.kind != .file or stat.nlink != 1 or stat.size > 2048) return error.Corrupt;
        var buf: [2048]u8 = undefined;
        const bytes = buf[0..@intCast(stat.size)];
        if (try file.readPositionalAll(self.io, bytes, 0) != bytes.len) return error.Corrupt;
        const cleanup = try std.json.parseFromSliceLeaky(Cleanup, a, bytes, .{});
        const plan = if (std.meta.eql(head, cleanup.published.head)) cleanup.published else if (std.meta.eql(head, cleanup.abandoned.head)) cleanup.abandoned else return;
        try self.checkWriter();
        try syncDir(self.dir, self.io);
        if (plan.blob) |ref| {
            if (live != null and std.meta.eql(live.?.digest, ref.digest)) return error.Conflict;
            try self.removeRetired(self.dir, &std.fmt.bytesToHex(ref.digest, .lower), ref);
        }
        if (plan.log) |old| {
            if (cursor != null and cursor.?.parent == old.parent) return error.Conflict;
            const dir = try self.dir.openDir(self.io, "executions", .{ .follow_symlinks = false });
            defer dir.close(self.io);
            var name_buf: [32]u8 = undefined;
            const prior = Cursor{ .parent = old.parent, .offset = old.bytes.size };
            try self.removeRetired(dir, prior.filename(&name_buf), old.bytes);
        }
        const named = try self.dir.statFile(self.io, "retire.json", .{ .follow_symlinks = false });
        if (named.inode != stat.inode or named.kind != .file or named.nlink != 1) return error.Conflict;
        try self.dir.deleteFile(self.io, "retire.json");
    }

    fn verifyPart(self: *DiskStore, segment_id: u32, part: storage.Blob) !void {
        var buf: [32]u8 = undefined;
        var actual: [32]u8 = undefined;
        const file = try files.inspect(self.history, self.io, name(&buf, segment_id), part.size, null, false, &actual);
        defer file.close(self.io);
        if (!std.meta.eql(actual, part.digest)) return error.Conflict;
    }

    fn verifyPrefix(self: *DiskStore, c: storage.Commit) !void {
        if (c.fork_prefix.len == 0) return;
        if (c.expected != null or c.position.segment != c.fork_prefix.len + 1 or c.history.len > codec.max_segment) return error.InvalidCommit;
        var remaining = codec.max_history - c.history.len;
        for (c.fork_prefix, 1..) |part, n| {
            if (part.size == 0 or part.size > @min(remaining, codec.max_segment)) return error.InvalidCommit;
            remaining -= part.size;
            try self.verifyPart(@intCast(n), part);
        }
    }

    fn stageFork(self: *DiskStore, c: storage.Commit) !storage.Receipt {
        const n = c.position.segment;
        if (c.expected != null or c.position.revision != 1 or n == 0 or n > codec.max_history / (codec.max_segment - codec.max_line) or
            c.history.len == 0 or c.history.len > codec.max_segment or c.position.offset != c.history.len or
            c.history[c.history.len - 1] != '\n' or c.state.len != 0 or c.fork_prefix.len != 0 or
            c.execution_log != null or c.code_store != null or c.attachments.len != 0) return error.InvalidCommit;
        if (self.staged == n) {
            try self.verifyPart(n, storage.Blob.of(c.history).?);
            return c.receipt();
        }
        if (self.staged + 1 != n or self.first_write != null) return error.Conflict;
        if (n == 1) {
            var it = self.history.iterate();
            if (try it.next(self.io) != null) return error.MissingState;
        }
        var buf: [32]u8 = undefined;
        const file = try self.history.createFile(self.io, name(&buf, n), .{ .exclusive = true, .permissions = .fromMode(0o600) });
        defer file.close(self.io);
        try file.writePositionalAll(self.io, c.history, 0);
        try file.sync(self.io);
        try syncDir(self.history, self.io);
        try self.checkWriter();
        self.staged = n;
        if (self.interrupt == .after_history) {
            self.interrupt = null;
            return error.OutcomeUnknown;
        }
        return c.receipt();
    }

    fn verify(self: *DiskStore, arena: Allocator, old: ?Current, c: storage.Commit) !storage.Loaded {
        if (c.id != self.id) return error.WrongThread;
        if (c.stage) {
            try self.checkBase(old, null);
            if (self.staged < c.position.segment) return .{ .ticket = c.ticket, .result = .unpublished };
            if (c.position.segment == 0 or c.position.segment != self.staged) return error.Conflict;
            try self.verifyPart(self.staged, storage.Blob.of(c.history) orelse return error.InvalidCommit);
            return .{ .ticket = c.ticket, .result = .{ .verified = c.receipt() } };
        }
        if (old) |published| {
            if (positionEqual(published.state.position, c.position)) {
                if (!std.mem.eql(u8, published.bytes, c.state)) return error.Conflict;
                if (c.execution_log) |append| {
                    const cursor = published.log orelse return error.Conflict;
                    const data = try self.readLog(arena, cursor);
                    if (cursor.parent != append.parent or append.offset > data.len or !std.mem.eql(u8, data[append.offset..], append.bytes)) return error.Conflict;
                }
                try self.verifyPrefix(c);
                try files.verify(self.dir, self.io, c.imports);
                try self.attachments(arena, c.attachments, false);
                if (published.state.code_store) |ref| _ = try self.readBlob(arena, ref);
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
                try self.publishCreation();
                self.head = digest(c.state);
                self.confirming = false;
                self.retireConfirmed(arena, published.state.code_store, published.log) catch {};
                return .{ .ticket = c.ticket, .result = .{ .verified = c.receipt() } };
            }
        }
        try self.checkBase(old, c.expected);
        return .{ .ticket = c.ticket, .result = .unpublished };
    }

    /// Returned bytes belong to the caller's arena. Never inspect an
    /// unreferenced segment or a line beyond the published offset.
    fn windowStart(self: *DiskStore, arena: Allocator, published: Current) !storage.Location {
        const pointer = published.state.compaction orelse return .{};
        const file = try self.segment(pointer.segment, false);
        defer file.close(self.io);
        const length = if (pointer.segment == published.state.position.segment) published.state.position.offset else try file.length(self.io);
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

    pub const GuidanceCursor = struct {
        thread: ids.ThreadId,
        revision: u64,
        before: storage.Location,
        skip: usize,
    };

    pub const GuidanceQuery = struct {
        cursor: ?GuidanceCursor = null,
        id: ?ids.EntryId = null,
        limit: usize = 10,
    };

    pub const GuidancePage = struct {
        entries: []const storage.Entry = &.{},
        next: ?GuidanceCursor = null,
    };

    const Reverse = struct {
        disk: *DiskStore,
        head: storage.Position,
        buf: []u8,
        before: storage.Location,
        loaded: u32 = 0,

        fn previous(r: *Reverse) !?[]const u8 {
            while (true) {
                if (r.loaded != r.before.segment) {
                    const file = try r.disk.segment(r.before.segment, false);
                    defer file.close(r.disk.io);
                    const len = if (r.before.segment == r.head.segment) r.head.offset else try file.length(r.disk.io);
                    if (len > r.buf.len or (len == 0 and r.before.segment != r.head.segment)) return error.Corrupt;
                    if (r.loaded != 0) r.before.offset = len;
                    if (r.before.offset > len) return error.InvalidCursor;
                    const data = r.buf[0..@intCast(r.before.offset)];
                    if (try file.readPositionalAll(r.disk.io, data, 0) != data.len) return error.Corrupt;
                    r.loaded = r.before.segment;
                }
                if (r.before.offset != 0) break;
                if (r.before.segment == 1) return null;
                r.before.segment -= 1;
            }
            const end: usize = @intCast(r.before.offset - 1);
            if (r.buf[end] != '\n') return error.Corrupt;
            const start = if (std.mem.findScalarLast(u8, r.buf[0..end], '\n')) |i| i + 1 else 0;
            if (end == start or end - start >= codec.max_line) return error.Corrupt;
            r.before.offset = start;
            return r.buf[start..end];
        }

        fn terminal(r: *Reverse, scratch: *std.heap.ArenaAllocator) !?storage.TurnEnd {
            while (try r.previous()) |bytes| {
                // The storage writer emits compact JSON. Always verify the
                // decoded tag, including matches inside nested JSON fields.
                if (std.mem.find(u8, bytes, "\"type\":\"turn_end\"") == null) continue;
                _ = scratch.reset(.retain_capacity);
                const row = try codec.decodeLine(scratch.allocator(), bytes);
                if (row.data == .turn_end) return row.data.turn_end;
            }
            return null;
        }
    };

    fn reverse(self: *DiskStore, scratch: Allocator, cursor: ?GuidanceCursor) !?Reverse {
        try self.checkWriter();
        const head = (try self.current(scratch) orelse return null).state.position;
        var before: storage.Location = .{ .segment = head.segment, .offset = head.offset };
        if (cursor) |c| {
            if (c.thread != self.id or c.revision != head.revision or c.before.segment == 0 or before.before(c.before)) return error.InvalidCursor;
            before = c.before;
        }
        return .{ .disk = self, .head = head, .buf = try scratch.alloc(u8, codec.max_segment), .before = before };
    }

    /// Return the last published terminal disposition, even outside the active window.
    pub fn latestTurn(self: *DiskStore, gpa: Allocator, arena: Allocator) !?storage.TurnEnd {
        var temp = std.heap.ArenaAllocator.init(gpa);
        defer temp.deinit();
        var reader = try self.reverse(temp.allocator(), null) orelse return null;
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        var end = try reader.terminal(&scratch) orelse return null;
        end.unprocessed = try arena.dupe(ids.EntryId, end.unprocessed);
        return end;
    }

    /// Newest turns first, in original acceptance order within each turn.
    /// The cursor is valid only for this published revision. Results belong to arena.
    pub fn unprocessed(self: *DiskStore, gpa: Allocator, arena: Allocator, query: GuidanceQuery) !GuidancePage {
        if (query.limit == 0 or query.limit > 32 or (query.id != null and query.cursor != null)) return error.InvalidQuery;
        var temp = std.heap.ArenaAllocator.init(gpa);
        defer temp.deinit();
        var reader = try self.reverse(temp.allocator(), query.cursor) orelse return .{};
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        var page: std.ArrayList(storage.Entry) = .empty;
        var skip = if (query.cursor) |c| c.skip else 0;
        while (true) {
            const before = reader.before;
            const end = try reader.terminal(&scratch) orelse break;
            const keys = end.unprocessed;
            if (keys.len == 0) continue;
            if (skip >= keys.len) return error.InvalidCursor;
            if (query.id) |id| if (std.mem.findScalar(ids.EntryId, keys, id) == null) continue;
            const count = @min(keys.len - skip, query.limit - page.items.len);
            if (count == 0) return .{ .entries = page.items, .next = .{ .thread = self.id, .revision = reader.head.revision, .before = before, .skip = skip } };
            const base = page.items.len;
            var i = keys.len;
            while (i > 0) {
                i -= 1;
                const bytes = try reader.previous() orelse return error.Corrupt;
                if (if (query.id) |id| keys[i] != id else i < skip or i >= skip + count) continue;
                var row = try codec.decodeLine(arena, bytes);
                if (row.id != keys[i] or row.id == end.turn or row.turn != end.turn or row.data != .message or row.data.message != .user) return error.Corrupt;
                row.location = reader.before;
                try page.append(arena, row);
            }
            std.mem.reverse(storage.Entry, page.items[base..]);
            if (query.id != null) break;
            if (skip + count < keys.len) return .{ .entries = page.items, .next = .{ .thread = self.id, .revision = reader.head.revision, .before = before, .skip = skip + count } };
            skip = 0;
        }
        return .{ .entries = page.items };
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
        if (self.pending != null) return error.NotFound;
        const published = old orelse return error.NotFound;
        if (request.lookup) |q| {
            try self.checkBase(old, q.position);
            if (published.state.compaction == null or published.state.compaction.?.before(q.before)) return error.InvalidLookup;
            return .{ .ticket = request.ticket, .result = .{ .lookup = try self.lookup(arena, q) } };
        }
        const pos = published.state.position;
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
        const log = if (published.log) |cursor| try self.readLog(arena, cursor) else null;
        const store = if (published.state.code_store) |ref| try self.readBlob(arena, ref) else null;
        try files.verifyWindow(self.dir, self.io, arena, published.state.*, segments, log);
        try self.checkWriter();
        self.head = digest(published.bytes);
        if (!self.confirming) self.retireConfirmed(arena, published.state.code_store, published.log) catch {};
        return .{ .ticket = request.ticket, .result = .{ .snapshot = .{ .execution_log = log, .code_store = store, .state = published.bytes, .segments = segments, .start = start } } };
    }

    pub fn commit(self: *DiskStore, arena: Allocator, c: storage.Commit) !storage.Receipt {
        if (c.id != self.id) return error.WrongThread;
        try self.checkWriter();
        const old = try self.current(arena);
        try self.checkBase(old, c.expected);
        if (c.stage) return self.stageFork(c);
        if (old == null and c.fork_prefix.len != self.staged) return error.Conflict;
        try self.verifyPrefix(c);
        const candidate = try codec.decodeState(arena, c.state);
        const base = c.expected orelse storage.Position{};
        if ((old == null and c.history.len == 0 and candidate.config.revision == 0) or candidate.id != self.id or !positionEqual(candidate.position, c.position) or
            try std.math.add(u64, base.revision, 1) != c.position.revision or
            c.history.len > codec.max_segment or (c.history.len != 0 and c.history[c.history.len - 1] != '\n')) return error.InvalidCommit;
        const roll = base.offset != 0 and base.offset + c.history.len > codec.max_segment;
        if (c.position.segment != base.segment + @as(u32, @intFromBool(roll)) + c.fork_prefix.len or
            c.position.offset != c.start() + c.history.len) return error.InvalidCommit;

        const prior_log = if (old) |head| head.log else null;
        const next_log = Cursor.of(candidate);
        try files.verify(self.dir, self.io, c.imports);
        try self.attachments(arena, c.attachments, true);
        const head = digest(c.state);
        const planned = if (old) |prior| self.planRetirement(arena, prior, candidate, head, c) catch false else false;
        try self.appendLog(prior_log, next_log, c.execution_log);
        if (c.code_store) |data| {
            try self.publishBlob(arena, candidate.code_store orelse return error.InvalidCommit, data);
        } else if (candidate.code_store != null and (old == null or !std.meta.eql(old.?.state.code_store, candidate.code_store))) return error.InvalidCommit;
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
            const create_segment = old == null or roll;
            if (create_segment) {
                if (old == null) {
                    if (self.first_write) |prior| {
                        if (!std.meta.eql(prior, digest(c.history))) return error.Conflict;
                    } else if (self.staged == 0) {
                        // Without a published state we cannot tell abandoned
                        // data from a thread whose state was accidentally lost.
                        var it = self.history.iterate();
                        if (try it.next(self.io) != null) return error.MissingState;
                    }
                }
                if (old != null or self.first_write != null)
                    self.history.deleteFile(self.io, target) catch |err| if (err != error.FileNotFound) return err;
            }
            const file = if (create_segment)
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
        self.confirming = true;
        if (self.interrupt == .after_rename) {
            self.interrupt = null;
            return error.OutcomeUnknown;
        }
        // The name is already visible. Verify the exact candidate and retry
        // the directory sync before releasing any dependent effects.
        syncDir(self.dir, self.io) catch |err| switch (err) {
            error.Canceled => return err,
            else => return error.OutcomeUnknown,
        };
        try self.checkWriter();
        self.publishCreation() catch |err| return if (self.pending.?.renamed) error.OutcomeUnknown else err;
        self.head = head;
        self.confirming = false;
        if (planned) self.retireConfirmed(arena, candidate.code_store, next_log) catch {};
        return c.receipt();
    }
};
