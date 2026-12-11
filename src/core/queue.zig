//! RFC-0002: Persistent delivery queue primitives (`proc.send / queue.*`)
//! and untrusted-input ANSI/VT control-sequence sanitization.

const std = @import("std");
const ids = @import("ids.zig");

/// Maximum UTF-8 byte length for a single queued or coalesced message payload (64 KiB).
pub const MAX_QUEUE_TEXT_BYTES: usize = 64 * 1024;
/// Maximum number of pending (`queued`) items allowed per `Session`.
pub const MAX_SESSION_QUEUE_ITEMS: usize = 256;

pub const DeliveryMode = enum(u8) {
    enqueue = 0,
    steer = 1,
    coalesce = 2,

    pub fn asStr(self: DeliveryMode) []const u8 {
        return switch (self) {
            .enqueue => "enqueue",
            .steer => "steer",
            .coalesce => "coalesce",
        };
    }

    pub fn fromStr(s: []const u8) ?DeliveryMode {
        if (std.mem.eql(u8, s, "enqueue")) return .enqueue;
        if (std.mem.eql(u8, s, "steer")) return .steer;
        if (std.mem.eql(u8, s, "coalesce")) return .coalesce;
        return null;
    }
};

pub const QueueItemStatus = enum(u8) {
    queued = 0,
    delivered = 1,
    cancelled = 2,

    pub fn asStr(self: QueueItemStatus) []const u8 {
        return switch (self) {
            .queued => "queued",
            .delivered => "delivered",
            .cancelled => "cancelled",
        };
    }

    pub fn fromStr(s: []const u8) ?QueueItemStatus {
        if (std.mem.eql(u8, s, "queued")) return .queued;
        if (std.mem.eql(u8, s, "delivered")) return .delivered;
        if (std.mem.eql(u8, s, "cancelled")) return .cancelled;
        return null;
    }
};

pub const QueueItem = struct {
    id: ids.QueueItemId,
    session_id: ids.SessionId,
    target: ?ids.ProcInstance = null,
    sender: ids.ActorId,
    text: []const u8,
    mode: DeliveryMode,
    status: QueueItemStatus,
    created_ms: u64,
    delivered_ms: ?u64 = null,
    attribute_sender: bool = false,
};

/// Strictly strips all ESC sequences (CSI, OSC, DCS/APC/PM/SOS, nF, and 2-byte ESC sequences)
/// and dangerous control characters (`0x00..=0x1F` except `\n`/`\r`/`\t`, `0x7F`, and C1 `U+0080..=U+009F`),
/// preserving valid UTF-8 / CJK / Emoji and gracefully skipping malformed UTF-8 bytes.
pub fn sanitizeUntrustedText(gpa: std.mem.Allocator, raw: []const u8) std.mem.Allocator.Error![]u8 {
    var aw: std.Io.Writer.Allocating = .init(gpa);
    errdefer aw.deinit();
    writeSanitizedUntrustedText(&aw.writer, raw) catch |err| switch (err) {
        error.WriteFailed => return error.OutOfMemory,
    };
    return try aw.toOwnedSlice();
}

pub fn writeSanitizedUntrustedText(w: *std.Io.Writer, raw: []const u8) std.Io.Writer.Error!void {
    var i: usize = 0;
    while (i < raw.len) {
        const byte = raw[i];
        if (byte == 0x1b) {
            i = skipEscapeSequence(raw, i);
            continue;
        }
        if (byte < 0x80) {
            if (byte == '\n' or byte == '\r' or byte == '\t' or (byte >= 0x20 and byte < 0x7f)) {
                try w.writeByte(byte);
            }
            i += 1;
            continue;
        }
        const seq_len = std.unicode.utf8ByteSequenceLength(byte) catch {
            i += 1;
            continue;
        };
        if (i + seq_len > raw.len) {
            i += 1;
            continue;
        }
        const slice = raw[i .. i + seq_len];
        const cp = std.unicode.utf8Decode(slice) catch {
            i += 1;
            continue;
        };
        if (cp < 0x0080 or cp > 0x009f) {
            try w.writeAll(slice);
        }
        i += seq_len;
    }
}

