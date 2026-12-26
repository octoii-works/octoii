//! Disk-backed Shell references. Only generated names may be copied or removed.
const std = @import("std");
const Io = std.Io;
const Disk = @import("disk.zig").Disk;
const Allocator = std.mem.Allocator;
const limit = @import("shell_output.zig").default_file_limit;

pub const Entry = struct {
    id: [16]u8,
    digest: [32]u8,
    size: u64,
    message: usize,
    record: u64 = 0,
    deadline: ?u64,
    expired_seq: u64 = 0,

    pub fn name(self: Entry) [42]u8 {
        return ("shell-" ++ std.fmt.bytesToHex(self.id, .lower) ++ ".out").*;
    }

    fn open(self: Entry, dir: Io.Dir, io: Io, exclusive: bool) !Io.File {
        const named = try dir.statFile(io, &self.name(), .{ .follow_symlinks = false });
        if (named.kind != .file or named.size != self.size or named.size > limit or named.nlink != 1) return error.Corrupt;
        const file = dir.openFile(io, &self.name(), .{
            .allow_directory = false,
            .follow_symlinks = false,
            .lock = if (exclusive) .exclusive else .shared,
            .lock_nonblocking = true,
        }) catch |err| switch (err) {
            error.SymLinkLoop, error.IsDir, error.FileNotFound => return error.Corrupt,
            else => return err,
        };
        errdefer file.close(io);
        if ((try file.stat(io)).inode != named.inode) return error.Corrupt;
        return file;
    }

    const Target = struct { io: Io, file: Io.File };

    fn stream(self: Entry, io: Io, file: Io.File, target: ?Target) !void {
        const initial = try file.stat(io);
        if (initial.size != self.size or initial.nlink != 1) return error.Corrupt;
        var hash = std.crypto.hash.Blake3.init(.{});
        var buffer: [32768]u8 = undefined;
        var pos: u64 = 0;
        while (pos < self.size) {
            const chunk = buffer[0..@min(buffer.len, self.size - pos)];
            if (try file.readPositionalAll(io, chunk, pos) != chunk.len) return error.Corrupt;
            hash.update(chunk);
            if (target) |out| try out.file.writePositionalAll(out.io, chunk, pos);
            pos += chunk.len;
        }
        var actual: [32]u8 = undefined;
        hash.final(&actual);
        const final = try file.stat(io);
        if (final.mtime.nanoseconds != initial.mtime.nanoseconds or final.ctime.nanoseconds != initial.ctime.nanoseconds or
            !std.mem.eql(u8, &actual, &self.digest)) return error.Corrupt;
    }

    fn live(self: Entry, dir: Io.Dir, io: Io) !Io.File {
        return self.open(dir, io, false) catch |err| switch (err) {
            error.FileNotFound => error.Corrupt,
            else => err,
        };
    }

    pub fn verify(self: Entry, disk: *Disk) !void {
        if (disk.pending != null) return error.PendingCommit;
        if (self.expired_seq != 0) return error.Expired;
        const dir = try directory(disk, false);
        defer dir.close(disk.io);
        const file = try self.live(dir, disk.io);
        defer file.close(disk.io);
        try self.stream(disk.io, file, null);
        try sameFile(disk, dir, &self.name(), file, self.size);
    }

    pub fn copy(self: Entry, src: *Disk, dest: *Disk) !void {
        try ready(src);
        if (self.expired_seq != 0) return error.Expired;
        try ready(dest);
        const source = try directory(src, false);
        defer source.close(src.io);
        const file = try self.live(source, src.io);
        defer file.close(src.io);
        const folder = try directory(dest, true);
        defer folder.close(dest.io);
        var nonce: [16]u8 = undefined;
        dest.io.random(&nonce);
        const temp = ".copy-" ++ std.fmt.bytesToHex(nonce, .lower) ++ ".tmp";
        const out = try folder.createFile(dest.io, temp, .{ .exclusive = true, .read = true, .permissions = .fromMode(0o600), .lock = .exclusive, .lock_nonblocking = true });
        defer out.close(dest.io);
        var staged = true;
        defer if (staged) discardTemp(folder, dest.io, temp, out);
        try self.stream(src.io, file, .{ .file = out, .io = dest.io });
        try out.sync(dest.io);
        try self.stream(dest.io, out, null);
        try ready(src);
        try ready(dest);
        try sameFile(src, source, &self.name(), file, self.size);
        try sameFile(dest, folder, temp, out, self.size);
        try folder.renamePreserve(temp, folder, &self.name(), dest.io);
        staged = false;
        try sync(folder, dest.io);
        try sync(dest.dir, dest.io);
        try sameFile(dest, folder, &self.name(), out, self.size);
    }

    pub fn remove(self: Entry, disk: *Disk) !bool {
        if (self.expired_seq == 0 or self.deadline == null) return error.LiveReference;
        return try collect(disk, &.{self}) != 0;
    }

    fn unlink(self: Entry, disk: *Disk, dir: Io.Dir) !bool {
        const file = self.open(dir, disk.io, true) catch |err| switch (err) {
            error.FileNotFound, error.WouldBlock => return false,
            else => return err,
        };
        defer file.close(disk.io);
        try self.stream(disk.io, file, null);
        try ready(disk);
        try sameFile(disk, dir, &self.name(), file, self.size);
        try dir.deleteFile(disk.io, &self.name());
        return true;
    }
};

