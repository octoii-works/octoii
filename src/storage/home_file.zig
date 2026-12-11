//! Versioned syncable `HomeFileRecord` stored under `O1` `FamilyId.home_file = 5` envelopes.
//!
//! Enforces UTF-8 clean text (forbidding control bytes other than `\t`/`\r`/`\n`),
//! 256 KiB payload limit, tombstone empty-content rule, and BLAKE3 integrity verification.

const std = @import("std");
const cbor = @import("../cbor/cbor.zig");
const core = @import("../core/root.zig");
const envelope = @import("envelope.zig");

pub const MAX_HOME_FILE_BYTES: usize = 256 * 1024;
pub const MAX_HOME_FILE_ENVELOPE_BYTES: usize = MAX_HOME_FILE_BYTES + 256;

pub const HomeFileError = envelope.DecodeError || envelope.EncodeError || error{
    InvalidContent,
    IntegrityViolation,
};

pub const HomeFileRecord = struct {
    content: []const u8,
    blake3: [32]u8,
    rev: u64,
    updated_at_ms: u64,
    updated_by: core.NodeId,
    deleted: bool,

    pub fn isCborBinaryField(comptime field_name: []const u8) bool {
        return std.mem.eql(u8, field_name, "content");
    }

    pub fn isValidText(bytes: []const u8) bool {
        if (bytes.len > MAX_HOME_FILE_BYTES) return false;
        if (!std.unicode.utf8ValidateSlice(bytes)) return false;
        for (bytes) |b| {
            if (b < 0x20 and b != '\t' and b != '\r' and b != '\n') return false;
            if (b == 0x7f) return false;
        }
        return true;
    }

    pub fn create(
        content: []const u8,
        rev: u64,
        updated_at_ms: u64,
        updated_by: core.NodeId,
        deleted: bool,
    ) error{InvalidContent}!HomeFileRecord {
        if (deleted and content.len != 0) return error.InvalidContent;
        if (!isValidText(content)) return error.InvalidContent;

        var digest: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(content, &digest, .{});

        return .{
            .content = content,
            .blake3 = digest,
            .rev = rev,
            .updated_at_ms = updated_at_ms,
            .updated_by = updated_by,
            .deleted = deleted,
        };
    }

    pub fn validate(self: HomeFileRecord) error{ InvalidContent, IntegrityViolation }!void {
        if (self.deleted and self.content.len != 0) return error.InvalidContent;
        if (!isValidText(self.content)) return error.InvalidContent;

        var expected: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(self.content, &expected, .{});
        if (!std.crypto.timing_safe.eql([32]u8, expected, self.blake3)) {
            return error.IntegrityViolation;
        }
    }
};

pub const HomeFileSchema = envelope.RecordSchema(HomeFileRecord, envelope.FamilyId.home_file, 1);

comptime {
    if (!envelope.StorageRules.isBinaryField(HomeFileRecord, "content")) {
        @compileError("HomeFileRecord.content must be marked as CBOR binary field");
    }
}

pub fn encode(gpa: std.mem.Allocator, record: HomeFileRecord) HomeFileError![]u8 {
    try record.validate();
    return try HomeFileSchema.encode(gpa, record);
}

pub fn decode(gpa: std.mem.Allocator, raw: []const u8) HomeFileError!cbor.serde.Parsed(HomeFileRecord) {
    var parsed = try HomeFileSchema.decodeWithMaxBytes(gpa, raw, MAX_HOME_FILE_ENVELOPE_BYTES);
    errdefer parsed.deinit();
    try parsed.value.validate();
    return parsed;
}

test "HomeFileRecord validates text, tombstones, BLAKE3 integrity, and O1 envelope roundtrip" {
    const gpa = std.testing.allocator;
    const node = core.NodeId.fromBytes(@splat(0x3a));

    try std.testing.expect(HomeFileRecord.isValidText("hello\tworld\r\n中文 🚀"));
    try std.testing.expect(!HomeFileRecord.isValidText("\x00bad"));
    try std.testing.expect(!HomeFileRecord.isValidText("esc\x1b[31m"));
    try std.testing.expect(!HomeFileRecord.isValidText("del\x7f"));
    try std.testing.expect(!HomeFileRecord.isValidText(&.{ 0xff, 0xfe }));

    // Deleted tombstone with non-empty content rejected
    try std.testing.expectError(error.InvalidContent, HomeFileRecord.create("non-empty", 1, 100, node, true));

    // Normal text record roundtrips cleanly
    const rec = try HomeFileRecord.create("# Memory\n- zig 0.17.1\n", 3, 1_700_000_123, node, false);
    const encoded = try encode(gpa, rec);
    defer gpa.free(encoded);
    try std.testing.expectEqual(@as(u16, envelope.FamilyId.home_file), std.mem.readInt(u16, encoded[2..4], .big));

    var parsed = try decode(gpa, encoded);
    defer parsed.deinit();
    try std.testing.expectEqualStrings("# Memory\n- zig 0.17.1\n", parsed.value.content);
    try std.testing.expectEqualSlices(u8, &rec.blake3, &parsed.value.blake3);
    try std.testing.expectEqual(@as(u64, 3), parsed.value.rev);
    try std.testing.expectEqual(@as(u64, 1_700_000_123), parsed.value.updated_at_ms);
    try std.testing.expect(parsed.value.updated_by.eql(node));
    try std.testing.expect(!parsed.value.deleted);

    // Tombstone roundtrip
    const tomb = try HomeFileRecord.create("", 4, 1_700_000_999, node, true);
    const tomb_bytes = try encode(gpa, tomb);
    defer gpa.free(tomb_bytes);
    var tomb_parsed = try decode(gpa, tomb_bytes);
    defer tomb_parsed.deinit();
    try std.testing.expect(tomb_parsed.value.deleted);
    try std.testing.expectEqual(@as(usize, 0), tomb_parsed.value.content.len);

    // Digest tampering rejected with IntegrityViolation
    var tampered = rec;
    tampered.blake3[0] ^= 0xff;
    try std.testing.expectError(error.IntegrityViolation, tampered.validate());
    const bad_raw = try HomeFileSchema.encode(gpa, tampered);
    defer gpa.free(bad_raw);
    try std.testing.expectError(error.IntegrityViolation, decode(gpa, bad_raw));
}

test "HomeFileRecord fuzz decoder handles arbitrary untrusted bytes safely" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var buf: [1024]u8 = undefined;
            const n = smith.slice(&buf);
            if (decode(gpa, buf[0..n])) |parsed_const| {
                var parsed = parsed_const;
                defer parsed.deinit();
                const re = try encode(gpa, parsed.value);
                defer gpa.free(re);
            } else |_| {}
        }
    }.testOne, .{});
}
