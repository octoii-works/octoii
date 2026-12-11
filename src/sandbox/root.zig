//! Octoii physical OS sandbox primitives: path verification, macOS Seatbelt SBPL,
//! Linux Landlock ABI plans, and strict child-process environment allowlisting.

const std = @import("std");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;

pub const path = @import("path.zig");
pub const seatbelt = @import("seatbelt.zig");
pub const landlock = @import("landlock.zig");

pub const MAX_SAFE_READ_BYTES = path.MAX_SAFE_READ_BYTES;
pub const SafeReadSlice = path.SafeReadSlice;
pub const verifyMountDir = path.verifyMountDir;
pub const safeReadSlice = path.safeReadSlice;
pub const generateSeatbeltProfile = seatbelt.generateSeatbeltProfile;

pub const EnvPair = struct {
    key: []const u8,
    value: []const u8,
};

pub const OwnedEnv = struct {
    arena: std.heap.ArenaAllocator,
    items: []EnvPair,

    pub fn deinit(self: *OwnedEnv) void {
        self.arena.deinit();
        self.* = undefined;
    }

    pub fn get(self: *const OwnedEnv, key: []const u8) ?[]const u8 {
        for (self.items) |p| {
            if (std.mem.eql(u8, p.key, key)) return p.value;
        }
        return null;
    }
};

pub const SandboxPlan = struct {
    net_scope: core.NetScope,
    access_mode: core.AccessMode,
    seatbelt_profile: []u8,
    landlock_plan: landlock.LandlockPlan,
    env: OwnedEnv,

    pub fn init(
        gpa: std.mem.Allocator,
        fs_scope: core.FsScope,
        net_scope: core.NetScope,
        access_mode: core.AccessMode,
        host_env: []const EnvPair,
        injected_secrets: []const EnvPair,
        sb_opts: seatbelt.SeatbeltOptions,
    ) (kernel_error.Error || std.mem.Allocator.Error)!SandboxPlan {
        var effective_scope = try fs_scope.clampAccessMode(gpa, access_mode);
        defer effective_scope.deinit(gpa);

        const sb_profile = try seatbelt.generateSeatbeltProfile(gpa, effective_scope, net_scope, sb_opts);
        errdefer gpa.free(sb_profile);

        var ll_plan = try landlock.buildPlan(gpa, effective_scope, net_scope, sb_opts.proxy_ports);
        errdefer ll_plan.deinit(gpa);

        var sanitized_env = try buildSanitizedEnv(gpa, host_env, net_scope, injected_secrets);
        errdefer sanitized_env.deinit();

        return .{
            .net_scope = net_scope,
            .access_mode = access_mode,
            .seatbelt_profile = sb_profile,
            .landlock_plan = ll_plan,
            .env = sanitized_env,
        };
    }

    pub fn deinit(self: *SandboxPlan, gpa: std.mem.Allocator) void {
        gpa.free(self.seatbelt_profile);
        self.landlock_plan.deinit(gpa);
        self.env.deinit();
        self.* = undefined;
    }
};

fn isDangerousLoaderVar(key: []const u8) bool {
    return std.ascii.startsWithIgnoreCase(key, "LD_") or
        std.ascii.startsWithIgnoreCase(key, "DYLD_") or
        std.ascii.startsWithIgnoreCase(key, "OCTOII_") or
        std.ascii.startsWithIgnoreCase(key, "OSC7901_") or
        std.ascii.startsWithIgnoreCase(key, "OSC7577_");
}

fn containsNoProxyLoopback(val: []const u8) bool {
    var has_localhost = false;
    var has_v4 = false;
    var has_v6 = false;
    var it = std.mem.splitScalar(u8, val, ',');
    while (it.next()) |raw_part| {
        const part = std.mem.trim(u8, raw_part, " \t");
        if (std.ascii.eqlIgnoreCase(part, "localhost")) has_localhost = true;
        if (std.mem.eql(u8, part, "127.0.0.1")) has_v4 = true;
        if (std.mem.eql(u8, part, "::1") or std.mem.eql(u8, part, "[::1]")) has_v6 = true;
    }
    return has_localhost and has_v4 and has_v6;
}

