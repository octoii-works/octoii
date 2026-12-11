//! RFC-0002 §1.1 & §4.2: Vault credential binding, host allowlist enforcement,
//! URL spoofing rejection, and header authorization/injection.

const std = @import("std");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;
const ssrf = @import("ssrf.zig");

pub const HttpHeader = struct {
    name: []const u8,
    value: []const u8,
};

pub const AuthInjection = union(enum) {
    bearer,
    header: []const u8,
    basic: struct {
        username: []const u8,
    },
};

pub const SecretRule = struct {
    secret_ref: []const u8,
    hosts: []const []const u8,
    allowed_schemes: []const []const u8 = &.{"https"},
    injection: AuthInjection = .bearer,
    allow_private: bool = false,
};

pub const AuthorizedRequest = struct {
    gpa: std.mem.Allocator,
    uri: std.Uri,
    host: []u8,
    scheme: []u8,
    port: u16,
    allow_private: bool,
    literal_ip: ?std.Io.net.IpAddress,
    /// Caller + injected headers (including privileged credential header).
    headers: []HttpHeader,
    /// Sensitive substrings to feed into `StreamRedactor` and scrub on `deinit`.
    redact_secrets: [][]u8,

    pub fn deinit(self: *AuthorizedRequest) void {
        for (self.headers) |h| {
            std.crypto.secureZero(u8, @constCast(h.name));
            std.crypto.secureZero(u8, @constCast(h.value));
            self.gpa.free(h.name);
            self.gpa.free(h.value);
        }
        if (self.headers.len > 0) self.gpa.free(self.headers);
        for (self.redact_secrets) |s| {
            std.crypto.secureZero(u8, s);
            self.gpa.free(s);
        }
        if (self.redact_secrets.len > 0) self.gpa.free(self.redact_secrets);
        self.gpa.free(self.host);
        self.gpa.free(self.scheme);
        self.* = undefined;
    }
};

