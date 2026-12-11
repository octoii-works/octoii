//! RFC-0002: Content-addressed binary artifact metadata, quotas, and digest validation.

const std = @import("std");
const ids = @import("ids.zig");
const kernel_error = @import("error.zig");

/// Hard size cap for a single artifact payload (2 MiB).
pub const MAX_ARTIFACT_BYTES: usize = 2 * 1024 * 1024;
/// Per-session cumulative storage quota for artifacts (32 MiB).
pub const MAX_SESSION_ARTIFACT_BYTES: u64 = 32 * 1024 * 1024;

pub const URI_PREFIX = "blake3:";

/// Metadata record for a content-addressed artifact scoped to a single `SessionId`.
pub const ArtifactMeta = struct {
    hash_hex: []const u8,
    session_id: ids.SessionId,
    size_bytes: u64,
    mime: []const u8,
    name: ?[]const u8 = null,
    created_ms: u64,

    /// Formats the canonical content-addressed URI (`blake3:<64-lowercase-hex>`) into a stack buffer.
    pub fn uriBuf(self: ArtifactMeta, buf: *[URI_PREFIX.len + 64]u8) kernel_error.Error![]const u8 {
        try validateArtifactHash(self.hash_hex);
        @memcpy(buf[0..URI_PREFIX.len], URI_PREFIX);
        @memcpy(buf[URI_PREFIX.len..], self.hash_hex);
        return buf[0..];
    }

    /// Allocates the canonical content-addressed URI (`blake3:<64-lowercase-hex>`).
    pub fn uri(self: ArtifactMeta, gpa: std.mem.Allocator) (kernel_error.Error || std.mem.Allocator.Error)![]u8 {
        try validateArtifactHash(self.hash_hex);
        return try std.fmt.allocPrint(gpa, "{s}{s}", .{ URI_PREFIX, self.hash_hex });
    }
};

pub const ArtifactBlob = struct {
    meta: ArtifactMeta,
    bytes: []const u8,
};

/// Validates that `hash_hex` is exactly 64 lowercase hexadecimal characters (`0-9a-f`).
pub fn validateArtifactHash(hash_hex: []const u8) kernel_error.Error!void {
    if (hash_hex.len != 64) return error.Enoent;
    for (hash_hex) |ch| {
        const valid = (ch >= '0' and ch <= '9') or (ch >= 'a' and ch <= 'f');
        if (!valid) return error.Enoent;
    }
}

/// Computes the canonical 64-char lowercase BLAKE3 hex digest for `bytes`.
pub fn computeBlake3Hex(bytes: []const u8) [64]u8 {
    var digest: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(bytes, &digest, .{});
    return std.fmt.bytesToHex(digest, .lower);
}

test "validateArtifactHash accepts 64 lowercase hex and rejects malformed inputs" {
    const gpa = std.testing.allocator;
    const valid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    try std.testing.expectEqual(@as(usize, 64), valid.len);
    try validateArtifactHash(valid);

    const short_63: [63]u8 = @splat('a');
    const long_65: [65]u8 = @splat('a');
    const upper_64: [64]u8 = @splat('A');
    const bad_zz: [64]u8 = @splat('z');
    const bad_last: [64]u8 = blk: {
        var b: [64]u8 = @splat('a');
        b[63] = 'A';
        break :blk b;
    };
    const bad_trav: [64]u8 = blk: {
        var b: [64]u8 = @splat('a');
        b[0] = '.';
        b[1] = '.';
        b[2] = '/';
        break :blk b;
    };
    const invalid_cases = [_][]const u8{
        "",
        "abcd",
        &short_63,
        &long_65,
        &upper_64,
        &bad_last,
        &bad_zz,
        &bad_trav,
    };
    for (invalid_cases) |bad| {
        try std.testing.expectError(error.Enoent, validateArtifactHash(bad));
    }

    const hash_hex = computeBlake3Hex("hello");
    const meta: ArtifactMeta = .{
        .hash_hex = &hash_hex,
        .session_id = ids.SessionId.fromBytes(@splat(0x11)),
        .size_bytes = 5,
        .mime = "text/plain",
        .name = "hello.txt",
        .created_ms = 42_000,
    };
    const expected_uri = try std.fmt.allocPrint(gpa, "blake3:{s}", .{hash_hex});
    defer gpa.free(expected_uri);
    const actual_uri = try meta.uri(gpa);
    defer gpa.free(actual_uri);
    try std.testing.expectEqualStrings(expected_uri, actual_uri);

    var stack_buf: [URI_PREFIX.len + 64]u8 = undefined;
    const buf_uri = try meta.uriBuf(&stack_buf);
    try std.testing.expectEqualStrings(expected_uri, buf_uri);
}
