//! Bounded copying and verification for a fork. The source is always opened
//! relative to the owning Thread, never via a path from a message.
const std = @import("std");
const Import = @import("../storage/outputs.zig").Import;
const Io = std.Io;
const Dir = Io.Dir;

fn expiryName(buf: *[80]u8, key: []const u8) []const u8 {
    return std.fmt.bufPrint(buf, ".expired-{s}", .{key}) catch unreachable;
}

// Only a verified collection can explain a missing output. A reader always
// tries the live file first, including during publication and collection.
pub fn expired(io: Io, path: []const u8) bool {
    const parent = std.fs.path.dirname(path) orelse return false;
    if (!std.mem.eql(u8, std.fs.path.basename(parent), "outputs")) return false;
    const key = std.fs.path.basename(path);
    if (!@import("creation.zig").outputName(key)) return false;
    const dir = Dir.openDirAbsolute(io, parent, .{ .follow_symlinks = false }) catch return false;
    defer dir.close(io);
    var buf: [80]u8 = undefined;
    const stat = dir.statFile(io, expiryName(&buf, key), .{ .follow_symlinks = false }) catch return false;
    return stat.kind == .file and stat.size == 0 and stat.nlink == 1;
}

pub fn clearExpiry(dir: Dir, io: Io, key: []const u8) !void {
    var buf: [80]u8 = undefined;
    const marker = expiryName(&buf, key);
    const stat = dir.statFile(io, marker, .{ .follow_symlinks = false }) catch |err| switch (err) {
        error.FileNotFound => return,
        else => return err,
    };
    if (stat.kind != .file or stat.size != 0 or stat.nlink != 1) return error.Conflict;
    try dir.deleteFile(io, marker);
    try syncDir(dir, io);
}

pub fn expire(dir: Dir, io: Io, key: []const u8) !void {
    var buf: [80]u8 = undefined;
    const marker = expiryName(&buf, key);
    // A prior interruption can leave a marker next to an intact output.
    try clearExpiry(dir, io, key);
    const file = try dir.createFile(io, marker, .{ .exclusive = true, .permissions = .fromMode(0o600) });
    errdefer dir.deleteFile(io, marker) catch {};
    defer file.close(io);
    try file.sync(io);
    try syncDir(dir, io);
    try dir.deleteFile(io, key);
}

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

/// A native snapshot owns image and Code Mode transcript blobs. Shell paths
/// may belong to a remote execution environment and are not local blob names.
pub fn verifyWindow(dir: Dir, io: Io, a: std.mem.Allocator, state: storage.State, segments: []const []const u8, log: ?[]const u8) !void {
    var refs: storage.outputs.Imports = .empty;
    defer refs.deinit(a);
    var scratch = std.heap.ArenaAllocator.init(a);
    defer scratch.deinit();
    for (segments) |segment| {
        var lines = std.mem.tokenizeScalar(u8, segment, '\n');
        while (lines.next()) |line| {
            // Only the typed fields below authorize a file lookup. Skip decoding
            // ordinary text twice unless an escaped field name is possible.
            if (!mayReferenceBlob(line)) continue;
            defer _ = scratch.reset(.retain_capacity);
            try collectEntry(a, &refs, try storage.codec.decodeLine(scratch.allocator(), line));
        }
    }
    if (state.preparation) |prep| for (prep.steering) |row| try collectEntry(a, &refs, row);
    if (state.execution) |ex| {
        for (ex.steering) |row| try collectEntry(a, &refs, row);
        if (ex.reads) |reads| for (reads.slots) |slot| switch (slot) {
            .open => |frame| if (frame.result) |result| try collectResult(a, &refs, result),
            .done => |result| try collectResult(a, &refs, result),
        };
        if (ex.tool) |frame| {
            if (frame.result) |result| try collectResult(a, &refs, result);
            if (frame.script) |script| for (script.slots) |slot| {
                if (slot.frame.result) |result| try collectResult(a, &refs, result);
            };
        }
    }
    if (log) |bytes| if (mayReferenceBlob(bytes)) {
        var replay = state;
        try @import("../codemode/log.zig").restore(scratch.allocator(), &replay, bytes);
        for (replay.execution.?.tool.?.script.?.deliveries) |delivery| {
            if (delivery.image) |image| try refs.put(a, try Import.image(image.blob), {});
        }
    };
    try verify(dir, io, refs.keys());
}

const storage = @import("../storage.zig");
const msg = @import("../message.zig");

fn mayReferenceBlob(bytes: []const u8) bool {
    return std.mem.find(u8, bytes, "\"blob\"") != null or std.mem.find(u8, bytes, "\\u") != null;
}

fn collectEntry(a: std.mem.Allocator, refs: *storage.outputs.Imports, entry: storage.Entry) !void {
    if (entry.data != .message) return;
    switch (entry.data.message) {
        .user => |user| try storage.outputs.collectImages(a, refs, user.content),
        .tool_result => |result| try collectResult(a, refs, result),
        else => {},
    }
}

fn collectResult(a: std.mem.Allocator, refs: *storage.outputs.Imports, result: msg.ToolResultMessage) !void {
    try storage.outputs.collectImages(a, refs, result.content);
    if (std.mem.eql(u8, result.name, "execute")) {
        if (try storage.outputs.managed(result)) |ref| try refs.put(a, ref.file, {});
    }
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
        if (item.kind != .image) try clearExpiry(to, io, item.filename(&buf));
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
