//! Canonical Volume Key namespaces, structural path validation, and key builders.

const std = @import("std");
const core = @import("../core/root.zig");

pub const PREFIX_SESSIONS = "ring0/v1/sessions/";
pub const PREFIX_REVOCATIONS = "ring0/v1/revocations";
pub const PREFIX_EVENTS = "ring0/v1/events/";
pub const PREFIX_ARTIFACTS = "ring0/v1/artifacts/";
pub const PREFIX_USER_FILES = "user/files/";

pub const REVOCATIONS_KEY = "ring0/v1/revocations.o1";
pub const MAX_VOLUME_KEY_BYTES: usize = 512;

pub const KeyError = error{
    InvalidKey,
    OutOfMemory,
};

/// Validates a canonical storage/volume key:
/// - non-empty and `<= MAX_VOLUME_KEY_BYTES`
/// - no leading or trailing `'/'`, no empty segment (`"//"`), no `'.'` or `'..'`
/// - no NUL bytes, backslashes, or ASCII control characters (`< 0x20` or `0x7f`)
pub fn validateVolumeKey(key: []const u8) error{InvalidKey}!void {
    if (key.len == 0 or key.len > MAX_VOLUME_KEY_BYTES) return error.InvalidKey;
    if (key[0] == '/' or key[key.len - 1] == '/') return error.InvalidKey;

    for (key) |ch| {
        if (ch == '\\' or ch < 0x20 or ch == 0x7f) return error.InvalidKey;
    }

    var it = std.mem.splitScalar(u8, key, '/');
    while (it.next()) |seg| {
        if (seg.len == 0) return error.InvalidKey;
        if (std.mem.eql(u8, seg, ".") or std.mem.eql(u8, seg, "..")) return error.InvalidKey;
    }
}

pub fn sessionKey(gpa: std.mem.Allocator, session_id: core.SessionId) std.mem.Allocator.Error![]u8 {
    return try std.fmt.allocPrint(gpa, "{s}{f}.o1", .{ PREFIX_SESSIONS, session_id });
}

pub fn eventKey(gpa: std.mem.Allocator, seq: u64) std.mem.Allocator.Error![]u8 {
    return try std.fmt.allocPrint(gpa, "{s}{d:0>20}.o1", .{ PREFIX_EVENTS, seq });
}

pub fn artifactBlobKey(
    gpa: std.mem.Allocator,
    session_id: core.SessionId,
    hash_hex: []const u8,
) (error{InvalidKey} || std.mem.Allocator.Error)![]u8 {
    core.artifact.validateArtifactHash(hash_hex) catch return error.InvalidKey;
    return try std.fmt.allocPrint(gpa, "{s}{f}/{s}.blob", .{ PREFIX_ARTIFACTS, session_id, hash_hex });
}

pub fn artifactMetaKey(
    gpa: std.mem.Allocator,
    session_id: core.SessionId,
    hash_hex: []const u8,
) (error{InvalidKey} || std.mem.Allocator.Error)![]u8 {
    core.artifact.validateArtifactHash(hash_hex) catch return error.InvalidKey;
    return try std.fmt.allocPrint(gpa, "{s}{f}/{s}.meta.o1", .{ PREFIX_ARTIFACTS, session_id, hash_hex });
}

pub fn userFileKey(gpa: std.mem.Allocator, rel_path: []const u8) KeyError![]u8 {
    validateVolumeKey(rel_path) catch return error.InvalidKey;
    const key = try std.fmt.allocPrint(gpa, "{s}{s}", .{ PREFIX_USER_FILES, rel_path });
    errdefer gpa.free(key);
    validateVolumeKey(key) catch return error.InvalidKey;
    return key;
}

test "validateVolumeKey rejects traversal, NUL, leading/trailing slashes, and builds canonical keys" {
    const gpa = std.testing.allocator;

    try validateVolumeKey(REVOCATIONS_KEY);
    try validateVolumeKey("ring0/v1/sessions/abc.o1");

    const invalid = [_][]const u8{
        "",
        "/leading",
        "trailing/",
        "a//b",
        ".",
        "..",
        "a/./b",
        "a/../b",
        "a\\b",
        "a\x00b",
        "a\nb",
    };
    for (invalid) |k| {
        try std.testing.expectError(error.InvalidKey, validateVolumeKey(k));
    }

    const sid = core.SessionId.fromBytes(@splat(0xaa));
    const sk = try sessionKey(gpa, sid);
    defer gpa.free(sk);
    try validateVolumeKey(sk);
    try std.testing.expect(std.mem.startsWith(u8, sk, PREFIX_SESSIONS));

    const ek1 = try eventKey(gpa, 1);
    defer gpa.free(ek1);
    const ek2 = try eventKey(gpa, 12);
    defer gpa.free(ek2);
    try std.testing.expect(std.mem.order(u8, ek1, ek2) == .lt);

    const hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const ab = try artifactBlobKey(gpa, sid, hash);
    defer gpa.free(ab);
    const am = try artifactMetaKey(gpa, sid, hash);
    defer gpa.free(am);
    try validateVolumeKey(ab);
    try validateVolumeKey(am);

    try std.testing.expectError(error.InvalidKey, artifactBlobKey(gpa, sid, "../etc/passwd"));
    try std.testing.expectError(error.InvalidKey, userFileKey(gpa, "../../escape"));

    const uf = try userFileKey(gpa, "memory/zig.md");
    defer gpa.free(uf);
    try std.testing.expectEqualStrings("user/files/memory/zig.md", uf);
}
