//! Borrowed execution capabilities. Resource owners outlive all calls.
const std = @import("std");
const Io = std.Io;
const Allocator = std.mem.Allocator;
pub const Shell = @import("env/shell.zig").Shell;
pub const PathStyle = enum { posix, windows };
pub const Kind = enum { file, directory, symlink, other };
pub const Info = struct { kind: Kind, size: u64 };
pub const DirEntry = struct { name: []const u8, kind: Kind };

pub const FileReader = struct {
    context: *anyopaque,
    read_fn: *const fn (*anyopaque, Io, u64, []u8) anyerror!usize,
    close_fn: *const fn (*anyopaque, Io) void,

    pub fn read(self: FileReader, io: Io, offset: u64, buf: []u8) !usize {
        _ = try std.math.add(u64, offset, buf.len);
        try io.checkCancel();
        var n: usize = 0;
        while (n < buf.len) {
            const got = try self.read_fn(self.context, io, offset + n, buf[n..]);
            // A backend may defer cancellation until it releases the buffer.
            // Observe it even if this transfer reached EOF.
            try io.checkCancel();
            if (got == 0) break;
            if (got > buf.len - n) return error.InvalidRead;
            n += got;
        }
        return n;
    }
    pub fn close(self: FileReader, io: Io) void {
        self.close_fn(self.context, io);
    }
};

pub const DirReader = struct {
    context: *anyopaque,
    next_fn: *const fn (*anyopaque, Io) anyerror!?DirEntry,
    close_fn: *const fn (*anyopaque, Io) void,

    pub fn next(self: DirReader, io: Io) !?DirEntry {
        try io.checkCancel();
        const entry = try self.next_fn(self.context, io);
        try io.checkCancel();
        return entry;
    }
    pub fn close(self: DirReader, io: Io) void {
        self.close_fn(self.context, io);
    }
};

pub const FileSystem = struct {
    id: []const u8,
    path_style: PathStyle = .posix,
    context: *anyopaque,
    // All views of one writable namespace share this coordinator.
    mutex: *Io.Mutex,
    open_file: *const fn (*anyopaque, Io, Allocator, []const u8) anyerror!FileReader,
    open_dir: *const fn (*anyopaque, Io, Allocator, []const u8) anyerror!DirReader,
    write: ?*const fn (*anyopaque, Io, []const u8, []const u8) anyerror!void,
    stat: *const fn (*anyopaque, Io, []const u8) anyerror!Info,
    realpath: *const fn (*anyopaque, Io, []const u8, []u8) anyerror![]const u8,

    pub fn openFile(self: FileSystem, io: Io, arena: Allocator, path: []const u8) !FileReader {
        try io.checkCancel();
        return self.open_file(self.context, io, arena, path);
    }
    pub fn openDir(self: FileSystem, io: Io, arena: Allocator, path: []const u8) !DirReader {
        try io.checkCancel();
        return self.open_dir(self.context, io, arena, path);
    }
    pub fn readAll(self: FileSystem, io: Io, arena: Allocator, path: []const u8, limit: usize) ![]const u8 {
        const file = try self.openFile(io, arena, path);
        defer file.close(io);
        var bytes: std.ArrayList(u8) = .empty;
        var buf: [16384]u8 = undefined;
        while (true) {
            const n = try file.read(io, bytes.items.len, &buf);
            if (n > limit - bytes.items.len) return error.FileTooLarge;
            try bytes.appendSlice(arena, buf[0..n]);
            if (n < buf.len) return bytes.items;
        }
    }
};

pub const ExecutionEnv = struct {
    fs: FileSystem,
    shell: ?Shell = null,
    cwd: []const u8,
    root: ?[]const u8 = null,
    home: ?[]const u8 = null,
    platform: ?[]const u8 = null,

    pub fn clone(self: ExecutionEnv, a: Allocator) !ExecutionEnv {
        if (self.fs.id.len == 0 or self.fs.id.len > 1024) return error.InvalidEnvironment;
        for ([_]?[]const u8{ self.cwd, self.home, self.root }) |maybe| if (maybe) |path| {
            if (path.len == 0 or path.len > 4096 or std.mem.findScalar(u8, path, 0) != null or !std.unicode.utf8ValidateSlice(path) or
                (if (self.fs.path_style == .windows) !std.fs.path.isAbsoluteWindows(path) else !std.fs.path.isAbsolutePosix(path))) return error.InvalidPath;
        };
        if (self.platform) |v| if (v.len > 128 or !std.unicode.utf8ValidateSlice(v)) return error.InvalidEnvironment;
        var e = self;
        e.fs.id = try a.dupe(u8, self.fs.id);
        e.cwd = try a.dupe(u8, self.cwd);
        if (self.home) |v| e.home = try a.dupe(u8, v);
        if (self.root) |v| e.root = try a.dupe(u8, v);
        if (self.platform) |v| e.platform = try a.dupe(u8, v);
        if (self.shell) |sh| {
            if (sh.name.len == 0 or sh.binding.len == 0 or sh.binding.len > 4096 or sh.name.len > 1024) return error.InvalidEnvironment;
            e.shell.?.name = try a.dupe(u8, sh.name);
            e.shell.?.binding = try a.dupe(u8, sh.binding);
        }
        return e;
    }
    pub fn resolve(self: ExecutionEnv, a: Allocator, path: []const u8) ![]const u8 {
        if (path.len == 0 or path.len > 4096 or std.mem.findScalar(u8, path, 0) != null or
            !std.unicode.utf8ValidateSlice(path) or std.mem.startsWith(u8, path, "file://")) return error.InvalidPath;
        const windows = self.fs.path_style == .windows;
        if (if (windows) std.fs.path.isAbsoluteWindows(path) else std.fs.path.isAbsolutePosix(path)) return path;
        const tilde = path[0] == '~' and (path.len == 1 or path[1] == '/' or (windows and path[1] == '\\'));
        const base = if (tilde) self.home orelse return error.MissingHome else self.cwd;
        if (if (windows) !std.fs.path.isAbsoluteWindows(base) else !std.fs.path.isAbsolutePosix(base)) return error.InvalidPath;
        const relative = if (tilde) path[@min(2, path.len)..] else path;
        if (relative.len == 0 or std.mem.eql(u8, relative, ".")) return base;
        return join(a, self.fs.path_style, base, relative);
    }
};

pub fn join(a: Allocator, style: PathStyle, base: []const u8, name: []const u8) ![]const u8 {
    if (base.len == 0 or base.len > 4096) return error.InvalidPath;
    const last = base[base.len - 1];
    const sep: []const u8 = if (last == '/' or (style == .windows and last == '\\')) "" else if (style == .windows) "\\" else "/";
    const prefix = base.len + sep.len;
    if (prefix > 4096 or name.len > 4096 - prefix) return error.InvalidPath;
    return std.mem.concat(a, u8, &.{ base, sep, name });
}
