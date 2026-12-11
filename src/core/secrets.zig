//! Sensitive values, `SecretRef` validation, spawn-boundary environment name mapping,
//! and sensitive environment variable redaction / allowlist guards (RFC-0002 §1.1 & §4.2).

const std = @import("std");
const kernel_error = @import("error.zig");

pub const MAX_SECRET_REF_LEN: usize = 64;
pub const ENV_PREFIX = "OCTOII_SECRET_";

/// Sensitive value wrapper that formats as `"[redacted]"` and zeroes memory on `deinit`.
pub fn Redacted(comptime T: type) type {
    return struct {
        const Self = @This();
        value: T,

        pub fn init(value: T) Self {
            return .{ .value = value };
        }

        pub fn expose(self: *const Self) *const T {
            return &self.value;
        }

        pub fn scrub(self: *Self) void {
            const bytes = std.mem.asBytes(&self.value);
            std.crypto.secureZero(u8, bytes);
        }

        pub fn format(_: Self, w: *std.Io.Writer) std.Io.Writer.Error!void {
            try w.writeAll("[redacted]");
        }
    };
}

/// Owned heap secret string that formats as `"[redacted]"` and zeroes memory before freeing.
pub const RedactedBytes = struct {
    buf: []u8,

    pub fn initCopy(gpa: std.mem.Allocator, secret: []const u8) std.mem.Allocator.Error!RedactedBytes {
        return .{ .buf = try gpa.dupe(u8, secret) };
    }

    pub fn expose(self: RedactedBytes) []const u8 {
        return self.buf;
    }

    pub fn deinit(self: *RedactedBytes, gpa: std.mem.Allocator) void {
        std.crypto.secureZero(u8, self.buf);
        gpa.free(self.buf);
        self.buf = &.{};
    }

    pub fn format(_: RedactedBytes, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.writeAll("[redacted]");
    }
};

/// Validated Vault secret reference (`1..=64` chars of `[A-Za-z0-9_.-]`).
pub const SecretRef = struct {
    name: []const u8,

    pub fn parse(raw: []const u8) kernel_error.Error!SecretRef {
        try validateSecretRef(raw);
        return .{ .name = raw };
    }

    pub fn toEnvNameBuf(self: SecretRef, out: *[ENV_PREFIX.len + MAX_SECRET_REF_LEN]u8) []const u8 {
        @memcpy(out[0..ENV_PREFIX.len], ENV_PREFIX);
        for (self.name, 0..) |ch, i| {
            out[ENV_PREFIX.len + i] = normalizeEnvChar(ch);
        }
        return out[0 .. ENV_PREFIX.len + self.name.len];
    }

    pub fn toEnvName(self: SecretRef, gpa: std.mem.Allocator) std.mem.Allocator.Error![]u8 {
        var stack_buf: [ENV_PREFIX.len + MAX_SECRET_REF_LEN]u8 = undefined;
        const env_name = self.toEnvNameBuf(&stack_buf);
        return try gpa.dupe(u8, env_name);
    }

    pub fn format(self: SecretRef, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.writeAll(self.name);
    }
};

pub fn validateSecretRef(secret_ref: []const u8) kernel_error.Error!void {
    if (secret_ref.len == 0 or secret_ref.len > MAX_SECRET_REF_LEN) {
        return error.Eperm;
    }
    for (secret_ref) |ch| {
        const valid = std.ascii.isAlphanumeric(ch) or ch == '_' or ch == '-' or ch == '.';
        if (!valid) return error.Eperm;
    }
}

fn normalizeEnvChar(ch: u8) u8 {
    if (std.ascii.isAlphanumeric(ch)) return std.ascii.toUpper(ch);
    return '_';
}

/// Base host environment variables permitted through the RFC-0002 §4.2 child process allowlist.
pub const BASE_ENV_ALLOWLIST = [_][]const u8{
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "COLORTERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TMPDIR",
    "XDG_RUNTIME_DIR",
};

/// Returns `true` if `env_name` is an Octoii internal token or common credential variable
/// that MUST be stripped from untrusted child environments or redacted on display.
pub fn isSensitiveEnvName(env_name: []const u8) bool {
    if (env_name.len == 0) return false;

    if (std.ascii.eqlIgnoreCase(env_name, "OCTOII_TOKEN") or
        std.ascii.eqlIgnoreCase(env_name, "OSC7901_TOKEN") or
        std.ascii.eqlIgnoreCase(env_name, "OSC7577_TOKEN") or
        std.ascii.startsWithIgnoreCase(env_name, "OCTOII_SECRET_"))
    {
        return true;
    }

    const sensitive_suffixes = [_][]const u8{
        "_API_KEY",
        "_SECRET_KEY",
        "_ACCESS_KEY",
        "_PRIVATE_KEY",
        "_SECRET",
        "_TOKEN",
        "_PASSWORD",
        "_PASSWD",
        "_CREDENTIALS",
    };
    for (sensitive_suffixes) |suffix| {
        if (std.ascii.endsWithIgnoreCase(env_name, suffix)) return true;
    }
    return false;
}

