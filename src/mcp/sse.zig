//! Bounded SSE framing shared by MCP POST responses and notification streams.
const std = @import("std");
const Io = std.Io;
const Text = []const u8;
const A = std.mem.Allocator;

pub const max_message = 2 * 1024 * 1024;
pub const max_wire = max_message + 65536;

pub const Resume = struct {
    bytes: [1024]u8 = undefined,
    len: usize = 0,
    retry_ms: u32 = 1000,

    pub fn lastId(self: *const Resume) Text {
        return self.bytes[0..self.len];
    }
};

pub const Decoder = struct {
    reader: *Io.Reader,
    skip_lf: bool = false,
    first: bool = true,
    budget: usize = max_wire,

    fn line(self: *Decoder, dest: *Io.Writer) !void {
        while (true) {
            const data = try self.reader.peekGreedy(1);
            if (self.skip_lf) {
                self.skip_lf = false;
                if (data[0] == '\n') {
                    self.reader.toss(1);
                    continue;
                }
            }
            const n = std.mem.findAny(u8, data, "\r\n") orelse data.len;
            const consumed = n + @as(usize, @intFromBool(n < data.len));
            if (consumed > self.budget) return error.MessageTooLarge;
            self.budget -= consumed;
            try dest.writeAll(data[0..n]);
            const ended = n < data.len;
            self.skip_lf = ended and data[n] == '\r';
            self.reader.toss(consumed);
            if (ended) return;
        }
    }

    /// Empty frames (including heartbeat comments and priming events) are
    /// returned to let long-running callers retire their per-frame arena.
    pub fn frame(self: *Decoder, a: A, cursor: *Resume) !Text {
        var buf = Io.Writer.Allocating.init(a);
        var event: std.ArrayList(u8) = .empty;
        var has_data = false;
        var id: ?Text = null;
        for (0..4096) |_| {
            buf.clearRetainingCapacity();
            try self.line(&buf.writer);
            var field: Text = buf.written();
            if (self.first and std.mem.startsWith(u8, field, "\xef\xbb\xbf")) field = field[3..];
            self.first = false;
            if (field.len == 0) {
                if (id) |value| {
                    @memcpy(cursor.bytes[0..value.len], value);
                    cursor.len = value.len;
                }
                return event.items;
            }
            const i = std.mem.findScalar(u8, field, ':') orelse field.len;
            const key = field[0..i];
            var value = field[@min(i + 1, field.len)..];
            if (value.len > 0 and value[0] == ' ') value = value[1..];
            if (std.mem.eql(u8, key, "data")) {
                if (event.items.len + value.len + @as(usize, @intFromBool(has_data)) > max_message) return error.MessageTooLarge;
                if (has_data) try event.append(a, '\n');
                has_data = true;
                try event.appendSlice(a, value);
            } else if (std.mem.eql(u8, key, "id")) {
                // A resume cursor will become an HTTP header on reconnect.
                if (value.len > cursor.bytes.len) return error.InvalidEventId;
                for (value) |c| if (c < 32 or c >= 127) return error.InvalidEventId;
                id = try a.dupe(u8, value);
            } else if (std.mem.eql(u8, key, "retry") and value.len != 0) {
                for (value) |c| {
                    if (!std.ascii.isDigit(c)) break;
                } else cursor.retry_ms = @max(250, std.fmt.parseInt(u32, value, 10) catch std.math.maxInt(u32));
            }
        }
        return error.MessageTooLarge;
    }
};

test "SSE resumes only at a complete frame, accepts CR/LF and ignores priming data" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    var r = Io.Reader.fixed("\xef\xbb\xbf: hello\r\nid: first\r\nretry: 1250\r\ndata:\r\n\r\ndata: {\rdata:  }\r\rid: incomplete\n");
    var decoder: Decoder = .{ .reader = &r };
    var cursor: Resume = .{};
    try t.expectEqualStrings("", try decoder.frame(arena.allocator(), &cursor));
    try t.expectEqualStrings("first", cursor.lastId());
    try t.expectEqual(1250, cursor.retry_ms);
    try t.expectEqualStrings("{\n }", try decoder.frame(arena.allocator(), &cursor));
    try t.expectError(error.EndOfStream, decoder.frame(arena.allocator(), &cursor));
    try t.expectEqualStrings("first", cursor.lastId());
}

test "SSE bounds input and rejects control characters in cursors" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    var r = Io.Reader.fixed("id: a\x00b\n\n");
    var decoder: Decoder = .{ .reader = &r };
    var cursor: Resume = .{};
    try t.expectError(error.InvalidEventId, decoder.frame(arena.allocator(), &cursor));
    r = Io.Reader.fixed("data: oversized\n\n");
    decoder = .{ .reader = &r, .budget = 8 };
    try t.expectError(error.MessageTooLarge, decoder.frame(arena.allocator(), &cursor));
}

test "fuzz bounded SSE frames" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            var bytes: [4096]u8 = undefined;
            var r = Io.Reader.fixed(bytes[0..smith.slice(&bytes)]);
            var decoder: Decoder = .{ .reader = &r };
            var cursor: Resume = .{};
            for (0..16) |_| _ = decoder.frame(arena.allocator(), &cursor) catch break;
        }
    }.check, .{});
}
