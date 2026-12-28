//! An owned POSIX namespace. Readers snapshot the opened contents.
const std = @import("std");
const env = @import("../env.zig");
const Allocator = std.mem.Allocator;
const Io = std.Io;

pub const MemoryFS = struct {
    gpa: Allocator,
    files: std.StringHashMapUnmanaged([]const u8) = .empty,
    mutex: Io.Mutex = .init,
    data_lock: Io.Mutex = .init,

    pub fn interface(self: *MemoryFS, id: []const u8) env.FileSystem {
        return .{ .id = id, .context = self, .mutex = &self.mutex, .open_file = openFile, .open_dir = openDir, .write = write, .stat = stat, .realpath = realpath };
    }
    pub fn deinit(self: *MemoryFS) void {
        var it = self.files.iterator();
        while (it.next()) |entry| {
            self.gpa.free(entry.key_ptr.*);
            self.gpa.free(entry.value_ptr.*);
        }
        self.files.deinit(self.gpa);
        self.* = undefined;
    }
    fn cast(ctx: *anyopaque) *MemoryFS {
        return @ptrCast(@alignCast(ctx));
    }
    fn write(ctx: *anyopaque, io: Io, path: []const u8, data: []const u8) !void {
        const self = cast(ctx);
        const key = try std.fs.path.resolveAllocPosix(self.gpa, &.{path});
        errdefer self.gpa.free(key);
        const copy = try self.gpa.dupe(u8, data);
        errdefer self.gpa.free(copy);
        try self.data_lock.lock(io);
        defer self.data_lock.unlock(io);
        if (self.info(key)) |v| if (v.kind == .directory) return error.IsDirectory;
        var parent = std.fs.path.dirnamePosix(key);
        while (parent) |dir| : (parent = std.fs.path.dirnamePosix(dir)) {
            if (self.files.contains(dir)) return error.NotDirectory;
        }
        const entry = try self.files.getOrPut(self.gpa, key);
        if (entry.found_existing) {
            self.gpa.free(key);
            self.gpa.free(entry.value_ptr.*);
        }
        entry.value_ptr.* = copy;
    }
    fn child(root: []const u8, path: []const u8) ?[]const u8 {
        if (root.len == 1) return path[1..];
        if (path.len <= root.len or path[root.len] != '/' or !std.mem.startsWith(u8, path, root)) return null;
        return path[root.len + 1 ..];
    }
    fn info(self: *MemoryFS, path: []const u8) ?env.Info {
        if (self.files.get(path)) |data| return .{ .kind = .file, .size = data.len };
        var it = self.files.keyIterator();
        while (it.next()) |key| if (child(path, key.*) != null) return .{ .kind = .directory, .size = 0 };
        return if (path.len == 1) .{ .kind = .directory, .size = 0 } else null;
    }
    fn stat(ctx: *anyopaque, io: Io, path: []const u8) !env.Info {
        const self = cast(ctx);
        const key = try std.fs.path.resolveAllocPosix(self.gpa, &.{path});
        defer self.gpa.free(key);
        try self.data_lock.lock(io);
        defer self.data_lock.unlock(io);
        return self.info(key) orelse error.FileNotFound;
    }
    fn realpath(ctx: *anyopaque, io: Io, path: []const u8, buf: []u8) ![]const u8 {
        _ = try stat(ctx, io, path);
        const key = try std.fs.path.resolveAllocPosix(cast(ctx).gpa, &.{path});
        defer cast(ctx).gpa.free(key);
        if (key.len > buf.len) return error.NameTooLong;
        @memcpy(buf[0..key.len], key);
        return buf[0..key.len];
    }
    fn openFile(ctx: *anyopaque, io: Io, a: Allocator, path: []const u8) !env.FileReader {
        const self = cast(ctx);
        const key = try std.fs.path.resolveAllocPosix(a, &.{path});
        const copy = try a.create([]const u8);
        try self.data_lock.lock(io);
        defer self.data_lock.unlock(io);
        const data = self.files.get(key) orelse return if (self.info(key) != null) error.IsDirectory else error.FileNotFound;
        copy.* = try a.dupe(u8, data);
        return .{ .context = @ptrCast(copy), .read_fn = read, .close_fn = close };
    }
    fn read(ctx: *anyopaque, _: Io, offset: u64, buf: []u8) !usize {
        const data: *[]const u8 = @ptrCast(@alignCast(ctx));
        if (offset >= data.len) return 0;
        const src = data.*[@intCast(offset)..];
        const n = @min(buf.len, src.len);
        @memcpy(buf[0..n], src[0..n]);
        return n;
    }
    fn close(_: *anyopaque, _: Io) void {}
    const Cursor = struct { names: std.StringArrayHashMapUnmanaged(env.Kind) = .empty, index: usize = 0 };
    fn openDir(ctx: *anyopaque, io: Io, a: Allocator, path: []const u8) !env.DirReader {
        const self = cast(ctx);
        const root = try std.fs.path.resolveAllocPosix(a, &.{path});
        const cursor = try a.create(Cursor);
        cursor.* = .{};
        try self.data_lock.lock(io);
        defer self.data_lock.unlock(io);
        const dir = self.info(root) orelse return error.FileNotFound;
        if (dir.kind != .directory) return error.NotDirectory;
        var it = self.files.keyIterator();
        while (it.next()) |key| {
            const rel = child(root, key.*) orelse continue;
            const slash = std.mem.findScalar(u8, rel, '/');
            if (cursor.names.count() >= 16384) return error.SearchBudgetExceeded;
            const name = rel[0 .. slash orelse rel.len];
            if (!cursor.names.contains(name)) try cursor.names.put(a, try a.dupe(u8, name), if (slash != null) .directory else .file);
        }
        return .{ .context = cursor, .next_fn = next, .close_fn = close };
    }
    fn next(ctx: *anyopaque, _: Io) !?env.DirEntry {
        const cursor: *Cursor = @ptrCast(@alignCast(ctx));
        if (cursor.index >= cursor.names.count()) return null;
        defer cursor.index += 1;
        return .{ .name = cursor.names.keys()[cursor.index], .kind = cursor.names.values()[cursor.index] };
    }
};
