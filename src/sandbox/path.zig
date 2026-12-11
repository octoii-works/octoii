//! Host-verified directory mount binding (`device`, `inode`, symlink-free `realpath`)
//! and bounded symlink-safe file slice reader for `fs.read` inside `FsScope`.

const std = @import("std");
const builtin = @import("builtin");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;

pub const MAX_SAFE_READ_BYTES: usize = 2 * 1024 * 1024;

pub const SafeReadSlice = struct {
    resolved_path: []u8,
    total_bytes: u64,
    eof: bool,
    data: []u8,

    pub fn deinit(self: *SafeReadSlice, gpa: std.mem.Allocator) void {
        gpa.free(self.resolved_path);
        gpa.free(self.data);
        self.* = undefined;
    }
};

pub const DeviceInode = struct {
    device: u64,
    inode: u64,
};

/// Extracts `(device, inode)` from an already-opened FD to bind `VerifiedMount` to a real host inode.
pub fn statFdDeviceInode(fd: std.posix.fd_t) kernel_error.Error!DeviceInode {
    if (builtin.os.tag == .linux) {
        const linux = std.os.linux;
        var stx = std.mem.zeroes(linux.Statx);
        const rc = linux.statx(fd, "", linux.AT.EMPTY_PATH, .{ .INO = true }, &stx);
        switch (linux.errno(rc)) {
            .SUCCESS => {
                const dev = (@as(u64, stx.dev_major) << 32) | @as(u64, stx.dev_minor);
                return .{ .device = dev, .inode = stx.ino };
            },
            .ACCES, .PERM => return error.Eperm,
            .NOENT => return error.Enoent,
            else => return error.Einternal,
        }
    } else if (std.posix.Stat != void) {
        const posix = std.posix;
        const fstat_fn = if (posix.lfs64_abi) posix.system.fstat64 else posix.system.fstat;
        var st = std.mem.zeroes(posix.Stat);
        switch (posix.errno(fstat_fn(fd, &st))) {
            .SUCCESS => {
                return .{
                    .device = @intCast(st.dev),
                    .inode = @intCast(st.ino),
                };
            },
            .ACCES, .PERM => return error.Eperm,
            .NOENT => return error.Enoent,
            else => return error.Einternal,
        }
    } else {
        return error.Einternal;
    }
}

/// Opens `raw_path`, resolves its canonical symlink-free `realpath`, and binds `(device, inode)`.
pub fn verifyMountDir(
    io: std.Io,
    gpa: std.mem.Allocator,
    raw_path: []const u8,
    mode: core.MountMode,
) (kernel_error.Error || std.mem.Allocator.Error)!core.VerifiedMount {
    if (raw_path.len == 0 or std.mem.indexOfScalar(u8, raw_path, 0) != null) {
        return error.Eperm;
    }

    var dir = std.Io.Dir.cwd().openDir(io, raw_path, .{ .follow_symlinks = true }) catch |err| switch (err) {
        error.FileNotFound => return error.Enoent,
        error.AccessDenied, error.PermissionDenied, error.NotDir, error.SymLinkLoop => return error.Eperm,
        else => return error.Einternal,
    };
    defer dir.close(io);

    var real_buf: [std.Io.Dir.max_path_bytes]u8 = undefined;
    const real_len = dir.realPath(io, &real_buf) catch |err| switch (err) {
        error.AccessDenied, error.PermissionDenied, error.SymLinkLoop => return error.Eperm,
        error.FileNotFound => return error.Enoent,
        else => return error.Einternal,
    };

    const norm_path = try core.fs_scope.normalizeAbsolute(gpa, real_buf[0..real_len]);
    errdefer gpa.free(norm_path);

    const dev_ino = try statFdDeviceInode(dir.handle);
    return .{
        .path = norm_path,
        .device = dev_ino.device,
        .inode = dev_ino.inode,
        .mode = mode,
    };
}