fn skipEscapeSequence(bytes: []const u8, start: usize) usize {
    if (start + 1 >= bytes.len) return start + 1;
    const next = bytes[start + 1];
    switch (next) {
        // CSI: ESC [ ... <0x40..=0x7E>
        '[' => {
            var j = start + 2;
            while (j < bytes.len) {
                const b = bytes[j];
                if (b == 0x1b or b >= 0x80) return j;
                j += 1;
                if ((b >= 0x40 and b <= 0x7e) or b == 0x18 or b == 0x1a) return j;
            }
            return bytes.len;
        },
        // OSC: ESC ] ... (BEL | ESC \ | CAN | SUB)
        ']' => {
            var j = start + 2;
            while (j < bytes.len) {
                const b = bytes[j];
                if (b == 0x07 or b == 0x18 or b == 0x1a) return j + 1;
                if (b == 0x1b) {
                    if (j + 1 < bytes.len and bytes[j + 1] == '\\') return j + 2;
                    return j;
                }
                j += 1;
            }
            return bytes.len;
        },
        // DCS / APC / PM / SOS: ESC [P_^X] ... (ESC \ | CAN | SUB)
        'P', '_', '^', 'X' => {
            var j = start + 2;
            while (j < bytes.len) {
                const b = bytes[j];
                if (b == 0x18 or b == 0x1a) return j + 1;
                if (b == 0x1b and j + 1 < bytes.len and bytes[j + 1] == '\\') return j + 2;
                j += 1;
            }
            return bytes.len;
        },
        // Back-to-back ESC: strip only the first so the following ESC sequence is parsed fully.
        0x1b => return start + 1,
        // Stray ESC before explicit whitespace or multi-byte UTF-8: drop only ESC.
        '\n', '\r', '\t', 0x80...0xff => return start + 1,
        // ECMA-48 nF sequence: ESC <0x20..=0x2F>+ <0x30..=0x7E>
        0x20...0x2f => {
            var j = start + 2;
            while (j < bytes.len and bytes[j] >= 0x20 and bytes[j] <= 0x2f) {
                j += 1;
            }
            if (j < bytes.len and bytes[j] >= 0x30 and bytes[j] <= 0x7e) {
                return j + 1;
            }
            return start + 2;
        },
        // Standard 2-byte ESC sequence.
        else => return start + 2,
    }
}

/// Prepends an unforgeable `[from: <actor-prefix>] ` attribution tag to sanitized text.
pub fn formatAttributedText(
    gpa: std.mem.Allocator,
    sender: ids.ActorId,
    text: []const u8,
) std.mem.Allocator.Error![]u8 {
    const hex = sender.toHex();
    var aw: std.Io.Writer.Allocating = .init(gpa);
    errdefer aw.deinit();
    aw.writer.print("[from: {s}] ", .{hex[0..12]}) catch return error.OutOfMemory;
    writeSanitizedUntrustedText(&aw.writer, text) catch return error.OutOfMemory;
    return try aw.toOwnedSlice();
}

/// Sanitizes untrusted text and formats it for safe PTY injection, wrapping with
/// Bracketed Paste (`CSI 200 ~ ... CSI 201 ~ \r`) when DEC Mode 2004 is active.
pub fn formatPtyInjection(
    gpa: std.mem.Allocator,
    text: []const u8,
    bracketed_paste: bool,
) std.mem.Allocator.Error![]u8 {
    var aw: std.Io.Writer.Allocating = .init(gpa);
    errdefer aw.deinit();
    if (bracketed_paste) {
        aw.writer.writeAll("\x1b[200~") catch return error.OutOfMemory;
        writeSanitizedUntrustedText(&aw.writer, text) catch return error.OutOfMemory;
        aw.writer.writeAll("\x1b[201~\r") catch return error.OutOfMemory;
    } else {
        writeSanitizedUntrustedText(&aw.writer, text) catch return error.OutOfMemory;
        aw.writer.writeByte('\r') catch return error.OutOfMemory;
    }
    return try aw.toOwnedSlice();
}