/// Kernel-owned Vault store holding secret values in zeroized `RedactedBytes`.
pub const VaultStore = struct {
    const StoredRule = struct {
        secret: core.secrets.RedactedBytes,
        hosts: [][]u8,
        allowed_schemes: [][]u8,
        injection: OwnedInjection,
        allow_private: bool,

        const OwnedInjection = union(enum) {
            bearer,
            header: []u8,
            basic: []u8,
        };

        fn deinit(self: *StoredRule, gpa: std.mem.Allocator) void {
            self.secret.deinit(gpa);
            for (self.hosts) |h| gpa.free(h);
            gpa.free(self.hosts);
            for (self.allowed_schemes) |s| gpa.free(s);
            gpa.free(self.allowed_schemes);
            switch (self.injection) {
                .bearer => {},
                .header => |n| gpa.free(n),
                .basic => |u| gpa.free(u),
            }
        }
    };

    gpa: std.mem.Allocator,
    entries: std.StringHashMapUnmanaged(StoredRule) = .empty,

    pub fn init(gpa: std.mem.Allocator) VaultStore {
        return .{ .gpa = gpa };
    }

    pub fn deinit(self: *VaultStore) void {
        var it = self.entries.iterator();
        while (it.next()) |kv| {
            self.gpa.free(kv.key_ptr.*);
            kv.value_ptr.deinit(self.gpa);
        }
        self.entries.deinit(self.gpa);
        self.* = undefined;
    }

    pub fn putSecret(
        self: *VaultStore,
        rule: SecretRule,
        secret_value: []const u8,
    ) (kernel_error.Error || std.mem.Allocator.Error)!void {
        _ = try core.SecretRef.parse(rule.secret_ref);
        if (secret_value.len == 0 or rule.hosts.len == 0 or rule.allowed_schemes.len == 0) {
            return error.Eperm;
        }
        if (hasCtlOrCrLf(secret_value)) return error.Eperm;

        var hosts = try self.gpa.alloc([]u8, rule.hosts.len);
        var host_count: usize = 0;
        errdefer {
            for (hosts[0..host_count]) |h| self.gpa.free(h);
            self.gpa.free(hosts);
        }
        for (rule.hosts, 0..) |h, i| {
            if (h.len == 0 or hasCtlOrCrLf(h)) return error.Eperm;
            hosts[i] = try allocLowerAscii(self.gpa, h);
            host_count += 1;
        }

        var schemes = try self.gpa.alloc([]u8, rule.allowed_schemes.len);
        var scheme_count: usize = 0;
        errdefer {
            for (schemes[0..scheme_count]) |s| self.gpa.free(s);
            self.gpa.free(schemes);
        }
        for (rule.allowed_schemes, 0..) |s, i| {
            if (!std.ascii.eqlIgnoreCase(s, "https") and !std.ascii.eqlIgnoreCase(s, "http")) {
                return error.Eperm;
            }
            schemes[i] = try allocLowerAscii(self.gpa, s);
            scheme_count += 1;
        }

        const owned_inj: StoredRule.OwnedInjection = switch (rule.injection) {
            .bearer => .bearer,
            .header => |h| blk: {
                if (!isValidHeaderName(h)) return error.Eperm;
                break :blk .{ .header = try self.gpa.dupe(u8, h) };
            },
            .basic => |b| blk: {
                if (hasCtlOrCrLf(b.username) or std.mem.indexOfScalar(u8, b.username, ':') != null) {
                    return error.Eperm;
                }
                break :blk .{ .basic = try self.gpa.dupe(u8, b.username) };
            },
        };
        errdefer switch (owned_inj) {
            .bearer => {},
            .header => |h| self.gpa.free(h),
            .basic => |u| self.gpa.free(u),
        };

        var redacted_secret = try core.secrets.RedactedBytes.initCopy(self.gpa, secret_value);
        errdefer redacted_secret.deinit(self.gpa);

        const key_copy = try self.gpa.dupe(u8, rule.secret_ref);
        errdefer self.gpa.free(key_copy);

        const gop = try self.entries.getOrPut(self.gpa, key_copy);
        if (gop.found_existing) {
            self.gpa.free(key_copy);
            gop.value_ptr.deinit(self.gpa);
        }
        gop.value_ptr.* = .{
            .secret = redacted_secret,
            .hosts = hosts,
            .allowed_schemes = schemes,
            .injection = owned_inj,
            .allow_private = rule.allow_private,
        };
    }

    /// Validates `secret_ref`, scheme, host allowlist (blocking `@` userinfo spoofing),
    /// literal SSRF checks, and builds sanitized + injected headers.
    pub fn authorizeAndInject(
        self: *const VaultStore,
        gpa: std.mem.Allocator,
        secret_ref: []const u8,
        url: []const u8,
        client_headers: []const HttpHeader,
    ) (kernel_error.Error || std.mem.Allocator.Error)!AuthorizedRequest {
        _ = try core.SecretRef.parse(secret_ref);
        const entry = self.entries.get(secret_ref) orelse return error.Enoent;

        if (url.len == 0 or hasCtlOrCrLf(url)) return error.Eperm;
        // Reject raw backslashes or whitespace anywhere in URI authority to prevent parser confusion.
        if (std.mem.indexOfAny(u8, url, "\\ \t") != null) return error.Eperm;

        const uri = std.Uri.parse(url) catch return error.Eperm;
        // Strictly reject `user@host` / `user:pass@host` authority spoofing!
        if (uri.user != null or uri.password != null) return error.Eperm;

        const scheme_lower = try allocLowerAscii(gpa, uri.scheme);
        errdefer gpa.free(scheme_lower);

        var scheme_ok = false;
        for (entry.allowed_schemes) |allowed_s| {
            if (std.mem.eql(u8, scheme_lower, allowed_s)) {
                scheme_ok = true;
                break;
            }
        }
        if (!scheme_ok) return error.Eperm;

        const host_comp = uri.host orelse return error.Eperm;
        var host_raw_buf: [512]u8 = undefined;
        const host_raw = host_comp.toRaw(&host_raw_buf) catch return error.Eperm;
        if (host_raw.len == 0 or hasCtlOrCrLf(host_raw)) return error.Eperm;
        if (std.mem.indexOfAny(u8, host_raw, "@/\\ \t") != null) return error.Eperm;

        const host_lower = try allocLowerAscii(gpa, host_raw);
        errdefer gpa.free(host_lower);

        var host_matched = false;
        for (entry.hosts) |pattern| {
            if (hostMatchesPattern(host_lower, pattern)) {
                host_matched = true;
                break;
            }
        }
        if (!host_matched) return error.Eperm;

        // Literal IP SSRF gate (e.g. direct https://127.0.0.1 or [::ffff:169.254.169.254])
        const literal_ip = try ssrf.validateLiteralHost(host_lower, entry.allow_private);

        const default_port: u16 = if (std.mem.eql(u8, scheme_lower, "https")) 443 else 80;
        const port = uri.port orelse default_port;

        // Build injected header name + value and redaction list
        const target_hdr_name: []const u8 = switch (entry.injection) {
            .bearer, .basic => "Authorization",
            .header => |h| h,
        };
        const secret_plain = entry.secret.expose();

        const injected_val = switch (entry.injection) {
            .bearer => try std.fmt.allocPrint(gpa, "Bearer {s}", .{secret_plain}),
            .header => try gpa.dupe(u8, secret_plain),
            .basic => |user| blk: {
                const creds = try std.fmt.allocPrint(gpa, "{s}:{s}", .{ user, secret_plain });
                defer {
                    std.crypto.secureZero(u8, creds);
                    gpa.free(creds);
                }
                const enc_len = std.base64.standard.Encoder.calcSize(creds.len);
                const out = try gpa.alloc(u8, "Basic ".len + enc_len);
                @memcpy(out[0.."Basic ".len], "Basic ");
                _ = std.base64.standard.Encoder.encode(out["Basic ".len..], creds);
                break :blk out;
            },
        };
        errdefer {
            std.crypto.secureZero(u8, injected_val);
            gpa.free(injected_val);
        }

        var out_headers: std.ArrayList(HttpHeader) = .empty;
        errdefer {
            for (out_headers.items) |h| {
                std.crypto.secureZero(u8, @constCast(h.name));
                std.crypto.secureZero(u8, @constCast(h.value));
                gpa.free(h.name);
                gpa.free(h.value);
            }
            out_headers.deinit(gpa);
        }

        for (client_headers) |ch| {
            if (!isValidHeaderName(ch.name) or hasCtlOrCrLf(ch.value)) return error.Eperm;
            // Strip any caller attempt to spoof or conflict with the injected auth header or Host header.
            if (std.ascii.eqlIgnoreCase(ch.name, target_hdr_name)) continue;
            if (std.ascii.eqlIgnoreCase(ch.name, "Host")) continue;
            if (std.ascii.eqlIgnoreCase(ch.name, "Authorization")) continue;
            try out_headers.append(gpa, .{
                .name = try gpa.dupe(u8, ch.name),
                .value = try gpa.dupe(u8, ch.value),
            });
        }
        try out_headers.append(gpa, .{
            .name = try gpa.dupe(u8, target_hdr_name),
            .value = injected_val,
        });

        var redacts: std.ArrayList([]u8) = .empty;
        errdefer {
            for (redacts.items) |s| {
                std.crypto.secureZero(u8, s);
                gpa.free(s);
            }
            redacts.deinit(gpa);
        }
        try redacts.append(gpa, try gpa.dupe(u8, secret_plain));
        if (entry.injection == .basic) {
            const b64_part = injected_val["Basic ".len..];
            if (b64_part.len > 0) {
                try redacts.append(gpa, try gpa.dupe(u8, b64_part));
            }
        }

        return .{
            .gpa = gpa,
            .uri = uri,
            .host = host_lower,
            .scheme = scheme_lower,
            .port = port,
            .allow_private = entry.allow_private,
            .literal_ip = literal_ip,
            .headers = try out_headers.toOwnedSlice(gpa),
            .redact_secrets = try redacts.toOwnedSlice(gpa),
        };
    }
};

