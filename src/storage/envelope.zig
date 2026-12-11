//! RFC-0002: Versioned `O1` binary storage envelope (`['O', '1', family_id: u16 BE, schema_version: u16 BE, cbor...]`).

const std = @import("std");
const cbor = @import("../cbor/cbor.zig");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;

pub const ENVELOPE_MAGIC = [2]u8{ 'O', '1' };
pub const ENVELOPE_HEADER_BYTES: usize = 6;
pub const MAX_ENVELOPE_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_MAX_ELEMENTS: usize = 65_536;
pub const DEFAULT_MAX_DEPTH: usize = 32;

pub const FamilyId = struct {
    pub const session: u16 = 1;
    pub const revocations: u16 = 2;
    pub const artifact_meta: u16 = 3;
    pub const kernel_event: u16 = 4;
    pub const home_file: u16 = 5;
    pub const outbox: u16 = 6;
    pub const node_book: u16 = 7;
};

/// Storage-layer binary byte rules matching frozen `core` fields containing arbitrary bytes,
/// plus container-declared `isCborBinaryField(field_name)`.
pub const StorageRules = struct {
    pub fn isBinaryField(comptime Container: type, comptime field_name: []const u8) bool {
        if (Container == core.Session and std.mem.eql(u8, field_name, "metadata")) return true;
        if (Container == core.ArtifactBlob and std.mem.eql(u8, field_name, "bytes")) return true;
        if (Container == core.TerminalKey and std.mem.eql(u8, field_name, "bytes")) return true;
        if (@hasDecl(Container, "isCborBinaryField")) return Container.isCborBinaryField(field_name);
        return false;
    }
};

pub const StorageCodec = cbor.serde.Codec(StorageRules);

pub const EncodeError = cbor.serde.EncodeError || error{EnvelopeTooLarge};

pub const DecodeError = cbor.serde.Error || error{
    TruncatedEnvelope,
    EnvelopeTooLarge,
    InvalidMagic,
    FamilyMismatch,
    UnsupportedSchemaVersion,
};

pub fn toKernelError(err: DecodeError) kernel_error.Error {
    return switch (err) {
        error.OutOfMemory,
        error.EnvelopeTooLarge,
        error.InputTooLarge,
        error.TooManyElements,
        error.MaxDepthExceeded,
        => error.Enospc,
        error.TruncatedEnvelope,
        error.InvalidMagic,
        error.FamilyMismatch,
        error.UnsupportedSchemaVersion,
        => error.Einternal,
        else => error.Einternal,
    };
}

/// Deterministic `O1` versioned binary envelope codec parameterized by `(T, family_id, schema_version)`.
pub fn RecordSchema(comptime T: type, comptime family_id_val: u16, comptime version_val: u16) type {
    return struct {
        pub const Record = T;
        pub const family_id: u16 = family_id_val;
        pub const schema_version: u16 = version_val;

        pub fn encode(gpa: std.mem.Allocator, value: T) EncodeError![]u8 {
            const payload = try StorageCodec.encodeAlloc(gpa, value);
            defer gpa.free(payload);

            if (payload.len > MAX_ENVELOPE_BYTES - ENVELOPE_HEADER_BYTES) {
                return error.EnvelopeTooLarge;
            }

            const out = try gpa.alloc(u8, ENVELOPE_HEADER_BYTES + payload.len);
            errdefer gpa.free(out);

            out[0] = ENVELOPE_MAGIC[0];
            out[1] = ENVELOPE_MAGIC[1];
            std.mem.writeInt(u16, out[2..4], family_id, .big);
            std.mem.writeInt(u16, out[4..6], schema_version, .big);
            @memcpy(out[ENVELOPE_HEADER_BYTES..], payload);
            return out;
        }

        pub fn decode(gpa: std.mem.Allocator, raw: []const u8) DecodeError!cbor.serde.Parsed(T) {
            return try decodeWithMaxBytes(gpa, raw, MAX_ENVELOPE_BYTES);
        }

        pub fn decodeWithMaxBytes(
            gpa: std.mem.Allocator,
            raw: []const u8,
            max_bytes: usize,
        ) DecodeError!cbor.serde.Parsed(T) {
            const cap = @min(max_bytes, MAX_ENVELOPE_BYTES);
            const cbor_slice = try validateHeader(raw, cap);
            return try StorageCodec.decodeExact(T, gpa, cbor_slice, .{
                .max_depth = DEFAULT_MAX_DEPTH,
                .max_elements = DEFAULT_MAX_ELEMENTS,
                .max_bytes = cap - ENVELOPE_HEADER_BYTES,
                .reject_duplicate_keys = true,
            });
        }

        /// Decodes directly into caller-owned `arena`, avoiding duplicate re-encoding when
        /// loading collections of records into one batch arena.
        pub fn decodeIntoArena(arena: std.mem.Allocator, raw: []const u8) DecodeError!T {
            const cbor_slice = try validateHeader(raw, MAX_ENVELOPE_BYTES);
            var dec = try cbor.Decoder.init(cbor_slice, .{
                .max_depth = DEFAULT_MAX_DEPTH,
                .max_elements = DEFAULT_MAX_ELEMENTS,
                .max_bytes = MAX_ENVELOPE_BYTES - ENVELOPE_HEADER_BYTES,
                .reject_duplicate_keys = true,
            });
            const val = try StorageCodec.decodeAtDepth(T, &dec, arena, 0);
            try dec.expectEnd();
            return val;
        }

        fn validateHeader(raw: []const u8, cap: usize) DecodeError![]const u8 {
            if (raw.len < ENVELOPE_HEADER_BYTES) return error.TruncatedEnvelope;
            if (raw.len > cap) return error.EnvelopeTooLarge;
            if (raw[0] != ENVELOPE_MAGIC[0] or raw[1] != ENVELOPE_MAGIC[1]) return error.InvalidMagic;

            const got_family = std.mem.readInt(u16, raw[2..4], .big);
            if (got_family != family_id) return error.FamilyMismatch;

            const got_version = std.mem.readInt(u16, raw[4..6], .big);
            if (got_version != schema_version) return error.UnsupportedSchemaVersion;
            return raw[ENVELOPE_HEADER_BYTES..];
        }
    };
}

