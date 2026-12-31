const std = @import("std");
const env = @import("octoii_core").env;
const Io = std.Io;
const Allocator = std.mem.Allocator;

pub const NativeFS = struct {
    mutex: Io.Mutex = .init,

    pub fn interface(self: *NativeFS, id: []const u8) env.FileSystem {
        return .{ .id = id, .context = self, .mutex = &self.mutex, .path_style = if (@import("builtin").os.tag == .windows) .windows else .posix, .open_file = openFile, .open_dir = openDir, .write = write, .stat = stat, .realpath = realpath };
    }

    fn openFile(_: *anyopaque, io: Io, a: Allocator, path: []const u8) !env.FileReader {
        const file = try a.create(Io.File);
        file.* = Io.Dir.openFileAbsolute(io, path, .{}) catch |err| {
            if (err == error.FileNotFound and @import("attachments.zig").expired(io, path)) return error.OutputExpired;
            return err;
        };
        errdefer file.close(io);
        switch ((try file.stat(io)).kind) {
            .file => {},
            .directory => return error.IsDirectory,
            else => return error.NotRegularFile,
        }
        return .{ .context = file, .read_fn = read, .close_fn = closeFile };
    }
    fn read(ctx: *anyopaque, io: Io, offset: u64, buf: []u8) !usize {
        const file: *Io.File = @ptrCast(@alignCast(ctx));
        return file.readPositionalAll(io, buf, offset);
    }
    fn closeFile(ctx: *anyopaque, io: Io) void {
        const file: *Io.File = @ptrCast(@alignCast(ctx));
        file.close(io);
    }
    const Cursor = struct { dir: Io.Dir, it: Io.Dir.Iterator };
    fn openDir(_: *anyopaque, io: Io, a: Allocator, path: []const u8) !env.DirReader {
        const cur = try a.create(Cursor);
        cur.dir = try Io.Dir.openDirAbsolute(io, path, .{ .iterate = true });
        cur.it = cur.dir.iterate();
        return .{ .context = cur, .next_fn = next, .close_fn = closeDir };
    }
    fn kind(k: Io.File.Kind) env.Kind {
        return switch (k) {
            .file => .file,
            .directory => .directory,
            .sym_link => .symlink,
            else => .other,
        };
    }
    fn next(ctx: *anyopaque, io: Io) !?env.DirEntry {
        const cur: *Cursor = @ptrCast(@alignCast(ctx));
        const item = try cur.it.next(io) orelse return null;
        return .{ .name = item.name, .kind = kind(item.kind) };
    }
    fn closeDir(ctx: *anyopaque, io: Io) void {
        const cur: *Cursor = @ptrCast(@alignCast(ctx));
        cur.dir.close(io);
    }
    fn stat(_: *anyopaque, io: Io, path: []const u8) !env.Info {
        const info = try Io.Dir.cwd().statFile(io, path, .{ .follow_symlinks = false });
        return .{ .kind = kind(info.kind), .size = info.size };
    }
    fn write(_: *anyopaque, io: Io, path: []const u8, bytes: []const u8) !void {
        if (std.fs.path.dirname(path)) |parent| try Io.Dir.cwd().createDirPath(io, parent);
        try Io.Dir.cwd().writeFile(io, .{ .sub_path = path, .data = bytes });
    }
    fn realpath(_: *anyopaque, io: Io, path: []const u8, buf: []u8) ![]const u8 {
        return buf[0..try Io.Dir.realPathFileAbsolute(io, path, buf)];
    }
};