/// Builds a strictly sanitized child environment per RFC-0002 §4.2:
/// - filters `host_env` through `core.secrets.isAllowedHostEnv(..., allow_proxy_vars)`
///   and explicitly blocks `LD_*`, `DYLD_*`, `OCTOII_*`, `OSC7901_*`, `OSC7577_*`, and secrets
/// - in `NetScope.full`, appends `localhost,127.0.0.1,::1` to `NO_PROXY` to prevent proxy loops
/// - injects validated `OCTOII_SECRET_*` pairs supplied explicitly by the kernel boundary
pub fn buildSanitizedEnv(
    gpa: std.mem.Allocator,
    host_env: []const EnvPair,
    net_scope: core.NetScope,
    injected_secrets: []const EnvPair,
) (kernel_error.Error || std.mem.Allocator.Error)!OwnedEnv {
    var arena_state = std.heap.ArenaAllocator.init(gpa);
    errdefer arena_state.deinit();
    const arena = arena_state.allocator();

    const allow_proxy = net_scope == .full;
    var list: std.ArrayList(EnvPair) = .empty;
    var saw_no_proxy = false;

    for (host_env) |pair| {
        if (std.mem.indexOfScalar(u8, pair.key, 0) != null or std.mem.indexOfScalar(u8, pair.value, 0) != null) {
            return error.Eperm;
        }
        if (isDangerousLoaderVar(pair.key)) continue;
        if (!core.secrets.isAllowedHostEnv(pair.key, allow_proxy)) continue;

        if (allow_proxy and std.ascii.eqlIgnoreCase(pair.key, "NO_PROXY")) {
            saw_no_proxy = true;
            const merged = if (containsNoProxyLoopback(pair.value))
                try arena.dupe(u8, pair.value)
            else if (pair.value.len == 0)
                try arena.dupe(u8, "localhost,127.0.0.1,::1")
            else
                try std.fmt.allocPrint(arena, "{s},localhost,127.0.0.1,::1", .{pair.value});
            try upsertEnv(arena, &list, try arena.dupe(u8, pair.key), merged);
            continue;
        }

        try upsertEnv(arena, &list, try arena.dupe(u8, pair.key), try arena.dupe(u8, pair.value));
    }

    if (allow_proxy and !saw_no_proxy) {
        try upsertEnv(arena, &list, "NO_PROXY", "localhost,127.0.0.1,::1");
    }

    for (injected_secrets) |sec| {
        if (std.mem.indexOfScalar(u8, sec.key, 0) != null or std.mem.indexOfScalar(u8, sec.value, 0) != null) {
            return error.Eperm;
        }
        if (!std.mem.startsWith(u8, sec.key, core.secrets.ENV_PREFIX)) {
            return error.Eperm;
        }
        try upsertEnv(arena, &list, try arena.dupe(u8, sec.key), try arena.dupe(u8, sec.value));
    }

    return .{
        .arena = arena_state,
        .items = try list.toOwnedSlice(arena),
    };
}

fn upsertEnv(
    arena: std.mem.Allocator,
    list: *std.ArrayList(EnvPair),
    key: []const u8,
    value: []const u8,
) std.mem.Allocator.Error!void {
    for (list.items) |*item| {
        if (std.mem.eql(u8, item.key, key)) {
            item.value = value;
            return;
        }
    }
    try list.append(arena, .{ .key = key, .value = value });
}

test "SandboxPlan clamps read_only access mode and buildSanitizedEnv enforces allowlist and proxy isolation" {
    const gpa = std.testing.allocator;

    const host_env = [_]EnvPair{
        .{ .key = "PATH", .value = "/usr/bin:/bin" },
        .{ .key = "HOME", .value = "/Users/dev" },
        .{ .key = "OPENAI_API_KEY", .value = "sk-leak-me-not" },
        .{ .key = "LD_PRELOAD", .value = "/evil.so" },
        .{ .key = "DYLD_INSERT_LIBRARIES", .value = "/evil.dylib" },
        .{ .key = "OSC7901_TOKEN", .value = "secret-hmac" },
        .{ .key = "OCTOII_TOKEN", .value = "daemon-tok" },
        .{ .key = "HTTPS_PROXY", .value = "http://127.0.0.1:7890" },
        .{ .key = "NO_PROXY", .value = "internal.corp" },
    };

    const ref = try core.SecretRef.parse("openai");
    const env_name = try ref.toEnvName(gpa);
    defer gpa.free(env_name);

    const mounts = [_]core.VerifiedMount{
        .{ .path = "/workspace/repo", .device = 1, .inode = 42, .mode = .read_write },
    };
    const scope: core.FsScope = .{ .cwd = "/workspace/repo", .mounts = @constCast(&mounts) };

    // ProxyOnly strips HTTPS_PROXY/NO_PROXY and ReadOnly clamps write mount to read_only
    var plan_ro = try SandboxPlan.init(
        gpa,
        scope,
        .proxy_only,
        .read_only,
        &host_env,
        &.{.{ .key = env_name, .value = "injected-secret" }},
        .{ .proxy_ports = &.{9000} },
    );
    defer plan_ro.deinit(gpa);

    try std.testing.expectEqual(landlock.ACCESS_FS_READ_ALL, plan_ro.landlock_plan.path_rules[0].access_flags);
    try std.testing.expect(std.mem.indexOf(u8, plan_ro.seatbelt_profile, "file-write* (subpath") == null);
    try std.testing.expectEqualStrings("/usr/bin:/bin", plan_ro.env.get("PATH").?);
    try std.testing.expectEqualStrings("injected-secret", plan_ro.env.get("OCTOII_SECRET_OPENAI").?);
    try std.testing.expect(plan_ro.env.get("OPENAI_API_KEY") == null);
    try std.testing.expect(plan_ro.env.get("LD_PRELOAD") == null);
    try std.testing.expect(plan_ro.env.get("DYLD_INSERT_LIBRARIES") == null);
    try std.testing.expect(plan_ro.env.get("OSC7901_TOKEN") == null);
    try std.testing.expect(plan_ro.env.get("OCTOII_TOKEN") == null);
    try std.testing.expect(plan_ro.env.get("HTTPS_PROXY") == null);

    // Full NetScope passes HTTPS_PROXY and appends loopback exclusions to NO_PROXY
    var env_full = try buildSanitizedEnv(gpa, &host_env, .full, &.{});
    defer env_full.deinit();
    try std.testing.expectEqualStrings("http://127.0.0.1:7890", env_full.get("HTTPS_PROXY").?);
    try std.testing.expectEqualStrings("internal.corp,localhost,127.0.0.1,::1", env_full.get("NO_PROXY").?);
}

test {
    std.testing.refAllDecls(@This());
    std.testing.refAllDecls(path);
    std.testing.refAllDecls(seatbelt);
    std.testing.refAllDecls(landlock);
}