fn ready(disk: *Disk) !void {
    if (disk.pending != null) return error.PendingCommit;
    try disk.checkWriter();
}

fn sameFile(disk: *Disk, dir: Io.Dir, name: []const u8, file: Io.File, size: u64) !void {
    const io = disk.io;
    const parent = disk.dir.statFile(io, "shell", .{ .follow_symlinks = false }) catch |err| switch (err) {
        error.FileNotFound => return error.Corrupt,
        else => return err,
    };
    if (parent.kind != .directory or parent.inode != (try dir.stat(io)).inode) return error.Corrupt;
    const named = dir.statFile(io, name, .{ .follow_symlinks = false }) catch |err| switch (err) {
        error.FileNotFound => return error.Corrupt,
        else => return err,
    };
    const held = try file.stat(io);
    if (named.kind != .file or named.inode != held.inode or held.nlink != 1 or held.size != size) return error.Corrupt;
}

fn discardTemp(dir: Io.Dir, io: Io, name: []const u8, file: Io.File) void {
    const named = dir.statFile(io, name, .{ .follow_symlinks = false }) catch return;
    const held = file.stat(io) catch return;
    if (named.kind == .file and named.inode == held.inode) dir.deleteFile(io, name) catch {};
}

/// Only confirmed expiration rows authorize deletion. Check the whole batch
/// before unlinking anything and read each affected segment at most once.
pub fn collect(disk: *Disk, entries: []const Entry) !usize {
    try ready(disk);
    if (entries.len > 32768) return error.Corrupt;
    const gpa = disk.gpa;
    var drops: std.ArrayList(Entry) = .empty;
    defer drops.deinit(gpa);
    for (entries) |entry| {
        if (entry.expired_seq == 0) continue;
        if (entry.deadline == null or entry.record == 0 or entry.expired_seq <= entry.record or entry.expired_seq > disk.head.state.cursor.seq) return error.Corrupt;
        try drops.append(gpa, entry);
    }
    if (drops.items.len == 0) return 0;
    std.mem.sort(Entry, drops.items, {}, before);
    var next: usize = 0;
    var seq: u64 = 0;
    for (disk.head.state.segments, 1..) |segment, number| {
        if (next == drops.items.len) break;
        if (segment.seq < drops.items[next].expired_seq) {
            seq = segment.seq;
            continue;
        }
        const page = try disk.page(gpa, disk.head.state.revision, number);
        defer gpa.free(page);
        var lines = std.mem.tokenizeScalar(u8, page, '\n');
        while (lines.next()) |line| {
            seq += 1;
            if (seq != drops.items[next].expired_seq) continue;
            const expected = try tombstone(gpa, drops.items[next]);
            defer gpa.free(expected);
            if (!std.mem.eql(u8, line, expected)) return error.Corrupt;
            next += 1;
            if (next == drops.items.len) break;
        }
    }
    if (next != drops.items.len) return error.Corrupt;
    const state = try disk.dir.readFileAlloc(disk.io, "state.cbor", gpa, .limited(9 * 1024 * 1024 + 1));
    defer gpa.free(state);
    var digest: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(state, &digest, .{});
    if (!std.mem.eql(u8, &disk.head.fingerprint, &digest)) return error.CommitConflict;
    const dir = openDirectory(disk) catch |err| switch (err) {
        error.FileNotFound => return 0,
        else => return err,
    };
    defer dir.close(disk.io);
    var count: usize = 0;
    for (drops.items) |entry| count += @intFromBool(try entry.unlink(disk, dir));
    // Also finish a previous interrupted unlink whose directory sync failed.
    try sync(dir, disk.io);
    return count;
}

