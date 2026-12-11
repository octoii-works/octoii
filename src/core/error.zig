//! RFC-0002 §3: Canonical 9-code microkernel error taxonomy.

const std = @import("std");

/// The 9 canonical Ring 0 error codes defined in RFC-0002 §3:
/// `EPERM | ENOENT | EEXIST | EBUSY | EDEADLK | ENOSPC | ETIMEDOUT | EREV_CONFLICT | EINTERNAL`.
pub const KernelErrorCode = enum(u8) {
    /// Permission denied, capability missing, scope escalation, or revoked grant.
    eperm,
    /// Target Node, Session, Proc, Artifact, or Grant does not exist.
    enoent,
    /// Resource or idempotency key already exists with conflicting state.
    eexist,
    /// Resource is busy, leased, stopping, or already in a conflicting active state.
    ebusy,
    /// Wait cycle detected in `proc.send --wait` (O(depth) cycle prevention).
    edeadlk,
    /// Quota, budget, or disk/scrollback space limit exceeded.
    enospc,
    /// Operation timed out waiting for readiness or settlement.
    etimedout,
    /// Optimistic CAS revision conflict (`expected_rev` mismatch or branch drift).
    erev_conflict,
    /// Internal kernel, storage, or driver failure.
    einternal,

    pub fn asStr(self: KernelErrorCode) []const u8 {
        return switch (self) {
            .eperm => "EPERM",
            .enoent => "ENOENT",
            .eexist => "EEXIST",
            .ebusy => "EBUSY",
            .edeadlk => "EDEADLK",
            .enospc => "ENOSPC",
            .etimedout => "ETIMEDOUT",
            .erev_conflict => "EREV_CONFLICT",
            .einternal => "EINTERNAL",
        };
    }

    pub fn fromStr(s: []const u8) ?KernelErrorCode {
        if (std.mem.eql(u8, s, "EPERM")) return .eperm;
        if (std.mem.eql(u8, s, "ENOENT")) return .enoent;
        if (std.mem.eql(u8, s, "EEXIST")) return .eexist;
        if (std.mem.eql(u8, s, "EBUSY")) return .ebusy;
        if (std.mem.eql(u8, s, "EDEADLK")) return .edeadlk;
        if (std.mem.eql(u8, s, "ENOSPC")) return .enospc;
        if (std.mem.eql(u8, s, "ETIMEDOUT")) return .etimedout;
        if (std.mem.eql(u8, s, "EREV_CONFLICT")) return .erev_conflict;
        if (std.mem.eql(u8, s, "EINTERNAL")) return .einternal;
        return null;
    }

    pub fn toError(self: KernelErrorCode) Error {
        return switch (self) {
            .eperm => error.Eperm,
            .enoent => error.Enoent,
            .eexist => error.Eexist,
            .ebusy => error.Ebusy,
            .edeadlk => error.Edeadlk,
            .enospc => error.Enospc,
            .etimedout => error.Etimedout,
            .erev_conflict => error.ErevConflict,
            .einternal => error.Einternal,
        };
    }

    pub fn fromError(err: Error) KernelErrorCode {
        return switch (err) {
            error.Eperm => .eperm,
            error.Enoent => .enoent,
            error.Eexist => .eexist,
            error.Ebusy => .ebusy,
            error.Edeadlk => .edeadlk,
            error.Enospc => .enospc,
            error.Etimedout => .etimedout,
            error.ErevConflict => .erev_conflict,
            error.Einternal => .einternal,
        };
    }

    pub fn format(self: KernelErrorCode, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.writeAll(self.asStr());
    }
};

/// Native Zig error set 1:1 mapped to `KernelErrorCode`.
pub const Error = error{
    Eperm,
    Enoent,
    Eexist,
    Ebusy,
    Edeadlk,
    Enospc,
    Etimedout,
    ErevConflict,
    Einternal,
};

