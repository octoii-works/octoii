//! Bounded copying and verification for a fork. The source is always opened
//! relative to the owning Thread, never via a path from a message.
const std = @import("std");
const Import = @import("../storage/outputs.zig").Import;
const Io = std.Io;
const Dir = Io.Dir;

pub fn syncDir(dir: Dir, io: Io) !void {
    // Linux lookup-only handles use O_PATH and cannot be passed to fsync.
    const opened = try dir.openDir(io, ".", .{ .iterate = true });
    defer opened.close(io);
    const f: Io.File = .{ .handle = opened.handle, .flags = .{ .nonblocking = false } };
    try f.sync(io);
}

test "publication sync accepts a lookup-only directory and leaves it open" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const io = std.testing.io;
    var tmp = std.testing.tmpDir(.{});
    defer tmp.cleanup();
    const dir = try tmp.dir.openDir(io, ".", .{});
    defer dir.close(io);
    try syncDir(dir, io);
    try dir.createDir(io, "after", .default_dir);
}

const Sink = *@import("../storage/outputs.zig").Stream;

pub fn checked(dir: Dir, io: Io, item: Import, sink: ?Sink, exclusive: bool) !Io.File {
    var buf: [64]u8 = undefined;
    const name = item.filename(&buf);
    var digest: [32]u8 = undefined;
    const file = try inspect(dir, io, name, item.size, sink, exclusive, &digest);
    errdefer file.close(io);
    if (!std.meta.eql(digest, item.digest)) return error.Corrupt;
    return file;
}

pub fn inspect(dir: Dir, io: Io, name: []const u8, size: ?u64, sink: ?Sink, exclusive: bool, sum: *[32]u8) !Io.File {
    const before = try dir.statFile(io, name, .{ .follow_symlinks = false });
    const limit: u64 = if (name.len == 64) 16 * 1024 * 1024 else 64 * 1024 * 1024;
    if (before.kind != .file or before.nlink != 1 or before.size > limit or before.size != (size orelse before.size)) return error.Corrupt;
    const file = try dir.openFile(io, name, .{ .follow_symlinks = false, .lock = if (exclusive) .exclusive else .shared, .lock_nonblocking = true });
    errdefer file.close(io);
    const stat = try file.stat(io);
    if (stat.kind != .file or stat.inode != before.inode or stat.size != before.size or stat.nlink != 1) return error.Corrupt;
    var hash = std.crypto.hash.Blake3.init(.{});
    var chunk: [32 * 1024]u8 = undefined;
    var offset: u64 = 0;
    while (offset < stat.size) {
        const part = chunk[0..@min(stat.size - offset, chunk.len)];
        if (try file.readPositionalAll(io, part, offset) != part.len) return error.Corrupt;
        hash.update(part);
        if (sink) |dest| try dest.writeAll(part);
        offset += part.len;
    }
    hash.final(sum);
    const named = try dir.statFile(io, name, .{ .follow_symlinks = false });
    if (named.kind != .file or named.nlink != 1 or named.inode != stat.inode or named.size != stat.size or
        !std.meta.eql(stat.ctime, named.ctime) or !std.meta.eql(stat.mtime, named.mtime)) return error.Corrupt;
    return file;
}

pub fn verify(dir: Dir, io: Io, items: []const Import) !void {
    for (items) |item| {
        const sub = try dir.openDir(io, if (item.kind == .image) "images" else "outputs", .{ .follow_symlinks = false });
        defer sub.close(io);
        const file = try checked(sub, io, item, null, false);
        file.close(io);
    }
}

pub fn copy(source: anytype, dest: Dir, io: Io, items: []const Import) !void {
    for (items) |item| {
        const folder = if (item.kind == .image) "images" else "outputs";
        const to = try dest.createDirPathOpen(io, folder, .{ .open_options = .{ .follow_symlinks = false } });
        defer to.close(io);
        if (checked(to, io, item, null, false)) |existing| {
            existing.close(io);
            continue;
        } else |err| if (err != error.FileNotFound) return err;
        var nonce: [16]u8 = undefined;
        io.random(&nonce);
        const tmp = std.fmt.bytesToHex(nonce, .lower) ++ ".tmp";
        const file = try to.createFile(io, tmp, .{ .exclusive = true, .permissions = .fromMode(0o600) });
        defer file.close(io);
        errdefer to.deleteFile(io, tmp) catch {};
        var buffer: [8192]u8 = undefined;
        var writer = file.writer(io, &buffer);
        try item.copyTo(source, &writer.interface);
        try file.sync(io);
        var buf: [64]u8 = undefined;
        try to.renamePreserve(tmp, to, item.filename(&buf), io);
        try syncDir(to, io);
    }
    if (items.len > 0) try syncDir(dest, io);
}

pub const Candidates = std.StringHashMapUnmanaged(struct { file: Import, keep: bool });

/// Text can veto deletion, never authorize it. Every archived reference has
/// been indexed before the first active line, including the latest summary.
pub fn pinMentions(index: *Candidates, bytes: []const u8) void {
    if (index.count() == 0) return;
    var i: usize = 0;
    while (i < bytes.len) {
        if (std.mem.startsWith(u8, bytes[i..], "shell-") and bytes.len - i >= 42) {
            if (index.getPtr(bytes[i..][0..42])) |entry| entry.keep = true;
        }
        if (!std.ascii.isHex(bytes[i])) {
            i += 1;
            continue;
        }
        const start = i;
        while (i < bytes.len and std.ascii.isHex(bytes[i])) i += 1;
        if (i - start >= 64) {
            if (index.getPtr(bytes[start..][0..64])) |entry| entry.keep = true;
            if (index.getPtr(bytes[i - 64 .. i])) |entry| entry.keep = true;
        }
    }
}
