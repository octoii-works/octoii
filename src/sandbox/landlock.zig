//! Linux Landlock ABI rule builder and native syscall application (`builtin.os.tag == .linux`).
//! Compiles cleanly on non-Linux hosts (`apply` explicitly returns `error.UnsupportedPlatform`).

const std = @import("std");
const builtin = @import("builtin");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;

// Linux Landlock ABI v1-v5 constants
pub const ACCESS_FS_EXECUTE: u64 = 1 << 0;
pub const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
pub const ACCESS_FS_READ_FILE: u64 = 1 << 2;
pub const ACCESS_FS_READ_DIR: u64 = 1 << 3;
pub const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
pub const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
pub const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
pub const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
pub const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
pub const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
pub const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
pub const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
pub const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
pub const ACCESS_FS_REFER: u64 = 1 << 13;
pub const ACCESS_FS_TRUNCATE: u64 = 1 << 14;

pub const ACCESS_FS_READ_ALL: u64 = ACCESS_FS_EXECUTE | ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR;
pub const ACCESS_FS_WRITE_ALL: u64 =
    ACCESS_FS_WRITE_FILE |
    ACCESS_FS_REMOVE_DIR |
    ACCESS_FS_REMOVE_FILE |
    ACCESS_FS_MAKE_CHAR |
    ACCESS_FS_MAKE_DIR |
    ACCESS_FS_MAKE_REG |
    ACCESS_FS_MAKE_SOCK |
    ACCESS_FS_MAKE_FIFO |
    ACCESS_FS_MAKE_BLOCK |
    ACCESS_FS_MAKE_SYM |
    ACCESS_FS_REFER |
    ACCESS_FS_TRUNCATE;
pub const ACCESS_FS_ALL: u64 = ACCESS_FS_READ_ALL | ACCESS_FS_WRITE_ALL;

pub const ACCESS_NET_BIND_TCP: u64 = 1 << 0;
pub const ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;
pub const ACCESS_NET_ALL: u64 = ACCESS_NET_BIND_TCP | ACCESS_NET_CONNECT_TCP;

pub const RULE_PATH_BENEATH: u32 = 1;
pub const RULE_NET_PORT: u32 = 2;

/// Matches Linux `struct landlock_ruleset_attr` (16 bytes).
pub const RulesetAttr = extern struct {
    handled_access_fs: u64,
    handled_access_net: u64,
};

/// Matches packed Linux `struct landlock_path_beneath_attr` (12 bytes on wire).
pub const PathBeneathAttrBytes = struct {
    bytes: [12]u8,

    pub fn init(allowed_access: u64, parent_fd: i32) PathBeneathAttrBytes {
        var out: [12]u8 = undefined;
        std.mem.writeInt(u64, out[0..8], allowed_access, .little);
        std.mem.writeInt(i32, out[8..12], parent_fd, .little);
        return .{ .bytes = out };
    }
};

pub const PathRule = struct {
    path: []u8,
    access_flags: u64,
};

pub const NetPortRule = struct {
    port: u64,
    access_flags: u64,
};

pub const LandlockPlan = struct {
    handled_access_fs: u64,
    handled_access_net: u64,
    path_rules: []PathRule,
    net_rules: []NetPortRule,

    pub fn deinit(self: *LandlockPlan, gpa: std.mem.Allocator) void {
        for (self.path_rules) |r| gpa.free(r.path);
        if (self.path_rules.len > 0) gpa.free(self.path_rules);
        if (self.net_rules.len > 0) gpa.free(self.net_rules);
        self.* = undefined;
    }
};

/// Pure cross-platform builder mapping `FsScope` and `NetScope` to Landlock ABI v4/v5 rules.
pub fn buildPlan(
    gpa: std.mem.Allocator,
    fs_scope: core.FsScope,
    net_scope: core.NetScope,
    proxy_ports: []const u16,
) (kernel_error.Error || std.mem.Allocator.Error)!LandlockPlan {
    var path_rules: std.ArrayList(PathRule) = .empty;
    errdefer {
        for (path_rules.items) |r| gpa.free(r.path);
        path_rules.deinit(gpa);
    }

    for (fs_scope.mounts) |mount| {
        if (!core.fs_scope.isValidNormalizedAbsolute(mount.path)) return error.Eperm;
        const flags: u64 = switch (mount.mode) {
            .read_only => ACCESS_FS_READ_ALL,
            .read_write => ACCESS_FS_ALL,
        };
        try path_rules.append(gpa, .{
            .path = try gpa.dupe(u8, mount.path),
            .access_flags = flags,
        });
    }

    var net_rules: std.ArrayList(NetPortRule) = .empty;
    errdefer net_rules.deinit(gpa);

    const handled_net: u64 = switch (net_scope) {
        .full => 0,
        .none => ACCESS_NET_ALL,
        .proxy_only => blk: {
            for (proxy_ports) |port| {
                try net_rules.append(gpa, .{
                    .port = port,
                    .access_flags = ACCESS_NET_CONNECT_TCP,
                });
            }
            break :blk ACCESS_NET_ALL;
        },
    };

    return .{
        .handled_access_fs = ACCESS_FS_ALL,
        .handled_access_net = handled_net,
        .path_rules = try path_rules.toOwnedSlice(gpa),
        .net_rules = try net_rules.toOwnedSlice(gpa),
    };
}