test "O1 RecordSchema enforces header magic, family_id, schema_version, and roundtrips cleanly" {
    const gpa = std.testing.allocator;

    const Sample = struct {
        id: core.SessionId,
        rev: u64,
        label: []const u8,
    };
    const Schema = RecordSchema(Sample, FamilyId.session, 1);

    const orig: Sample = .{
        .id = core.SessionId.fromBytes(@splat(0x42)),
        .rev = 7,
        .label = "workspace-a",
    };

    const bytes = try Schema.encode(gpa, orig);
    defer gpa.free(bytes);

    try std.testing.expectEqualSlices(u8, &ENVELOPE_MAGIC, bytes[0..2]);
    try std.testing.expectEqual(@as(u16, FamilyId.session), std.mem.readInt(u16, bytes[2..4], .big));
    try std.testing.expectEqual(@as(u16, 1), std.mem.readInt(u16, bytes[4..6], .big));

    var parsed = try Schema.decode(gpa, bytes);
    defer parsed.deinit();
    try std.testing.expect(orig.id.eql(parsed.value.id));
    try std.testing.expectEqual(@as(u64, 7), parsed.value.rev);
    try std.testing.expectEqualStrings("workspace-a", parsed.value.label);

    // Truncated envelope rejected
    try std.testing.expectError(error.TruncatedEnvelope, Schema.decode(gpa, bytes[0..5]));

    // Bad magic rejected
    var bad_magic = try gpa.dupe(u8, bytes);
    defer gpa.free(bad_magic);
    bad_magic[0] = 'X';
    try std.testing.expectError(error.InvalidMagic, Schema.decode(gpa, bad_magic));

    // Family mismatch rejected
    const OtherFamily = RecordSchema(Sample, FamilyId.kernel_event, 1);
    try std.testing.expectError(error.FamilyMismatch, OtherFamily.decode(gpa, bytes));

    // Version mismatch rejected
    const FutureVersion = RecordSchema(Sample, FamilyId.session, 2);
    try std.testing.expectError(error.UnsupportedSchemaVersion, FutureVersion.decode(gpa, bytes));

    // Size cap enforced
    try std.testing.expectError(error.EnvelopeTooLarge, Schema.decodeWithMaxBytes(gpa, bytes, bytes.len - 1));
}

test "fuzz O1 RecordSchema decode with std.testing.Smith" {
    const FuzzRecord = struct {
        seq: u64,
        tag: []const u8,
        active: bool = false,
    };
    const FuzzSchema = RecordSchema(FuzzRecord, 99, 1);

    try std.testing.fuzz(FuzzSchema, struct {
        fn testOne(comptime _: type, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var buf: [1024]u8 = undefined;
            const n = smith.slice(&buf);

            var parsed = FuzzSchema.decode(gpa, buf[0..n]) catch return;
            defer parsed.deinit();

            const reencoded = try FuzzSchema.encode(gpa, parsed.value);
            defer gpa.free(reencoded);
        }
    }.testOne, .{});
}