pub fn hostMatchesPattern(host_lower: []const u8, pattern_lower: []const u8) bool {
    const clean_host = if (host_lower.len > 1 and host_lower[host_lower.len - 1] == '.')
        host_lower[0 .. host_lower.len - 1]
    else
        host_lower;
    const clean_pat = if (pattern_lower.len > 1 and pattern_lower[pattern_lower.len - 1] == '.')
        pattern_lower[0 .. pattern_lower.len - 1]
    else
        pattern_lower;

    if (std.mem.startsWith(u8, clean_pat, "*.")) {
        const suffix = clean_pat[1..]; // includes leading '.' e.g. ".openai.com"
        return clean_host.len > suffix.len and std.mem.endsWith(u8, clean_host, suffix);
    }
    return std.mem.eql(u8, clean_host, clean_pat);
}

fn allocLowerAscii(gpa: std.mem.Allocator, s: []const u8) std.mem.Allocator.Error![]u8 {
    const out = try gpa.alloc(u8, s.len);
    for (s, 0..) |ch, i| {
        out[i] = std.ascii.toLower(ch);
    }
    return out;
}

fn hasCtlOrCrLf(s: []const u8) bool {
    for (s) |ch| {
        if (ch < 0x20 or ch == 0x7f) return true;
    }
    return false;
}

