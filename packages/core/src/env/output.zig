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
    byte_limit: usize = max_bytes,
    line_limit: usize = max_lines,
    boundary: bool = true,
    finished: bool = false,
    keep_inline: bool = true,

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
        if (self.file) |file| {
            // No output was returned, for example if process startup failed.
            self.discard(io, file) catch {};
            file.close(io);
        }
        if (self.path) |p| gpa.free(p);
        self.* = undefined;
    }

    pub fn push(self: *Capture, io: Io, bytes: []const u8) !void {
        if (self.finished) return error.CaptureFinished;
        if (bytes.len == 0) return;
        const total = try std.math.add(u64, self.bytes, bytes.len);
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

    fn checkedSize(self: *Capture, io: Io, file: Io.File) !u64 {
        const held = try file.stat(io);
        if (held.kind != .file or held.nlink != 1) return error.Corrupt;
        const named = Io.Dir.cwd().statFile(io, self.path orelse return error.Corrupt, .{ .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound => return error.Corrupt,
            else => return err,
        };
        if (named.kind != .file or named.inode != held.inode or named.size != held.size) return error.Corrupt;
        return held.size;
    }

    fn seal(self: *Capture, io: Io, file: Io.File) !void {
        try file.sync(io);
        if (try self.checkedSize(io, file) != self.bytes) return error.Corrupt;
    }

    fn discard(self: *Capture, io: Io, file: Io.File) !void {
        // Only unlink the file opened for this capture, never a replacement.
        _ = try self.checkedSize(io, file);
        try Io.Dir.cwd().deleteFile(io, self.path.?);
    }

    pub fn finish(self: *Capture, gpa: Allocator, io: Io, code: ?u8) !Output {
        if (self.finished) return error.CaptureFinished;
        self.finished = true;
        const n: usize = @intCast(@min(self.bytes, max_bytes));
        const data = self.tail[0..n];
        if (self.bytes >= max_bytes) std.mem.rotate(u8, data, self.end);
        const trailing = n > 0 and data[n - 1] == '\n';
        const total = self.newlines + @as(u64, @intFromBool(n != 0 and !trailing));
        const start = tailStart(data, self.byte_limit, self.line_limit, self.bytes <= n or self.boundary);
        const preview = data[start..];
        const binary = !std.unicode.utf8ValidateSlice(preview) or std.mem.findScalar(u8, preview, 0) != null;
        const truncated = self.bytes > preview.len or binary;
        if (self.file) |file| {
            if (self.failure == null) self.seal(io, file) catch |err| {
                try io.checkCancel();
                self.failure = err;
            };
            if (self.failure != null or (!truncated and !self.keep_inline)) {
                self.discard(io, file) catch |err| {
                    try io.checkCancel();
                    if (self.failure == null) self.failure = err;
                };
            }
            file.close(io);
            self.file = null;
        }
        const text = try gpa.dupe(u8, if (binary) "[Binary output omitted]" else preview);
        const path = if (self.failure == null and (truncated or self.keep_inline)) self.path else null;
        if (path != null) self.path = null;
        var digest: [32]u8 = undefined;
        self.hash.final(&digest);
        return .{ .id = self.id, .digest = digest, .text = text, .path = path, .exit_code = code, .truncated = truncated, .total_bytes = self.bytes, .total_lines = total, .save_error = self.failure };
    }
};

/// Keep complete lines when possible and a UTF-8 suffix of a single long line.
pub fn tailStart(data: []const u8, byte_limit: usize, line_limit: usize, boundary: bool) usize {
    const n = data.len;
    if (byte_limit == 0 or line_limit == 0) return n;
    const trailing = n > 0 and data[n - 1] == '\n';
    var start: usize = n -| byte_limit;
    const partial = if (start > 0) data[start - 1] != '\n' else !boundary;
    if (partial) {
        // Prefer whole lines, but keep a suffix of a single enormous line.
        if (std.mem.findScalar(u8, data[start .. n - @intFromBool(trailing)], '\n')) |pos| {
            start += pos + 1;
        } else {
            while (start < n and data[start] & 0xc0 == 0x80) start += 1;
        }
    }
    var lines: usize = @intFromBool(n > 0);
    var i = n - @intFromBool(trailing);
    while (i > start) {
        i -= 1;
        if (data[i] != '\n') continue;
        if (lines == line_limit) {
            start = i + 1;
            break;
        }
        lines += 1;
    }
    return start;
}

test "discarding an incomplete capture preserves a replacement at the same path" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var capture = try Capture.init(t.allocator, t.io, tmp.dir, 4);
    defer capture.deinit(t.allocator, t.io);
    try capture.push(t.io, "too long");
    const path = std.fs.path.basename(capture.path.?);
    try tmp.dir.rename(path, tmp.dir, "original", t.io);
    try tmp.dir.writeFile(t.io, .{ .sub_path = path, .data = "keep" });
    var result = try capture.finish(t.allocator, t.io, 7);
    defer result.deinit(t.allocator);
    try t.expectEqual(error.OutputFileLimit, result.save_error.?);
    try t.expectEqual(null, result.path);
    var buf: [8]u8 = undefined;
    try t.expectEqualStrings("keep", try tmp.dir.readFile(t.io, path, &buf));
}
