//! macOS Seatbelt (SBPL) sandbox profile generator from `FsScope` + `NetScope`.
//!
//! Pure deterministic generator (cross-platform compilable), strictly validating and
//! escaping every path so crafted directory names cannot inject SBPL rules.

const std = @import("std");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;

pub const SeatbeltOptions = struct {
    proxy_ports: []const u16 = &.{},
    allowed_uds_paths: []const []const u8 = &.{},
    allow_system_read: bool = true,
};

/// Writes `raw` escaped as an SBPL double-quoted string literal body (`\` and `"` escaped).
/// Rejects NUL bytes and ASCII control chars (`< 0x20` or `0x7f`) with `error.Eperm`.
pub fn writeEscapedSbplString(w: *std.Io.Writer, raw: []const u8) (kernel_error.Error || std.Io.Writer.Error)!void {
    for (raw) |ch| {
        if (ch < 0x20 or ch == 0x7f) return error.Eperm;
        switch (ch) {
            '\\' => try w.writeAll("\\\\"),
            '"' => try w.writeAll("\\\""),
            else => try w.writeByte(ch),
        }
    }
}

/// Generates a deterministic macOS Seatbelt `(version 1) (deny default) ...` profile
/// strictly matching `fs_scope` mounts and `net_scope`.
pub fn generateSeatbeltProfile(
    gpa: std.mem.Allocator,
    fs_scope: core.FsScope,
    net_scope: core.NetScope,
    opts: SeatbeltOptions,
) (kernel_error.Error || std.mem.Allocator.Error)![]u8 {
    if (fs_scope.cwd.len > 0 and !core.fs_scope.isValidNormalizedAbsolute(fs_scope.cwd)) {
        return error.Eperm;
    }
    for (fs_scope.mounts) |m| {
        if (!core.fs_scope.isValidNormalizedAbsolute(m.path)) return error.Eperm;
    }
    for (opts.allowed_uds_paths) |p| {
        if (!core.fs_scope.isValidNormalizedAbsolute(p)) return error.Eperm;
    }

    var aw: std.Io.Writer.Allocating = .init(gpa);
    errdefer aw.deinit();
    const w = &aw.writer;

    w.writeAll(
        \\(version 1)
        \\(deny default)
        \\(allow process-exec*)
        \\(allow process-fork)
        \\(allow signal (target same-sandbox))
        \\(allow sysctl-read)
        \\
    ) catch return error.OutOfMemory;

    if (opts.allow_system_read) {
        w.writeAll(
            \\(allow file-read*
            \\    (literal "/")
            \\    (subpath "/System/Library")
            \\    (subpath "/usr/lib")
            \\    (subpath "/usr/share")
            \\    (subpath "/bin")
            \\    (subpath "/usr/bin")
            \\    (literal "/dev/null")
            \\    (literal "/dev/zero")
            \\    (literal "/dev/urandom")
            \\    (literal "/dev/random")
            \\    (literal "/dev/tty"))
            \\(allow file-write* (literal "/dev/null") (literal "/dev/tty"))
            \\
        ) catch return error.OutOfMemory;
    }

    for (fs_scope.mounts) |mount| {
        switch (mount.mode) {
            .read_only => w.writeAll("(allow file-read* (subpath \"") catch return error.OutOfMemory,
            .read_write => w.writeAll("(allow file-read* file-write* (subpath \"") catch return error.OutOfMemory,
        }
        writeEscapedSbplString(w, mount.path) catch |err| switch (err) {
            error.WriteFailed => return error.OutOfMemory,
            else => |e| return e,
        };
        w.writeAll("\"))\n") catch return error.OutOfMemory;
    }

    switch (net_scope) {
        .none => {
            w.writeAll("(deny network*)\n") catch return error.OutOfMemory;
        },
        .proxy_only => {
            w.writeAll("(deny network*)\n") catch return error.OutOfMemory;
            if (opts.proxy_ports.len == 0) {
                w.writeAll("(allow network-outbound (remote ip \"localhost:*\"))\n") catch return error.OutOfMemory;
            } else {
                for (opts.proxy_ports) |port| {
                    w.print("(allow network-outbound (remote ip \"localhost:{d}\"))\n", .{port}) catch return error.OutOfMemory;
                }
            }
        },
        .full => {
            w.writeAll("(allow network*)\n") catch return error.OutOfMemory;
        },
    }

    // Emit UDS allow rules AFTER `(deny network*)` because SBPL evaluates last-matching-rule-wins.
    for (opts.allowed_uds_paths) |uds_path| {
        w.writeAll("(allow network-outbound (remote unix-socket (path-literal \"") catch return error.OutOfMemory;
        writeEscapedSbplString(w, uds_path) catch |err| switch (err) {
            error.WriteFailed => return error.OutOfMemory,
            else => |e| return e,
        };
        w.writeAll("\")))\n") catch return error.OutOfMemory;
    }

    return try aw.toOwnedSlice();
}

