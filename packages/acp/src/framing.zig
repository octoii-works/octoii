//! Bounded NDJSON framing for ACP v2 over stdio, pipes, and memory transports.
//! Pure portable Zig: no platform-specific I/O or host dependencies.
const std = @import("std");
const Allocator = std.mem.Allocator;

pub const default_max_frame_bytes: usize = 16 * 1024 * 1024;

pub const FrameError = error{
    FrameTooLarge,
    InvalidUtf8,
    InvalidFrame,
    OutOfMemory,
};

/// Validates a single decoded NDJSON line (without trailing '\n').
/// Strips a single trailing '\r' for CRLF compatibility.
/// Returns null for blank lines, which are skipped on input.
pub fn decodeLine(raw: []const u8, max_bytes: usize) FrameError!?[]const u8 {
    if (raw.len > max_bytes) return error.FrameTooLarge;
    const line = if (raw.len > 0 and raw[raw.len - 1] == '\r') raw[0 .. raw.len - 1] else raw;
    if (line.len == 0) return null;
    var only_ws = true;
    for (line) |b| {
        if (b == 0 or b == '\n' or b == '\r') return error.InvalidFrame;
        if (b != ' ' and b != '\t') only_ws = false;
    }
    if (only_ws) return null;
    if (!std.unicode.utf8ValidateSlice(line)) return error.InvalidUtf8;
    return line;
}

/// Validates and encodes a single JSON-RPC payload as a LF-terminated NDJSON frame.
pub fn encodeFrame(a: Allocator, payload: []const u8, max_bytes: usize) FrameError![]u8 {
    if (payload.len == 0) return error.InvalidFrame;
    if (payload.len > max_bytes) return error.FrameTooLarge;
    for (payload) |b| {
        if (b == 0 or b == '\n' or b == '\r') return error.InvalidFrame;
    }
    if (!std.unicode.utf8ValidateSlice(payload)) return error.InvalidUtf8;
    const out = try a.alloc(u8, payload.len + 1);
    @memcpy(out[0..payload.len], payload);
    out[payload.len] = '\n';
    return out;
}

/// Writes one validated LF-terminated NDJSON frame to a writer.
pub fn writeFrame(writer: *std.Io.Writer, payload: []const u8, max_bytes: usize) !void {
    if (payload.len == 0) return error.InvalidFrame;
    if (payload.len > max_bytes) return error.FrameTooLarge;
    for (payload) |b| {
        if (b == 0 or b == '\n' or b == '\r') return error.InvalidFrame;
    }
    if (!std.unicode.utf8ValidateSlice(payload)) return error.InvalidUtf8;
    try writer.writeAll(payload);
    try writer.writeByte('\n');
}

/// Bounded streaming line reader over std.Io.Reader.
/// Never buffers more than `max_bytes + 1` bytes per frame.
pub const Reader = struct {
    source: *std.Io.Reader,
    max_bytes: usize = default_max_frame_bytes,

    /// Reads the next non-blank NDJSON frame owned by `a`, or null on clean EOF.
    pub fn next(self: *Reader, a: Allocator) !?[]u8 {
        var line: std.ArrayList(u8) = .empty;
        defer line.deinit(a);
        while (true) {
            line.clearRetainingCapacity();
            var saw_any = false;
            while (true) {
                const byte = self.source.takeByte() catch |err| switch (err) {
                    error.EndOfStream => break,
                    else => return err,
                };
                saw_any = true;
                if (byte == '\n') break;
                if (line.items.len >= self.max_bytes + 1) {
                    // Drain remainder of oversized line so framing stays aligned if caller recovers.
                    while (true) {
                        const skip = self.source.takeByte() catch |err| switch (err) {
                            error.EndOfStream => break,
                            else => return err,
                        };
                        if (skip == '\n') break;
                    }
                    return error.FrameTooLarge;
                }
                try line.append(a, byte);
            }
            if (!saw_any and line.items.len == 0) return null;
            const valid = try decodeLine(line.items, self.max_bytes);
            if (valid) |slice| {
                return try a.dupe(u8, slice);
            }
        }
    }
};

test "NDJSON framing handles LF, CRLF, blank lines, bounds and invalid bytes" {
    const t = std.testing;
    const raw = "\n   \r\n{\"jsonrpc\":\"2.0\",\"id\":1}\r\n{\"jsonrpc\":\"2.0\",\"id\":2}\n";
    var src = std.Io.Reader.fixed(raw);
    var r: Reader = .{ .source = &src, .max_bytes = 64 };

    const f1 = (try r.next(t.allocator)).?;
    defer t.allocator.free(f1);
    try t.expectEqualStrings("{\"jsonrpc\":\"2.0\",\"id\":1}", f1);

    const f2 = (try r.next(t.allocator)).?;
    defer t.allocator.free(f2);
    try t.expectEqualStrings("{\"jsonrpc\":\"2.0\",\"id\":2}", f2);

    try t.expectEqual(null, try r.next(t.allocator));

    // Oversized frame is rejected and stream recovers for next frame.
    const over = "aaaaaaaaaaaaaaaaaaaa\n{\"ok\":true}\n";
    var over_src = std.Io.Reader.fixed(over);
    var over_r: Reader = .{ .source = &over_src, .max_bytes = 16 };
    try t.expectError(error.FrameTooLarge, over_r.next(t.allocator));
    const after = (try over_r.next(t.allocator)).?;
    defer t.allocator.free(after);
    try t.expectEqualStrings("{\"ok\":true}", after);

    // Encode checks.
    const encoded = try encodeFrame(t.allocator, "{\"a\":1}", 32);
    defer t.allocator.free(encoded);
    try t.expectEqualStrings("{\"a\":1}\n", encoded);
    try t.expectError(error.InvalidFrame, encodeFrame(t.allocator, "a\nb", 32));
    try t.expectError(error.InvalidFrame, encodeFrame(t.allocator, "", 32));
    try t.expectError(error.FrameTooLarge, encodeFrame(t.allocator, "123456789", 4));
    try t.expectError(error.InvalidUtf8, decodeLine(&.{ 0xff, 0xfe }, 32));
}

test "fuzz bounded NDJSON framing decoder and reader" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var buf: [2048]u8 = undefined;
            const raw = buf[0..smith.slice(&buf)];
            _ = decodeLine(raw, 256) catch {};
            var src = std.Io.Reader.fixed(raw);
            var r: Reader = .{ .source = &src, .max_bytes = 256 };
            for (0..32) |_| {
                const frame = r.next(std.testing.allocator) catch break;
                if (frame) |f| {
                    defer std.testing.allocator.free(f);
                    std.debug.assert(f.len <= 256);
                    std.debug.assert(std.unicode.utf8ValidateSlice(f));
                } else break;
            }
        }
    }.check, .{});
}
