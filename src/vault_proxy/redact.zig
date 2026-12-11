//! Chunk-boundary-safe streaming secret redactor with bounded tail lookahead.
//!
//! Guarantees that any secret split arbitrarily across TCP / SSE chunks (including
//! 1-byte chunks) is replaced cleanly with `"[REDACTED]"` without leaking a single byte.

const std = @import("std");

pub const REDACTED_MARKER: []const u8 = "[REDACTED]";

pub const StreamRedactor = struct {
    secrets: []const []const u8,
    pending: std.ArrayList(u8) = .empty,

    pub fn init(secrets: []const []const u8) StreamRedactor {
        return .{
            .secrets = secrets,
            .pending = .empty,
        };
    }

    pub fn deinit(self: *StreamRedactor, gpa: std.mem.Allocator) void {
        if (self.pending.items.len > 0) {
            std.crypto.secureZero(u8, self.pending.items);
        }
        self.pending.deinit(gpa);
        self.* = undefined;
    }

    pub fn feed(
        self: *StreamRedactor,
        gpa: std.mem.Allocator,
        chunk: []const u8,
        out: *std.Io.Writer,
    ) (std.mem.Allocator.Error || std.Io.Writer.Error)!void {
        if (self.secrets.len == 0) {
            try out.writeAll(chunk);
            return;
        }
        if (chunk.len == 0) return;

        try self.pending.appendSlice(gpa, chunk);
        try self.drainBuffered(out, false);
    }

    pub fn flush(self: *StreamRedactor, out: *std.Io.Writer) std.Io.Writer.Error!void {
        if (self.pending.items.len == 0) return;
        try self.drainBuffered(out, true);
    }

    fn drainBuffered(self: *StreamRedactor, out: *std.Io.Writer, final: bool) std.Io.Writer.Error!void {
        const buf = self.pending.items;
        var pos: usize = 0;

        while (pos < buf.len) {
            // 1. Check for longest complete secret match starting at `pos`
            var matched_len: usize = 0;
            for (self.secrets) |secret| {
                if (secret.len == 0) continue;
                if (buf.len - pos >= secret.len and std.mem.eql(u8, buf[pos..][0..secret.len], secret)) {
                    if (secret.len > matched_len) matched_len = secret.len;
                }
            }
            if (matched_len > 0) {
                try out.writeAll(REDACTED_MARKER);
                pos += matched_len;
                continue;
            }

            // 2. If not final flush, check if remaining suffix `buf[pos..]` is a strict prefix
            // of any secret; if so, hold `buf[pos..]` in `pending` until next chunk arrives.
            if (!final) {
                const rem = buf[pos..];
                var is_prefix = false;
                for (self.secrets) |secret| {
                    if (rem.len < secret.len and std.mem.eql(u8, rem, secret[0..rem.len])) {
                        is_prefix = true;
                        break;
                    }
                }
                if (is_prefix) break;
            }

            // 3. Safe byte: emit one byte and advance
            try out.writeByte(buf[pos]);
            pos += 1;
        }

        if (pos == 0) return;
        const tail_len = buf.len - pos;
        if (tail_len > 0) {
            std.mem.copyForwards(u8, self.pending.items[0..tail_len], buf[pos..]);
        }
        // Scrub any consumed secret fragments before shrinking active length
        if (buf.len > tail_len) {
            std.crypto.secureZero(u8, self.pending.items[tail_len..]);
        }
        self.pending.items.len = tail_len;
    }

    /// One-shot helper used for redacting headers or non-streamed text.
    pub fn redactAlloc(
        gpa: std.mem.Allocator,
        secrets: []const []const u8,
        input: []const u8,
    ) std.mem.Allocator.Error![]u8 {
        var r = StreamRedactor.init(secrets);
        defer r.deinit(gpa);

        var aw: std.Io.Writer.Allocating = .init(gpa);
        errdefer aw.deinit();

        r.feed(gpa, input, &aw.writer) catch |err| switch (err) {
            error.OutOfMemory, error.WriteFailed => return error.OutOfMemory,
        };
        r.flush(&aw.writer) catch return error.OutOfMemory;
        return try aw.toOwnedSlice();
    }
};

test "StreamRedactor redacts secrets split arbitrarily across chunk boundaries and overlapping prefixes" {
    const gpa = std.testing.allocator;

    const secrets = [_][]const u8{ "sk-secret-1234", "aaab" };
    const input = "hdr sk-secret-1234 mid aaaaab tail sk-sec";

    const expected = try StreamRedactor.redactAlloc(gpa, &secrets, input);
    defer gpa.free(expected);
    try std.testing.expectEqualStrings("hdr [REDACTED] mid aa[REDACTED] tail sk-sec", expected);

    // Feed 1 byte at a time AND 3 bytes at a time -> must match single-shot byte-for-byte
    const steps = [_]usize{ 1, 2, 3, 5, 7 };
    for (steps) |step| {
        var red = StreamRedactor.init(&secrets);
        defer red.deinit(gpa);

        var aw: std.Io.Writer.Allocating = .init(gpa);
        defer aw.deinit();

        var i: usize = 0;
        while (i < input.len) {
            const end = @min(i + step, input.len);
            try red.feed(gpa, input[i..end], &aw.writer);
            i = end;
        }
        try red.flush(&aw.writer);
        try std.testing.expectEqualStrings(expected, aw.written());
        try std.testing.expect(std.mem.indexOf(u8, aw.written(), "sk-secret-1234") == null);
        try std.testing.expect(std.mem.indexOf(u8, aw.written(), "aaab") == null);
    }
}

test "fuzz StreamRedactor arbitrary chunking parity and zero-leak invariant with std.testing.Smith" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var raw_buf: [512]u8 = undefined;
            const total = smith.slice(&raw_buf);
            if (total < 16) return;

            const secret = "TOP_SECRET_KEY_42";
            const secrets = [_][]const u8{secret};
            const body = raw_buf[8..total];

            const oneshot = try StreamRedactor.redactAlloc(gpa, &secrets, body);
            defer gpa.free(oneshot);

            var red = StreamRedactor.init(&secrets);
            defer red.deinit(gpa);
            var aw: std.Io.Writer.Allocating = .init(gpa);
            defer aw.deinit();

            var pos: usize = 0;
            var chunk_idx: usize = 0;
            while (pos < body.len) {
                const raw_step: usize = @as(usize, raw_buf[chunk_idx % 8] % 19) + 1;
                const end = @min(pos + raw_step, body.len);
                try red.feed(gpa, body[pos..end], &aw.writer);
                pos = end;
                chunk_idx += 1;
            }
            try red.flush(&aw.writer);

            try std.testing.expectEqualSlices(u8, oneshot, aw.written());
            try std.testing.expect(std.mem.indexOf(u8, aw.written(), secret) == null);
        }
    }.testOne, .{});
}