pub const ApplyError = kernel_error.Error || error{UnsupportedPlatform};

/// Applies `plan` to the current Linux thread via `prctl(PR_SET_NO_NEW_PRIVS)` + `landlock_*` syscalls.
/// Always returns `error.UnsupportedPlatform` cleanly on macOS / non-Linux targets.
pub fn apply(io: std.Io, plan: LandlockPlan) ApplyError!void {
    _ = io;
    if (comptime builtin.os.tag != .linux) {
        return error.UnsupportedPlatform;
    } else {
        const linux = std.os.linux;

        // PR_SET_NO_NEW_PRIVS = 38
        if (linux.errno(linux.prctl(38, 1, 0, 0, 0)) != .SUCCESS) {
            return error.Eperm;
        }

        var attr: RulesetAttr = .{
            .handled_access_fs = plan.handled_access_fs,
            .handled_access_net = plan.handled_access_net,
        };
        const rc_create = linux.syscall3(
            .landlock_create_ruleset,
            @intFromPtr(&attr),
            @sizeOf(RulesetAttr),
            0,
        );
        if (linux.errno(rc_create) != .SUCCESS) {
            return error.Einternal;
        }
        const ruleset_fd: std.posix.fd_t = @intCast(rc_create);
        defer _ = linux.close(ruleset_fd);

        for (plan.path_rules) |rule| {
            var path_buf: [4097]u8 = undefined;
            if (rule.path.len >= path_buf.len) return error.Eperm;
            @memcpy(path_buf[0..rule.path.len], rule.path);
            path_buf[rule.path.len] = 0;

            const open_rc = linux.open(@ptrCast(&path_buf), .{ .PATH = true, .CLOEXEC = true }, 0);
            if (linux.errno(open_rc) != .SUCCESS) return error.Enoent;
            const path_fd: std.posix.fd_t = @intCast(open_rc);
            defer _ = linux.close(path_fd);

            const path_attr = PathBeneathAttrBytes.init(rule.access_flags, path_fd);
            const add_rc = linux.syscall4(
                .landlock_add_rule,
                @intCast(ruleset_fd),
                RULE_PATH_BENEATH,
                @intFromPtr(&path_attr.bytes),
                0,
            );
            if (linux.errno(add_rc) != .SUCCESS) return error.Einternal;
        }

        const restrict_rc = linux.syscall2(.landlock_restrict_self, @intCast(ruleset_fd), 0);
        if (linux.errno(restrict_rc) != .SUCCESS) return error.Eperm;
    }
}

test "Landlock buildPlan generates FS and Net rules and returns UnsupportedPlatform cleanly on macOS" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    const mounts = [_]core.VerifiedMount{
        .{ .path = "/workspace/rw", .device = 1, .inode = 1, .mode = .read_write },
        .{ .path = "/workspace/ro", .device = 1, .inode = 2, .mode = .read_only },
    };
    const scope: core.FsScope = .{ .cwd = "/workspace/rw", .mounts = @constCast(&mounts) };

    var plan = try buildPlan(gpa, scope, .proxy_only, &.{9090});
    defer plan.deinit(gpa);

    try std.testing.expectEqual(@as(usize, 2), plan.path_rules.len);
    try std.testing.expectEqual(ACCESS_FS_ALL, plan.path_rules[0].access_flags);
    try std.testing.expectEqual(ACCESS_FS_READ_ALL, plan.path_rules[1].access_flags);
    try std.testing.expectEqual(ACCESS_NET_ALL, plan.handled_access_net);
    try std.testing.expectEqual(@as(usize, 1), plan.net_rules.len);
    try std.testing.expectEqual(@as(u64, 9090), plan.net_rules[0].port);

    if (builtin.os.tag != .linux) {
        try std.testing.expectError(error.UnsupportedPlatform, apply(io, plan));
    }
}