/// Structured Ring 0 kernel error carrying a canonical `KernelErrorCode` and diagnostic message.
pub const KernelError = struct {
    code: KernelErrorCode,
    message: []const u8,

    pub fn init(code: KernelErrorCode, message: []const u8) KernelError {
        return .{ .code = code, .message = message };
    }

    pub fn fromError(err: Error, message: []const u8) KernelError {
        return .{ .code = KernelErrorCode.fromError(err), .message = message };
    }

    pub fn eperm(message: []const u8) KernelError {
        return init(.eperm, message);
    }

    pub fn enoent(message: []const u8) KernelError {
        return init(.enoent, message);
    }

    pub fn eexist(message: []const u8) KernelError {
        return init(.eexist, message);
    }

    pub fn ebusy(message: []const u8) KernelError {
        return init(.ebusy, message);
    }

    pub fn edeadlk(message: []const u8) KernelError {
        return init(.edeadlk, message);
    }

    pub fn enospc(message: []const u8) KernelError {
        return init(.enospc, message);
    }

    pub fn etimedout(message: []const u8) KernelError {
        return init(.etimedout, message);
    }

    pub fn erevConflict(message: []const u8) KernelError {
        return init(.erev_conflict, message);
    }

    pub fn einternal(message: []const u8) KernelError {
        return init(.einternal, message);
    }

    pub fn clone(self: KernelError, gpa: std.mem.Allocator) std.mem.Allocator.Error!KernelError {
        return .{
            .code = self.code,
            .message = try gpa.dupe(u8, self.message),
        };
    }

    pub fn deinit(self: KernelError, gpa: std.mem.Allocator) void {
        gpa.free(self.message);
    }

    pub fn eql(a: KernelError, b: KernelError) bool {
        return a.code == b.code and std.mem.eql(u8, a.message, b.message);
    }

    pub fn format(self: KernelError, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.print("{f}: {s}", .{ self.code, self.message });
    }
};

test "canonical error constructors and strings cover all 9 RFC-0002 codes" {
    const cases = [_]struct { err: KernelError, str: []const u8, zig_err: Error }{
        .{ .err = KernelError.eperm("a"), .str = "EPERM", .zig_err = error.Eperm },
        .{ .err = KernelError.enoent("b"), .str = "ENOENT", .zig_err = error.Enoent },
        .{ .err = KernelError.eexist("c"), .str = "EEXIST", .zig_err = error.Eexist },
        .{ .err = KernelError.ebusy("d"), .str = "EBUSY", .zig_err = error.Ebusy },
        .{ .err = KernelError.edeadlk("e"), .str = "EDEADLK", .zig_err = error.Edeadlk },
        .{ .err = KernelError.enospc("f"), .str = "ENOSPC", .zig_err = error.Enospc },
        .{ .err = KernelError.etimedout("g"), .str = "ETIMEDOUT", .zig_err = error.Etimedout },
        .{ .err = KernelError.erevConflict("h"), .str = "EREV_CONFLICT", .zig_err = error.ErevConflict },
        .{ .err = KernelError.einternal("i"), .str = "EINTERNAL", .zig_err = error.Einternal },
    };
    for (cases) |c| {
        try std.testing.expectEqualStrings(c.str, c.err.code.asStr());
        try std.testing.expectEqual(@as(?KernelErrorCode, c.err.code), KernelErrorCode.fromStr(c.str));
        try std.testing.expectEqual(c.zig_err, c.err.code.toError());
        try std.testing.expectEqual(c.err.code, KernelErrorCode.fromError(c.zig_err));
    }
    try std.testing.expectEqual(@as(?KernelErrorCode, null), KernelErrorCode.fromStr("UNKNOWN"));

    var buf: [64]u8 = undefined;
    const formatted = try std.fmt.bufPrint(&buf, "{f}", .{KernelError.edeadlk("wait cycle")});
    try std.testing.expectEqualStrings("EDEADLK: wait cycle", formatted);
}