test "sanitizeUntrustedText strips escape sequences and controls while preserving UTF-8" {
    const gpa = std.testing.allocator;

    const raw = "hello \x1b[31mred\x1b[0m \x1b[201~evil_paste\x1b]7901;v=1:op=upsert:id=1\x07 world";
    const clean = try sanitizeUntrustedText(gpa, raw);
    defer gpa.free(clean);
    try std.testing.expectEqualStrings("hello red evil_paste world", clean);
    try std.testing.expect(std.mem.indexOfScalar(u8, clean, 0x1b) == null);

    const complex =
        "\x1b]0;spoofed title\x1b\\" ++
        "\x1bP1$r0 q\x1b\\" ++
        "\x1b_Gi=1;payload\x1b\\" ++
        "\x1b^private\x1b\\" ++
        "\x1bXsos\x1b\\" ++
        "\x1bM\x1b7\x1b(B" ++
        "safe";
    const clean_complex = try sanitizeUntrustedText(gpa, complex);
    defer gpa.free(clean_complex);
    try std.testing.expectEqualStrings("safe", clean_complex);

    const bypass = "\x1b\x1b[201~rm -rf /";
    const clean_bypass = try sanitizeUntrustedText(gpa, bypass);
    defer gpa.free(clean_bypass);
    try std.testing.expectEqualStrings("rm -rf /", clean_bypass);

    const utf8 = "第一行\n\t第二行\r\n🚀\x00\x07\x08\x7f\u{0085}\u{009B}end";
    const clean_utf8 = try sanitizeUntrustedText(gpa, utf8);
    defer gpa.free(clean_utf8);
    try std.testing.expectEqualStrings("第一行\n\t第二行\r\n🚀end", clean_utf8);
}

test "formatAttributedText and formatPtyInjection enforce attribution and Mode 2004 framing" {
    const gpa = std.testing.allocator;
    const sender = ids.ActorId.fromBytes(@splat(0xab));

    const attributed = try formatAttributedText(gpa, sender, "hi \x1b[31mevil\x1b[0m");
    defer gpa.free(attributed);
    try std.testing.expectEqualStrings("[from: abababababab] hi evil", attributed);

    const evil = "echo \x1b[201~;id\x1b]7901;evil\x07";
    const bp = try formatPtyInjection(gpa, evil, true);
    defer gpa.free(bp);
    try std.testing.expectEqualStrings("\x1b[200~echo ;id\x1b[201~\r", bp);

    const plain = try formatPtyInjection(gpa, evil, false);
    defer gpa.free(plain);
    try std.testing.expectEqualStrings("echo ;id\r", plain);
}

test "fuzz sanitizeUntrustedText never emits ESC, DEL, or unsafe C0/C1 controls" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var buf: [1024]u8 = undefined;
            const n = smith.slice(&buf);
            const clean = try sanitizeUntrustedText(gpa, buf[0..n]);
            defer gpa.free(clean);

            try std.testing.expect(std.unicode.utf8ValidateSlice(clean));
            var view = try std.unicode.Utf8View.init(clean);
            var it = view.iterator();
            while (it.nextCodepoint()) |cp| {
                try std.testing.expect(cp != 0x1b);
                try std.testing.expect(cp != 0x7f);
                if (cp < 0x20) {
                    try std.testing.expect(cp == '\n' or cp == '\r' or cp == '\t');
                }
                try std.testing.expect(cp < 0x80 or cp > 0x9f);
            }
        }
    }.testOne, .{});
}