/// Returns `true` if `env_name` is sensitive, kernel-reserved (`OCTOII_*`, `__OCTOII_*`),
/// or a dynamic linker injection variable (`LD_*`, `DYLD_*`, `__XPC_DYLD_*`) that MUST be
/// rejected in caller-supplied `extra_env` at the spawn boundary.
pub fn isReservedOrDangerousEnvName(env_name: []const u8) bool {
    if (isSensitiveEnvName(env_name)) return true;
    const blocked_prefixes = [_][]const u8{
        "OCTOII_",
        "__OCTOII_",
        "LD_",
        "DYLD_",
        "__XPC_DYLD_",
    };
    for (blocked_prefixes) |prefix| {
        if (std.ascii.startsWithIgnoreCase(env_name, prefix)) return true;
    }
    return false;
}

/// Returns `true` if `env_name` is permitted by the child environment allowlist.
pub fn isAllowedHostEnv(env_name: []const u8, allow_proxy_vars: bool) bool {
    if (isSensitiveEnvName(env_name)) return false;
    for (BASE_ENV_ALLOWLIST) |allowed| {
        if (std.mem.eql(u8, env_name, allowed)) return true;
    }
    if (allow_proxy_vars) {
        const proxy_vars = [_][]const u8{
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
        };
        for (proxy_vars) |pv| {
            if (std.mem.eql(u8, env_name, pv)) return true;
        }
    }
    return false;
}

/// Formats `key=value` into `w`, replacing `value` with `"[redacted]"` whenever `isSensitiveEnvName(key)`.
pub fn writeRedactedEnvPair(w: *std.Io.Writer, key: []const u8, value: []const u8) std.Io.Writer.Error!void {
    if (isSensitiveEnvName(key)) {
        try w.print("{s}=[redacted]", .{key});
    } else {
        try w.print("{s}={s}", .{ key, value });
    }
}

test "Redacted scrubs secret bytes and formats as [redacted]" {
    const gpa = std.testing.allocator;

    var fixed = Redacted([32]u8).init(@splat(42));
    var fmt_buf: [32]u8 = undefined;
    const shown = try std.fmt.bufPrint(&fmt_buf, "{f}", .{fixed});
    try std.testing.expectEqualStrings("[redacted]", shown);
    fixed.scrub();
    const zero: [32]u8 = @splat(0);
    try std.testing.expectEqualSlices(u8, &zero, fixed.expose());

    var owned = try RedactedBytes.initCopy(gpa, "sk-super-secret");
    defer owned.deinit(gpa);
    const owned_shown = try std.fmt.bufPrint(&fmt_buf, "{f}", .{owned});
    try std.testing.expectEqualStrings("[redacted]", owned_shown);
}

test "SecretRef validates, maps to OCTOII_SECRET_ env names, and guards sensitive env vars" {
    const gpa = std.testing.allocator;

    const ref = try SecretRef.parse("openai.api-key_v1");
    const env_name = try ref.toEnvName(gpa);
    defer gpa.free(env_name);
    try std.testing.expectEqualStrings("OCTOII_SECRET_OPENAI_API_KEY_V1", env_name);

    try std.testing.expectError(error.Eperm, SecretRef.parse(""));
    const too_long: [65]u8 = @splat('a');
    try std.testing.expectError(error.Eperm, SecretRef.parse(&too_long));
    try std.testing.expectError(error.Eperm, SecretRef.parse("bad=key"));
    try std.testing.expectError(error.Eperm, SecretRef.parse("../escape"));

    try std.testing.expect(isSensitiveEnvName("OPENAI_API_KEY"));
    try std.testing.expect(isSensitiveEnvName("OCTOII_TOKEN"));
    try std.testing.expect(isSensitiveEnvName("OSC7901_TOKEN"));
    try std.testing.expect(isSensitiveEnvName("OCTOII_SECRET_DEMO"));
    try std.testing.expect(isSensitiveEnvName("VERY_LONG_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA_API_KEY"));
    try std.testing.expect(!isSensitiveEnvName("PATH"));
    try std.testing.expect(isReservedOrDangerousEnvName("OCTOII_PROC_ID"));
    try std.testing.expect(isReservedOrDangerousEnvName("__OCTOII_INTERNAL"));
    try std.testing.expect(isReservedOrDangerousEnvName("DYLD_INSERT_LIBRARIES"));
    try std.testing.expect(isReservedOrDangerousEnvName("LD_PRELOAD"));
    try std.testing.expect(isReservedOrDangerousEnvName("__XPC_DYLD_LIBRARY_PATH"));
    try std.testing.expect(!isReservedOrDangerousEnvName("MY_APP_MODE"));

    try std.testing.expect(isAllowedHostEnv("PATH", false));
    try std.testing.expect(!isAllowedHostEnv("OPENAI_API_KEY", true));
    try std.testing.expect(!isAllowedHostEnv("HTTPS_PROXY", false));
    try std.testing.expect(isAllowedHostEnv("HTTPS_PROXY", true));

    var aw: std.Io.Writer.Allocating = .init(gpa);
    defer aw.deinit();
    try writeRedactedEnvPair(&aw.writer, "AWS_SECRET_ACCESS_KEY", "secret123");
    try std.testing.expectEqualStrings("AWS_SECRET_ACCESS_KEY=[redacted]", aw.written());
}