test "generateSeatbeltProfile distinguishes mount modes, NetScope, and blocks SBPL injection" {
    const gpa = std.testing.allocator;

    const mounts = [_]core.VerifiedMount{
        .{ .path = "/workspace/app", .device = 1, .inode = 10, .mode = .read_write },
        .{ .path = "/workspace/ref", .device = 1, .inode = 20, .mode = .read_only },
    };
    const scope: core.FsScope = .{ .cwd = "/workspace/app", .mounts = @constCast(&mounts) };

    const p_none = try generateSeatbeltProfile(gpa, scope, .none, .{});
    defer gpa.free(p_none);
    try std.testing.expect(std.mem.startsWith(u8, p_none, "(version 1)\n(deny default)\n"));
    try std.testing.expect(std.mem.indexOf(u8, p_none, "(allow file-read* file-write* (subpath \"/workspace/app\"))") != null);
    try std.testing.expect(std.mem.indexOf(u8, p_none, "(allow file-read* (subpath \"/workspace/ref\"))") != null);
    try std.testing.expect(std.mem.indexOf(u8, p_none, "(deny network*)") != null);

    const p_proxy = try generateSeatbeltProfile(gpa, scope, .proxy_only, .{
        .proxy_ports = &.{8443},
        .allowed_uds_paths = &.{"/tmp/octoii.sock"},
    });
    defer gpa.free(p_proxy);
    const deny_pos = std.mem.indexOf(u8, p_proxy, "(deny network*)").?;
    const uds_pos = std.mem.indexOf(u8, p_proxy, "/tmp/octoii.sock").?;
    try std.testing.expect(uds_pos > deny_pos);
    try std.testing.expect(std.mem.indexOf(u8, p_proxy, "localhost:8443") != null);

    const p_full = try generateSeatbeltProfile(gpa, scope, .full, .{});
    defer gpa.free(p_full);
    try std.testing.expect(std.mem.indexOf(u8, p_full, "(allow network*)") != null);

    // SBPL injection defense: quotes/backslashes escaped inside quotes, newlines/control chars rejected
    const quote_mounts = [_]core.VerifiedMount{
        .{ .path = "/tmp/foo\"bar\\baz", .device = 1, .inode = 30, .mode = .read_only },
    };
    const quote_prof = try generateSeatbeltProfile(
        gpa,
        .{ .cwd = "", .mounts = @constCast(&quote_mounts) },
        .none,
        .{ .allow_system_read = false },
    );
    defer gpa.free(quote_prof);
    try std.testing.expect(std.mem.indexOf(u8, quote_prof, "/tmp/foo\\\"bar\\\\baz") != null);

    const ctrl_mounts = [_]core.VerifiedMount{
        .{ .path = "/tmp/evil\")\n(allow default)", .device = 1, .inode = 31, .mode = .read_only },
    };
    try std.testing.expectError(
        error.Eperm,
        generateSeatbeltProfile(gpa, .{ .cwd = "", .mounts = @constCast(&ctrl_mounts) }, .none, .{}),
    );
}