fn openDirectory(disk: *Disk) !Io.Dir {
    return disk.dir.openDir(disk.io, "shell", .{ .iterate = true, .follow_symlinks = false }) catch |err| switch (err) {
        error.NotDir, error.SymLinkLoop => error.Corrupt,
        else => err,
    };
}

pub fn sync(dir: Io.Dir, io: Io) !void {
    const fd: Io.File = .{ .handle = dir.handle, .flags = .{ .nonblocking = false } };
    try fd.sync(io);
}

pub fn directory(disk: *Disk, create: bool) !Io.Dir {
    if (create) disk.dir.createDir(disk.io, "shell", .fromMode(0o700)) catch |err| switch (err) {
        error.PathAlreadyExists => {},
        else => return err,
    };
    return openDirectory(disk) catch |err| switch (err) {
        error.FileNotFound => return error.Corrupt,
        else => return err,
    };
}

pub fn path(arena: Allocator, root: []const u8, entry: Entry) ![]const u8 {
    return std.fs.path.join(arena, &.{ root, "shell", &entry.name() });
}

pub fn before(_: void, left: Entry, right: Entry) bool {
    return left.expired_seq < right.expired_seq;
}

/// A removal is a separate logical row. Its sequence never becomes a message ID.
pub fn tombstone(a: Allocator, entry: Entry) ![]const u8 {
    var seq: [20]u8 = undefined;
    var target: [20]u8 = undefined;
    const key = try std.fmt.bufPrint(&seq, "{d}", .{entry.expired_seq});
    return std.json.Stringify.valueAlloc(a, .{
        .v = 1,
        .type = "output_expired",
        .seq = key,
        .id = key,
        .target = try std.fmt.bufPrint(&target, "{d}", .{entry.record}),
        .reference = &std.fmt.bytesToHex(entry.id, .lower),
        .digest = &std.fmt.bytesToHex(entry.digest, .lower),
    }, .{});
}

