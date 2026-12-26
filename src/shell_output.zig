//! Stream raw bytes to a host-owned file. Only the bounded preview is model input.
const std = @import("std");
const Io = std.Io;
const Allocator = std.mem.Allocator;
pub const max_bytes = 50 * 1024;
pub const max_lines = 2000;
pub const default_file_limit = 64 * 1024 * 1024;

pub const Output = struct {
    text: []u8,
    path: ?[]u8,
    exit_code: ?u8,
    truncated: bool,
    id: [16]u8,
    digest: [32]u8,
    total_bytes: u64,
    total_lines: u64,
    save_error: ?anyerror,

    pub fn deinit(self: *Output, gpa: Allocator) void {
        gpa.free(self.text);
        if (self.path) |p| gpa.free(p);
        self.* = undefined;
    }

    pub fn result(self: Output) @import("thread.zig").Result {
        return .{
            .outcome = if (self.exit_code == 0) .ok else .failed,
            .exit_code = self.exit_code,
            .text = self.text,
            .truncated = self.truncated,
            .output_path = if (self.truncated and self.save_error == null) self.path else null,
        };
    }
};

pub const Capture = struct {
    file: ?Io.File = null,
    path: ?[]u8 = null,
    failure: ?anyerror = null,
    id: [16]u8 = @splat(0),
    hash: std.crypto.hash.Blake3 = std.crypto.hash.Blake3.init(.{}),
    limit: u64,
    bytes: u64 = 0,
    newlines: u64 = 0,
    tail: [max_bytes]u8 = undefined,
    end: usize = 0,
    first_err: ?u64 = null,
    boundary: bool = true,
    finished: bool = false,

    pub fn init(gpa: Allocator, io: Io, dir: Io.Dir, limit: u64) !Capture {
        var self: Capture = .{ .limit = @min(limit, default_file_limit) };
        self.open(gpa, io, dir) catch |err| switch (err) {
            error.OutOfMemory, error.Canceled => return err,
            else => self.failure = err,
        };
        return self;
    }

    fn open(self: *Capture, gpa: Allocator, io: Io, dir: Io.Dir) !void {
        var random: [16]u8 = undefined;
        io.random(&random);
        const name = "shell-" ++ std.fmt.bytesToHex(random, .lower) ++ ".out";
        const root = try dir.realPathFileAlloc(io, ".", gpa);
        defer gpa.free(root);
        if (!std.unicode.utf8ValidateSlice(root)) return error.InvalidPath;
        const path = try std.fs.path.join(gpa, &.{ root, name });
        errdefer gpa.free(path);
        self.file = try dir.createFile(io, name, .{ .exclusive = true, .permissions = .fromMode(0o600), .lock = .exclusive, .lock_nonblocking = true });
        self.id = random;
        self.path = path;
    }

    pub fn deinit(self: *Capture, gpa: Allocator, io: Io) void {
        if (self.file) |file| file.close(io);
        if (self.path) |p| gpa.free(p);
        self.* = undefined;
    }

    pub fn push(self: *Capture, io: Io, bytes: []const u8, stderr: bool) !void {
        if (self.finished) return error.CaptureFinished;
        if (bytes.len == 0) return;
        const total = try std.math.add(u64, self.bytes, bytes.len);
        if (stderr and self.first_err == null) self.first_err = self.bytes;
        if (self.file) |file| if (self.failure == null) {
            const n: usize = @intCast(@min(self.limit -| self.bytes, bytes.len));
            file.writeStreamingAll(io, bytes[0..n]) catch |err| {
                try io.checkCancel();
                self.failure = err;
            };
            if (n < bytes.len and self.failure == null) self.failure = error.OutputFileLimit;
        };
        self.hash.update(bytes);
        self.bytes = total;
        self.newlines += std.mem.countScalar(u8, bytes, '\n');
        if (self.bytes > max_bytes) {
            // Inspect the byte immediately before the new tail before overwriting it.
            self.boundary = if (bytes.len > max_bytes)
                bytes[bytes.len - max_bytes - 1] == '\n'
            else
                self.tail[(self.end + bytes.len - 1) % max_bytes] == '\n';
        }
        const last = bytes[bytes.len -| max_bytes..];
        const first = @min(last.len, max_bytes - self.end);
        @memcpy(self.tail[self.end..][0..first], last[0..first]);
        @memcpy(self.tail[0 .. last.len - first], last[first..]);
        self.end = (self.end + last.len) % max_bytes;
    }

    fn seal(self: *Capture, io: Io, file: Io.File) !void {
        try file.sync(io);
        const held = try file.stat(io);
        if (held.kind != .file or held.nlink != 1 or held.size != self.bytes) return error.Corrupt;
        const named = Io.Dir.cwd().statFile(io, self.path orelse return error.Corrupt, .{ .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound => return error.Corrupt,
            else => return err,
        };
        if (named.kind != .file or named.inode != held.inode or named.size != held.size) return error.Corrupt;
    }

    pub fn finish(self: *Capture, gpa: Allocator, io: Io, code: ?u8) !Output {
        if (self.finished) return error.CaptureFinished;
        self.finished = true;
        if (self.file) |file| {
            if (self.failure == null) self.seal(io, file) catch |err| {
                try io.checkCancel();
                self.failure = err;
            };
            file.close(io);
            self.file = null;
        }
        const n: usize = @intCast(@min(self.bytes, max_bytes));
        const data = self.tail[0..n];
        if (self.bytes >= max_bytes) std.mem.rotate(u8, data, self.end);
        const trailing = n > 0 and data[n - 1] == '\n';
        const total = self.newlines + @as(u64, @intFromBool(n != 0 and !trailing));
        var start: usize = 0;
        var partial = self.bytes > n and !self.boundary;
        if (partial) {
            // Prefer whole lines, but keep a suffix of a single enormous line.
            if (std.mem.findScalar(u8, data[0 .. n - @intFromBool(trailing)], '\n')) |pos| {
                start = pos + 1;
                partial = false;
            } else {
                while (start < n and data[start] & 0xc0 == 0x80) start += 1;
            }
        }
        var lines: usize = @intFromBool(n > 0);
        var i = n - @intFromBool(trailing);
        while (i > start) {
            i -= 1;
            if (data[i] != '\n') continue;
            if (lines == max_lines) {
                start = i + 1;
                break;
            }
            lines += 1;
        }
        const preview = data[start..];
        const binary = !std.unicode.utf8ValidateSlice(preview) or std.mem.findScalar(u8, preview, 0) != null;
        const truncated = self.bytes > preview.len or binary;
        var buf: std.ArrayList(u8) = .empty;
        defer buf.deinit(gpa);
        if (self.failure) |err| {
            try buf.print(gpa, "[Full output unavailable ({s}). Command exit status is independent.]\n", .{@errorName(err)});
        }
        if (truncated) {
            if (binary) {
                try buf.print(gpa, "[Binary output omitted, {d} bytes]", .{self.bytes});
            } else if (partial) {
                try buf.print(gpa, "[Last {d} bytes of line {d}, {d} bytes total]", .{ preview.len, total, self.bytes });
            } else {
                try buf.print(gpa, "[Lines {d}-{d} of {d}, {d} bytes total]", .{ total - lines + 1, total, total, self.bytes });
            }
            if (self.failure == null) try buf.appendSlice(gpa, " Full log in output_path. Search with grep or read a line range. Do not repeat the command to retrieve output.");
            try buf.append(gpa, '\n');
        }
        if (!binary) {
            if (!truncated and self.first_err != null) {
                const split: usize = @intCast(self.first_err.?);
                try buf.appendSlice(gpa, data[0..split]);
                try buf.appendSlice(gpa, "\n[stderr]\n");
                try buf.appendSlice(gpa, data[split..]);
            } else try buf.appendSlice(gpa, preview);
        }
        const text = try buf.toOwnedSlice(gpa);
        const path = if (self.failure == null) self.path else null;
        if (path != null) self.path = null;
        var digest: [32]u8 = undefined;
        self.hash.final(&digest);
        return .{ .id = self.id, .digest = digest, .text = text, .path = path, .exit_code = code, .truncated = truncated, .total_bytes = self.bytes, .total_lines = total, .save_error = self.failure };
    }
};

test "capture does not advertise a replaced path or accept bytes after sealing" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var capture = try Capture.init(t.allocator, t.io, tmp.dir, 100);
    defer capture.deinit(t.allocator, t.io);
    try capture.push(t.io, "abc", false);
    const name = std.fs.path.basenamePosix(capture.path.?);
    try tmp.dir.rename(name, tmp.dir, "previous", t.io);
    try tmp.dir.writeFile(t.io, .{ .sub_path = name, .data = "abc" });
    var out = try capture.finish(t.allocator, t.io, 0);
    defer out.deinit(t.allocator);
    try t.expectEqual(error.Corrupt, out.save_error.?);
    try t.expect(out.path == null);
    try t.expectEqual(0, out.exit_code.?);
    try t.expect(std.mem.endsWith(u8, out.text, "abc"));
    try t.expectError(error.CaptureFinished, capture.push(t.io, "extra", true));
    try t.expectError(error.CaptureFinished, capture.finish(t.allocator, t.io, 1));
}

test "an interrupted save preserves the partial file but does not return a full log" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var capture = try Capture.init(t.allocator, t.io, tmp.dir, 4);
    defer capture.deinit(t.allocator, t.io);
    try capture.push(t.io, "ab", false);
    try capture.push(t.io, "cdef", true);
    var out = try capture.finish(t.allocator, t.io, 7);
    defer out.deinit(t.allocator);
    try t.expectEqual(error.OutputFileLimit, out.save_error.?);
    try t.expect(out.path == null);
    const saved = try tmp.dir.readFileAlloc(t.io, capture.path.?, t.allocator, .limited(10));
    defer t.allocator.free(saved);
    try t.expectEqualStrings("abcd", saved);
    try t.expectEqual(6, out.total_bytes);
}