fn isValidHeaderName(name: []const u8) bool {
    if (name.len == 0) return false;
    for (name) |ch| {
        const valid = std.ascii.isAlphanumeric(ch) or
            std.mem.indexOfScalar(u8, "!#$%&'*+-.^_`|~", ch) != null;
        if (!valid) return false;
    }
    return true;
}

test "VaultStore enforces host allowlist, anti-userinfo spoofing, scheme check, and secret injection" {
    const gpa = std.testing.allocator;

    var store = VaultStore.init(gpa);
    defer store.deinit();

    try store.putSecret(.{
        .secret_ref = "openai",
        .hosts = &.{ "api.openai.com", "*.trusted-ai.example" },
        .injection = .bearer,
    }, "sk-live-secret-9999");

    // Authorized HTTPS request injects Authorization: Bearer ... and strips caller Authorization
    var auth = try store.authorizeAndInject(
        gpa,
        "openai",
        "https://API.OPENAI.COM/v1/responses",
        &.{
            .{ .name = "Content-Type", .value = "application/json" },
            .{ .name = "Authorization", .value = "Bearer spoof" },
        },
    );
    defer auth.deinit();
    try std.testing.expectEqual(@as(usize, 2), auth.headers.len);
    try std.testing.expectEqualStrings("Content-Type", auth.headers[0].name);
    try std.testing.expectEqualStrings("Authorization", auth.headers[1].name);
    try std.testing.expectEqualStrings("Bearer sk-live-secret-9999", auth.headers[1].value);

    // Wildcard host matches subdomain on dot boundary only
    var sub_auth = try store.authorizeAndInject(gpa, "openai", "https://eu.trusted-ai.example/v1/chat", &.{});
    defer sub_auth.deinit();

    try std.testing.expectError(error.Eperm, store.authorizeAndInject(gpa, "openai", "https://eviltrusted-ai.example/v1", &.{}));
    try std.testing.expectError(error.Eperm, store.authorizeAndInject(gpa, "openai", "https://trusted-ai.example/v1", &.{}));

    // URL userinfo spoofing rejected!
    try std.testing.expectError(error.Eperm, store.authorizeAndInject(gpa, "openai", "https://api.openai.com@evil.com/v1", &.{}));

    // Non-HTTPS rejected when allowed_schemes defaults to ["https"]
    try std.testing.expectError(error.Eperm, store.authorizeAndInject(gpa, "openai", "http://api.openai.com/v1", &.{}));

    // Wrong domain rejected
    try std.testing.expectError(error.Eperm, store.authorizeAndInject(gpa, "openai", "https://example.com/steal", &.{}));

    // Missing secret ref -> Enoent
    try std.testing.expectError(error.Enoent, store.authorizeAndInject(gpa, "nonexistent", "https://api.openai.com/v1", &.{}));
}
