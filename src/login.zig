//! User-only credential storage. No secrets enter the Thread or event log.
const std = @import("std");
const Io = std.Io;
const Allocator = std.mem.Allocator;
const max_file = 256 * 1024;
const native = @import("builtin").os.tag == .linux or @import("builtin").os.tag == .macos;

fn readSecret(io: Io, buf: []u8) ![]const u8 {
    if (!native) return error.UnsupportedPlatform;
    const input = Io.File.stdin();
    const output = Io.File.stdout();
    if (!try input.isTty(io) or !try output.isTty(io)) return error.InteractiveTerminalRequired;
    const old = try std.posix.tcgetattr(input.handle);
    var mode = old;
    mode.lflag.ECHO = false;
    mode.lflag.ICANON = false;
    mode.lflag.ISIG = false;
    mode.cc[@backingInt(std.posix.V.MIN)] = 1;
    mode.cc[@backingInt(std.posix.V.TIME)] = 0;
    try std.posix.tcsetattr(input.handle, .FLUSH, mode);
    defer std.posix.tcsetattr(input.handle, .FLUSH, old) catch {};
    try output.writeStreamingAll(io, "API key (hidden, empty cancels): ");
    defer output.writeStreamingAll(io, "\n") catch {};
    var n: usize = 0;
    while (true) {
        var byte: [1]u8 = undefined;
        if (try input.readStreaming(io, &.{&byte}) == 0) return error.LoginCancelled;
        switch (byte[0]) {
            3, 4, 27 => return error.LoginCancelled,
            10, 13 => return if (n == 0) error.LoginCancelled else buf[0..n],
            8, 127 => n -|= 1,
            33...126 => {
                if (n == buf.len) return error.InvalidCredentials;
                buf[n] = byte[0];
                n += 1;
            },
            else => return error.InvalidCredentials,
        }
    }
}

fn save(gpa: Allocator, io: Io, dir: Io.Dir, provider: []const u8, endpoint: []const u8, key: []const u8) !void {
    if (!std.mem.startsWith(u8, endpoint, "https://")) return error.InsecureEndpoint;
    const lock = try dir.createFile(io, "auth.lock", .{ .truncate = false, .lock = .exclusive, .lock_nonblocking = true, .permissions = .fromMode(0o600) });
    defer lock.close(io);
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const a = arena.allocator();
    var records: std.json.Value = .{ .object = .empty };
    if (dir.openFile(io, "auth.json", .{ .follow_symlinks = false, .allow_directory = false })) |file| {
        defer file.close(io);
        const stat = try file.stat(io);
        if (stat.kind != .file or stat.size > max_file) return error.InvalidCredentials;
        const data = try a.alloc(u8, @intCast(stat.size));
        defer std.crypto.secureZero(u8, data);
        if (try file.readPositionalAll(io, data, 0) != data.len) return error.InvalidCredentials;
        records = try std.json.parseFromSliceLeaky(std.json.Value, a, data, .{ .allocate = .alloc_always });
        if (records != .object) return error.InvalidCredentials;
    } else |err| switch (err) {
        error.FileNotFound => {},
        else => return err,
    }
    var record: std.json.Value = .{ .object = .empty };
    try record.object.put(a, "baseUrl", .{ .string = endpoint });
    try record.object.put(a, "apiKey", .{ .string = key });
    try records.object.put(a, provider, record);
    const bytes = try std.json.Stringify.valueAlloc(a, records, .{});
    defer std.crypto.secureZero(u8, bytes);
    if (bytes.len > max_file) return error.InvalidCredentials;
    var temp = try dir.createFileAtomic(io, "auth.json", .{ .replace = true, .permissions = .fromMode(0o600) });
    defer temp.deinit(io);
    try temp.file.writeStreamingAll(io, bytes);
    try temp.file.sync(io);
    try temp.replace(io);
    const directory: Io.File = .{ .handle = dir.handle, .flags = .{ .nonblocking = false } };
    try directory.sync(io);
}

pub fn prompt(gpa: Allocator, io: Io, home: Io.Dir, provider: []const u8, endpoint: []const u8) !void {
    if (!native) return error.UnsupportedPlatform;
    if (!std.mem.startsWith(u8, endpoint, "https://")) return error.InsecureEndpoint;
    for ([_][]const u8{ provider, endpoint }) |label| {
        if (label.len == 0 or label.len > 2048) return error.InvalidProvider;
        for (label) |byte| if (byte < 33 or byte > 126) return error.InvalidProvider;
    }
    const line = try std.fmt.allocPrint(gpa, "Save credentials for {s} at {s}\n", .{ provider, endpoint });
    defer gpa.free(line);
    try Io.File.stdout().writeStreamingAll(io, line);
    var secret: [4096]u8 = undefined;
    defer std.crypto.secureZero(u8, &secret);
    const key = try readSecret(io, &secret);
    const dir = try home.openDir(io, ".octoii", .{ .follow_symlinks = false, .iterate = true });
    defer dir.close(io);
    try save(gpa, io, dir, provider, endpoint, key);
}

test "atomic credential updates retain other providers and reject insecure URLs" {
    if (!native) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try save(t.allocator, t.io, tmp.dir, "a", "https://a.example", "first");
    try save(t.allocator, t.io, tmp.dir, "b", "https://b.example", "second");
    try t.expectError(error.InsecureEndpoint, save(t.allocator, t.io, tmp.dir, "a", "http://a.example", "third"));
    const bytes = try tmp.dir.readFileAlloc(t.io, "auth.json", t.allocator, .limited(max_file));
    defer t.allocator.free(bytes);
    try t.expect(std.mem.indexOf(u8, bytes, "first") != null and std.mem.indexOf(u8, bytes, "second") != null);
    try t.expectEqual(0, (try tmp.dir.statFile(t.io, "auth.json", .{})).permissions.toMode() & 0o077);
}