/// Safely reads up to `min(max_bytes, MAX_SAFE_READ_BYTES)` bytes starting at `offset`
/// for `target_path` (relative to `fs_scope.cwd` or absolute), blocking `..`, NUL, and
/// symlink escapes out of `fs_scope` via pre-open & post-open `realpath` checks.
pub fn safeReadSlice(
    io: std.Io,
    gpa: std.mem.Allocator,
    fs_scope: core.FsScope,
    target_path: []const u8,
    offset: u64,
    max_bytes: u32,
) (kernel_error.Error || std.mem.Allocator.Error)!SafeReadSlice {
    if (target_path.len == 0 or std.mem.indexOfScalar(u8, target_path, 0) != null) {
        return error.Eperm;
    }

    const candidate_abs = if (target_path[0] == '/')
        try core.fs_scope.normalizeAbsolute(gpa, target_path)
    else blk: {
        if (fs_scope.cwd.len == 0 or !core.fs_scope.isValidNormalizedAbsolute(fs_scope.cwd)) {
            return error.Eperm;
        }
        const joined = if (std.mem.eql(u8, fs_scope.cwd, "/"))
            try std.fmt.allocPrint(gpa, "/{s}", .{target_path})
        else
            try std.fmt.allocPrint(gpa, "{s}/{s}", .{ fs_scope.cwd, target_path });
        defer gpa.free(joined);
        break :blk try core.fs_scope.normalizeAbsolute(gpa, joined);
    };
    defer gpa.free(candidate_abs);

    // 1. Pre-open lexical boundary check
    _ = try fs_scope.checkNormalizedPath(candidate_abs, false);

    // 2. Canonicalize symlinks via realPath BEFORE opening the file
    const real_norm = blk: {
        const real_z = std.Io.Dir.cwd().realPathFileAlloc(io, candidate_abs, gpa) catch |err| switch (err) {
            error.FileNotFound => return error.Enoent,
            error.AccessDenied, error.PermissionDenied, error.SymLinkLoop => return error.Eperm,
            else => return error.Einternal,
        };
        defer gpa.free(real_z);
        break :blk try core.fs_scope.normalizeAbsolute(gpa, real_z);
    };
    errdefer gpa.free(real_norm);

    _ = try fs_scope.checkNormalizedPath(real_norm, false);

    // 3. Open read-only and verify FD realpath & regular file kind (blocks TOCTOU symlink swap)
    var file = std.Io.Dir.openFileAbsolute(io, real_norm, .{ .mode = .read_only }) catch |err| switch (err) {
        error.FileNotFound => return error.Enoent,
        error.AccessDenied, error.PermissionDenied, error.IsDir, error.SymLinkLoop => return error.Eperm,
        else => return error.Einternal,
    };
    defer file.close(io);

    var fd_real_buf: [std.Io.Dir.max_path_bytes]u8 = undefined;
    const fd_real_len = file.realPath(io, &fd_real_buf) catch return error.Eperm;
    const fd_real_norm = try core.fs_scope.normalizeAbsolute(gpa, fd_real_buf[0..fd_real_len]);
    defer gpa.free(fd_real_norm);
    _ = try fs_scope.checkNormalizedPath(fd_real_norm, false);

    const st = file.stat(io) catch return error.Einternal;
    if (st.kind != .file) return error.Eperm;

    const total_bytes = st.size;
    if (offset >= total_bytes or max_bytes == 0) {
        return .{
            .resolved_path = real_norm,
            .total_bytes = total_bytes,
            .eof = offset >= total_bytes,
            .data = try gpa.alloc(u8, 0),
        };
    }

    const remaining = total_bytes - offset;
    const wanted: usize = @min(@as(usize, @min(@as(u64, max_bytes), remaining)), MAX_SAFE_READ_BYTES);
    const data = try gpa.alloc(u8, wanted);
    errdefer gpa.free(data);

    const got = file.readPositionalAll(io, data, offset) catch return error.Einternal;
    const final_data = if (got == data.len) data else blk: {
        const shrunk = try gpa.realloc(data, got);
        break :blk shrunk;
    };

    return .{
        .resolved_path = real_norm,
        .total_bytes = total_bytes,
        .eof = offset + got >= total_bytes,
        .data = final_data,
    };
}

test "verifyMountDir binds realpath device/inode and safeReadSlice blocks symlink escapes" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();

    try tmp.dir.createDirPath(io, "allowed/sub");
    try tmp.dir.createDirPath(io, "secret");
    try tmp.dir.writeFile(io, .{ .sub_path = "allowed/sub/hello.txt", .data = "hello-octoii-world" });
    try tmp.dir.writeFile(io, .{ .sub_path = "secret/top.txt", .data = "DO_NOT_LEAK" });

    // Resolve tmp real paths to simulate host mount + external directory
    const allowed_raw = try tmp.dir.realPathFileAlloc(io, "allowed", gpa);
    defer gpa.free(allowed_raw);
    const secret_raw = try tmp.dir.realPathFileAlloc(io, "secret/top.txt", gpa);
    defer gpa.free(secret_raw);

    // Create symlink inside `allowed/` pointing outside to `secret/top.txt`
    try tmp.dir.symLink(io, secret_raw, "allowed/escape_link", .{});

    var mount = try verifyMountDir(io, gpa, allowed_raw, .read_only);
    defer mount.deinit(gpa);
    try std.testing.expect(mount.inode != 0);
    try std.testing.expectEqualStrings(allowed_raw, mount.path);

    const scope: core.FsScope = .{
        .cwd = mount.path,
        .mounts = (&mount)[0..1],
    };

    // Valid relative read within FsScope
    var slice = try safeReadSlice(io, gpa, scope, "sub/hello.txt", 6, 6);
    defer slice.deinit(gpa);
    try std.testing.expectEqualStrings("octoii", slice.data);
    try std.testing.expectEqual(@as(u64, 18), slice.total_bytes);
    try std.testing.expect(!slice.eof);

    // Lexical traversal rejected
    try std.testing.expectError(error.Eperm, safeReadSlice(io, gpa, scope, "../secret/top.txt", 0, 100));

    // Symlink escape rejected BEFORE reading secret file
    const link_abs = try std.fmt.allocPrint(gpa, "{s}/escape_link", .{mount.path});
    defer gpa.free(link_abs);
    try std.testing.expectError(error.Eperm, safeReadSlice(io, gpa, scope, link_abs, 0, 100));
    try std.testing.expectError(error.Eperm, safeReadSlice(io, gpa, scope, "escape_link", 0, 100));
}