pub fn validate(a: Allocator, entries: []const Entry, messages: usize, last_seq: u64, idle: bool) !usize {
    if (entries.len > 32768) return error.Corrupt;
    var drops: std.AutoHashMapUnmanaged(u64, void) = .empty;
    defer drops.deinit(a);
    var ids: std.AutoHashMapUnmanaged([16]u8, void) = .empty;
    defer ids.deinit(a);
    var prior: usize = 0;
    var record: u64 = 0;
    var expired: usize = 0;
    for (entries) |item| {
        if (item.message == 0 or item.message < prior or item.size > limit or
            item.message > messages +| @as(usize, @intFromBool(!idle)) or
            (item.record == 0) != (item.message > messages) or item.record > last_seq) return error.Corrupt;
        if ((try ids.getOrPut(a, item.id)).found_existing) return error.Corrupt;
        if (item.message == prior and item.record != record) return error.Corrupt;
        if (item.record != 0 and (item.record < item.message or (item.message > prior and item.record <= record))) return error.Corrupt;
        prior = item.message;
        record = item.record;
        if (item.expired_seq == 0) continue;
        if (item.deadline == null or item.record == 0 or item.expired_seq <= item.record or item.expired_seq > last_seq) return error.Corrupt;
        if ((try drops.getOrPut(a, item.expired_seq)).found_existing) return error.Corrupt;
        expired += 1;
    }
    for (entries) |entry| if (drops.contains(entry.record)) return error.Corrupt;
    return expired;
}

const testing = std.testing;

fn fixture(disk: *Disk, byte: u8, bytes: []const u8) !Entry {
    const dir = try directory(disk, true);
    defer dir.close(disk.io);
    var entry: Entry = .{ .id = @splat(byte), .digest = undefined, .size = bytes.len, .message = 1, .record = 1, .deadline = 10 };
    std.crypto.hash.Blake3.hash(bytes, &entry.digest, .{});
    try dir.writeFile(disk.io, .{ .sub_path = &entry.name(), .data = bytes });
    return entry;
}

test "copy uses destination I/O, publishes whole bytes and preserves a colliding file" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const gpa = testing.allocator;
    const io = testing.io;
    var original = testing.tmpDir(.{});
    defer original.cleanup();
    var fork = testing.tmpDir(.{});
    defer fork.cleanup();
    var src = try Disk.open(gpa, io, original.dir, @fromBackingInt(7));
    defer src.deinit();
    var dst = try Disk.open(gpa, io, fork.dir, @fromBackingInt(8));
    defer dst.deinit();
    const data = try gpa.alloc(u8, 70001);
    defer gpa.free(data);
    @memset(data, 'a');
    const entry = try fixture(&src, 1, data);
    const fail = struct {
        fn write(_: ?*anyopaque, _: Io.File, _: []const u8, _: []const []const u8, _: usize, _: u64) Io.File.WritePositionalError!usize {
            return error.NoSpaceLeft;
        }
    };
    var operations = io.vtable.*;
    operations.fileWritePositional = fail.write;
    dst.io.vtable = &operations;
    try testing.expectError(error.NoSpaceLeft, entry.copy(&src, &dst));
    dst.io = io;
    const folder = try directory(&dst, false);
    defer folder.close(io);
    var files = folder.iterate();
    try testing.expect(try files.next(io) == null);
    try entry.copy(&src, &dst);
    try testing.expectError(error.PathAlreadyExists, entry.copy(&src, &dst));
    try entry.verify(&dst);
    const source = try directory(&src, false);
    defer source.close(io);
    try source.deleteFile(io, &entry.name());
    try testing.expectError(error.Corrupt, entry.verify(&src));
    try entry.verify(&dst);
}

test "a locked, substituted or damaged source cannot publish a fork log" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const io = testing.io;
    var original = testing.tmpDir(.{});
    defer original.cleanup();
    var fork = testing.tmpDir(.{});
    defer fork.cleanup();
    var src = try Disk.open(testing.allocator, io, original.dir, @fromBackingInt(7));
    defer src.deinit();
    var dst = try Disk.open(testing.allocator, io, fork.dir, @fromBackingInt(8));
    defer dst.deinit();
    const entry = try fixture(&src, 1, "hello");
    const dir = try directory(&src, false);
    defer dir.close(io);
    {
        const held = try dir.openFile(io, &entry.name(), .{ .lock = .exclusive });
        defer held.close(io);
        try testing.expectError(error.WouldBlock, entry.verify(&src));
        try testing.expectError(error.WouldBlock, entry.copy(&src, &dst));
        try dir.rename(&entry.name(), dir, "old", io);
        try dir.writeFile(io, .{ .sub_path = &entry.name(), .data = "hello" });
        try testing.expectError(error.Corrupt, sameFile(&src, dir, &entry.name(), held, entry.size));
    }
    try dir.writeFile(io, .{ .sub_path = &entry.name(), .data = "other" });
    try testing.expectError(error.Corrupt, entry.copy(&src, &dst));
    try testing.expectError(error.Corrupt, entry.verify(&dst));
    try dir.deleteFile(io, &entry.name());
    try dir.symLink(io, "old", &entry.name(), .{});
    try testing.expectError(error.Corrupt, entry.verify(&src));
}

