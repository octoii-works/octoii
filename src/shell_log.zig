//! Disk-backed Shell log references (RFC-0003 & RFC-0004).
//! Only confirmed `output_expired` journal events authorize unlinking files.
const std = @import("std");
const Io = std.Io;
const ev = @import("events.zig");
const Disk = @import("disk.zig").Disk;
const Allocator = std.mem.Allocator;
const limit = @import("shell_output.zig").default_file_limit;

pub const Entry = ev.ShellLogRecord;

pub fn entryName(entry: Entry) [42]u8 {
    return ("shell-" ++ std.fmt.bytesToHex(entry.id, .lower) ++ ".out").*;
}

fn openEntry(entry: Entry, dir: Io.Dir, io: Io, exclusive: bool) !Io.File {
    const fname = entryName(entry);
    const named = try dir.statFile(io, &fname, .{ .follow_symlinks = false });
    if (named.kind != .file or named.size != entry.size or named.size > limit or named.nlink != 1) return error.Corrupt;
    const file = dir.openFile(io, &fname, .{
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

fn streamEntry(entry: Entry, io: Io, file: Io.File, target: ?Target) !void {
    const initial = try file.stat(io);
    if (initial.size != entry.size or initial.nlink != 1) return error.Corrupt;
    var hash = std.crypto.hash.Blake3.init(.{});
    var buffer: [32768]u8 = undefined;
    var pos: u64 = 0;
    while (pos < entry.size) {
        const chunk = buffer[0..@min(buffer.len, entry.size - pos)];
        if (try file.readPositionalAll(io, chunk, pos) != chunk.len) return error.Corrupt;
        hash.update(chunk);
        if (target) |out| try out.file.writePositionalAll(out.io, chunk, pos);
        pos += chunk.len;
    }
    var actual: [32]u8 = undefined;
    hash.final(&actual);
    const final = try file.stat(io);
    if (final.mtime.nanoseconds != initial.mtime.nanoseconds or final.ctime.nanoseconds != initial.ctime.nanoseconds or
        !std.mem.eql(u8, &actual, &entry.digest.bytes)) return error.Corrupt;
}

fn liveEntry(entry: Entry, dir: Io.Dir, io: Io) !Io.File {
    return openEntry(entry, dir, io, false) catch |err| switch (err) {
        error.FileNotFound => error.Corrupt,
        else => err,
    };
}

pub fn verify(entry: Entry, disk: *Disk) !void {
    if (disk.pending != null) return error.PendingCommit;
    if (entry.expired_seq != 0) return error.Expired;
    const dir = try directory(disk, false);
    defer dir.close(disk.io);
    const file = try liveEntry(entry, dir, disk.io);
    defer file.close(disk.io);
    try streamEntry(entry, disk.io, file, null);
    try sameFile(disk, dir, &entryName(entry), file, entry.size);
}

pub fn copy(entry: Entry, src: *Disk, dest: *Disk) !void {
    try ready(src);
    if (entry.expired_seq != 0) return error.Expired;
    try ready(dest);
    const source = try directory(src, false);
    defer source.close(src.io);
    const file = try liveEntry(entry, source, src.io);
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
    try streamEntry(entry, src.io, file, .{ .file = out, .io = dest.io });
    try out.sync(dest.io);
    try streamEntry(entry, dest.io, out, null);
    try ready(src);
    try ready(dest);
    const fname = entryName(entry);
    try sameFile(src, source, &fname, file, entry.size);
    try sameFile(dest, folder, temp, out, entry.size);
    try folder.renamePreserve(temp, folder, &fname, dest.io);
    staged = false;
    try sync(folder, dest.io);
    try sync(dest.dir, dest.io);
    try sameFile(dest, folder, &fname, out, entry.size);
}

fn unlinkEntry(entry: Entry, disk: *Disk, dir: Io.Dir) !bool {
    const fname = entryName(entry);
    const file = openEntry(entry, dir, disk.io, true) catch |err| switch (err) {
        error.FileNotFound, error.WouldBlock => return false,
        else => return err,
    };
    defer file.close(disk.io);
    try streamEntry(entry, disk.io, file, null);
    try ready(disk);
    try sameFile(disk, dir, &fname, file, entry.size);
    try dir.deleteFile(disk.io, &fname);
    return true;
}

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

/// Only confirmed `output_expired` journal events authorize physical deletion.
pub fn collect(disk: *Disk, entries: []const Entry) !usize {
    try ready(disk);
    if (entries.len > 32768) return error.Corrupt;
    const gpa = disk.gpa;
    var drops: std.ArrayList(Entry) = .empty;
    defer drops.deinit(gpa);
    for (entries) |entry| {
        if (entry.expired_seq == 0) continue;
        if (entry.deadline == null or entry.expired_seq > disk.head_seq) return error.Corrupt;
        try drops.append(gpa, entry);
    }
    if (drops.items.len == 0) return 0;
    std.mem.sort(Entry, drops.items, {}, before);

    var scratch = std.heap.ArenaAllocator.init(gpa);
    defer scratch.deinit();
    const a = scratch.allocator();
    for (drops.items) |drop| {
        const lines = try disk.readBatches(a, drop.expired_seq, drop.expired_seq);
        var verified = false;
        for (lines) |line| {
            const batch = try ev.decodeBatch(a, line);
            for (batch.events) |item| {
                if (item.seq.value != drop.expired_seq) continue;
                if (item.data != .output_expired) return error.Corrupt;
                const exp = item.data.output_expired;
                if (exp.target_seq != drop.record_seq or
                    !std.mem.eql(u8, &exp.reference, &drop.id) or
                    !std.mem.eql(u8, &exp.digest.bytes, &drop.digest.bytes)) return error.Corrupt;
                verified = true;
            }
        }
        if (!verified) return error.Corrupt;
    }

    const dir = openDirectory(disk) catch |err| switch (err) {
        error.FileNotFound => return 0,
        else => return err,
    };
    defer dir.close(disk.io);
    var count: usize = 0;
    for (drops.items) |entry| count += @intFromBool(try unlinkEntry(entry, disk, dir));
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
    return std.fs.path.join(arena, &.{ root, "shell", &entryName(entry) });
}

pub fn before(_: void, left: Entry, right: Entry) bool {
    return left.expired_seq < right.expired_seq;
}