test "lost acknowledgement blocks collection until the exact expiration is committed" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const io = testing.io;
    const gpa = testing.allocator;
    var tmp = testing.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(gpa, io, tmp.dir, @fromBackingInt(7));
    defer disk.deinit();
    var a = try fixture(&disk, 1, "first");
    var b = try fixture(&disk, 2, "second");
    try testing.expectError(error.LiveReference, a.remove(&disk));
    a.expired_seq = 2;
    b.expired_seq = 3;
    const storage = @import("storage.zig");
    var blobs: @import("blobs.zig").Store = .{};
    defer blobs.deinit(gpa);
    var scratch = std.heap.ArenaAllocator.init(gpa);
    defer scratch.deinit();
    const arena = scratch.allocator();
    const rows = try std.mem.concat(arena, u8, &.{
        "{\"v\":1,\"seq\":\"1\",\"id\":\"1\",\"type\":\"result\"}\n",
        try tombstone(arena, a),
        "\n",
        try tombstone(arena, b),
        "\n",
    });
    const change: storage.ChangeSet = .{ .thread = @fromBackingInt(7), .commit_id = @fromBackingInt(1), .expected_revision = 0, .revision = 1, .before = .{}, .after = try storage.advance(gpa, .{}, rows), .jsonl = rows };
    try testing.expectError(error.OutcomeUnknown, disk.commit(change, &blobs, .lost_ack));
    try testing.expectError(error.PendingCommit, a.verify(&disk));
    try testing.expectError(error.PendingCommit, a.remove(&disk));
    try disk.commit(change, &blobs, .none);
    var bad = b;
    bad.digest[0] ^= 1;
    try testing.expectError(error.Corrupt, collect(&disk, &.{ a, bad }));
    const dir = try directory(&disk, false);
    defer dir.close(io);
    {
        const reader = try dir.openFile(io, &a.name(), .{ .lock = .shared });
        defer reader.close(io);
        try testing.expectEqual(1, try collect(&disk, &.{ b, a }));
        try dir.access(io, &a.name(), .{});
        try testing.expectError(error.Expired, b.verify(&disk));
    }
    try testing.expect(try a.remove(&disk));
    try testing.expect(!(try a.remove(&disk)));
    try tmp.dir.deleteDir(io, "shell");
    try testing.expectEqual(0, try collect(&disk, &.{ a, b }));
    a.expired_seq = 0;
    try testing.expectError(error.Corrupt, a.verify(&disk));
}

test "multiple script logs may share a result but never an expiration row" {
    const a: Entry = .{ .id = @splat(1), .digest = @splat(2), .size = 1, .message = 1, .record = 2, .deadline = 0, .expired_seq = 3 };
    var b = a;
    b.id = @splat(2);
    try testing.expectError(error.Corrupt, validate(testing.allocator, &.{ a, b }, 1, 4, true));
    b.expired_seq = 4;
    try testing.expectEqual(2, try validate(testing.allocator, &.{ a, b }, 1, 4, true));
    b.message = 2;
    b.record = 3;
    try testing.expectError(error.Corrupt, validate(testing.allocator, &.{ a, b }, 2, 4, true));
}
