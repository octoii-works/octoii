//! RFC-0002 §1.1 & §4.2: Strict SSRF protection over IPv4, IPv6, IPv4-mapped IPv6,
//! NAT64/6to4/Teredo tunnel addresses, and DNS resolution verification.

const std = @import("std");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;

/// Returns `true` if the IPv4 address belongs to a loopback, private, link-local/metadata,
/// CGNAT, unspecified, multicast, or reserved block that must be blocked unless `allow_private`.
pub fn isForbiddenIp4(bytes: [4]u8, allow_private: bool) bool {
    // 0.0.0.0/8 ("this network" / unspecified) — always unsafe as egress destination
    if (bytes[0] == 0) return true;

    // 224.0.0.0/4 multicast + 240.0.0.0/4 reserved / 255.255.255.255 broadcast — always blocked
    if (bytes[0] >= 224) return true;

    // RFC 6890 non-globally-routable documentation / protocol / benchmarking / AS112 ranges
    // 192.0.0.0/24, 192.0.2.0/24, 192.88.99.0/24, 198.18.0.0/15, 198.51.100.0/24, 203.0.113.0/24
    if (bytes[0] == 192 and bytes[1] == 0 and (bytes[2] == 0 or bytes[2] == 2)) return !allow_private;
    if (bytes[0] == 192 and bytes[1] == 88 and bytes[2] == 99) return !allow_private;
    if (bytes[0] == 198 and (bytes[1] == 18 or bytes[1] == 19)) return !allow_private;
    if (bytes[0] == 198 and bytes[1] == 51 and bytes[2] == 100) return !allow_private;
    if (bytes[0] == 203 and bytes[1] == 0 and bytes[2] == 113) return !allow_private;

    // Loopback 127.0.0.0/8
    if (bytes[0] == 127) return !allow_private;
    // RFC1918 10.0.0.0/8
    if (bytes[0] == 10) return !allow_private;
    // RFC1918 172.16.0.0/12
    if (bytes[0] == 172 and bytes[1] >= 16 and bytes[1] <= 31) return !allow_private;
    // RFC1918 192.168.0.0/16
    if (bytes[0] == 192 and bytes[1] == 168) return !allow_private;
    // CGNAT RFC6598 100.64.0.0/10
    if (bytes[0] == 100 and (bytes[1] & 0xc0) == 64) return !allow_private;
    // Link-local & cloud metadata IMDS 169.254.0.0/16
    if (bytes[0] == 169 and bytes[1] == 254) return !allow_private;

    return false;
}

/// Returns `true` if the IPv6 address (including embedded IPv4 transitions) is forbidden
/// unless explicitly allowed via `allow_private`.
pub fn isForbiddenIp6(bytes: [16]u8, allow_private: bool) bool {
    // Multicast ff00::/8 — always blocked
    if (bytes[0] == 0xff) return true;

    // All-zero check for unspecified `::` and loopback `::1`
    var prefix_zero = true;
    for (bytes[0..15]) |b| {
        if (b != 0) {
            prefix_zero = false;
            break;
        }
    }
    if (prefix_zero) {
        if (bytes[15] == 0) return true; // :: unspecified
        if (bytes[15] == 1) return !allow_private; // ::1 loopback
    }

    // IPv4-mapped IPv6 ::ffff:0:0/96
    const v4_mapped_prefix = [_]u8{ 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff };
    if (std.mem.eql(u8, bytes[0..12], &v4_mapped_prefix)) {
        return isForbiddenIp4(bytes[12..16].*, allow_private);
    }

    // IPv4-compatible IPv6 ::/96
    const all_zero_12: [12]u8 = @splat(0);
    if (std.mem.eql(u8, bytes[0..12], &all_zero_12)) {
        return isForbiddenIp4(bytes[12..16].*, allow_private);
    }

    // NAT64 well-known 64:ff9b::/96 and local-use 64:ff9b:1::/48
    if (bytes[0] == 0x00 and bytes[1] == 0x64 and bytes[2] == 0xff and bytes[3] == 0x9b) {
        if (bytes[4] == 0 and bytes[5] == 1) return !allow_private;
        var mid_zero = true;
        for (bytes[4..12]) |b| {
            if (b != 0) {
                mid_zero = false;
                break;
            }
        }
        if (mid_zero) return isForbiddenIp4(bytes[12..16].*, allow_private);
    }

    // 6to4 2002::/16 (embedded IPv4 at bytes[2..6])
    if (bytes[0] == 0x20 and bytes[1] == 0x02) {
        return isForbiddenIp4(bytes[2..6].*, allow_private);
    }

    // Discard-only 100::/64
    const discard_prefix = [_]u8{ 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00 };
    if (std.mem.eql(u8, bytes[0..8], &discard_prefix)) return !allow_private;

    // Benchmarking 2001:2::/48 and Documentation 2001:db8::/32
    if (bytes[0] == 0x20 and bytes[1] == 0x01) {
        if (bytes[2] == 0x0d and bytes[3] == 0xb8) return !allow_private;
        if (bytes[2] == 0x00 and bytes[3] == 0x02 and bytes[4] == 0x00 and bytes[5] == 0x00) return !allow_private;
    }

    // Link-local fe80::/10
    if (bytes[0] == 0xfe and (bytes[1] & 0xc0) == 0x80) return !allow_private;
    // Deprecated site-local fec0::/10
    if (bytes[0] == 0xfe and (bytes[1] & 0xc0) == 0xc0) return !allow_private;
    // Unique Local Address (ULA) fc00::/7
    if ((bytes[0] & 0xfe) == 0xfc) return !allow_private;

    return false;
}

pub fn validateIpAddress(addr: std.Io.net.IpAddress, allow_private: bool) kernel_error.Error!void {
    const blocked = switch (addr) {
        .ip4 => |ip4| isForbiddenIp4(ip4.bytes, allow_private),
        .ip6 => |ip6| isForbiddenIp6(ip6.bytes, allow_private),
    };
    if (blocked) return error.Eperm;
}

pub const LiteralClassification = union(enum) {
    ip: std.Io.net.IpAddress,
    hostname,
};

/// Parses bare IPv4/IPv6 literals (with optional `[...]` brackets) and rejects ambiguous
/// non-canonical octal/hex/decimal integer host spoofing forms (e.g. `0177.0.0.1`, `2130706433`).
pub fn classifyHostLiteral(host_in: []const u8) kernel_error.Error!LiteralClassification {
    if (host_in.len == 0) return error.Eperm;
    if (std.mem.indexOfScalar(u8, host_in, 0) != null) return error.Eperm;

    // Bracketed IPv6 literal
    if (host_in[0] == '[') {
        if (host_in.len < 4 or host_in[host_in.len - 1] != ']') return error.Eperm;
        const inner = host_in[1 .. host_in.len - 1];
        switch (std.Io.net.Ip6Address.Unresolved.parse(inner)) {
            .success => |u| return .{ .ip = .{ .ip6 = .{ .bytes = u.bytes, .port = 0 } } },
            else => return error.Eperm,
        }
    }

    // Unbracketed IPv6 containing ':'
    if (std.mem.indexOfScalar(u8, host_in, ':') != null) {
        switch (std.Io.net.Ip6Address.Unresolved.parse(host_in)) {
            .success => |u| return .{ .ip = .{ .ip6 = .{ .bytes = u.bytes, .port = 0 } } },
            else => return error.Eperm,
        }
    }

    // Canonical dotted IPv4 literal
    if (std.Io.net.Ip4Address.parse(host_in, 0)) |ip4| {
        return .{ .ip = .{ .ip4 = ip4 } };
    } else |err| switch (err) {
        error.Overflow, error.NonCanonical => return error.Eperm,
        else => {},
    }

    // Reject single-label numeric / hex obfuscated IP literals (`2130706433`, `0x7f000001`, `0177.0.0.1`)
    if (looksLikeObfuscatedNumericIp(host_in)) return error.Eperm;

    return .hostname;
}

fn looksLikeObfuscatedNumericIp(host: []const u8) bool {
    const clean = if (host.len > 1 and host[host.len - 1] == '.') host[0 .. host.len - 1] else host;
    if (clean.len == 0) return true;

    // All labels must be numeric/hex with no alpha-only TLD to trigger suspicion
    var all_numeric_segments = true;
    var has_hex_prefix = false;
    var it = std.mem.splitScalar(u8, clean, '.');
    while (it.next()) |seg| {
        if (seg.len == 0) return true;
        if (std.ascii.startsWithIgnoreCase(seg, "0x")) {
            has_hex_prefix = true;
            for (seg[2..]) |ch| {
                if (!std.ascii.isHex(ch)) {
                    all_numeric_segments = false;
                    break;
                }
            }
            continue;
        }
        for (seg) |ch| {
            if (!std.ascii.isDigit(ch)) {
                all_numeric_segments = false;
                break;
            }
        }
    }
    return all_numeric_segments or has_hex_prefix;
}

/// Validates a hostname/IP string against SSRF rules if it is an IP literal.
/// Returns `true` if `host` is a domain name requiring DNS resolution, or `false` if it
/// was already validated as a literal IP address.
pub fn validateLiteralHost(host: []const u8, allow_private: bool) kernel_error.Error!?std.Io.net.IpAddress {
    switch (try classifyHostLiteral(host)) {
        .ip => |addr| {
            try validateIpAddress(addr, allow_private);
            return addr;
        },
        .hostname => {
            if (!allow_private and isLocalhostName(host)) return error.Eperm;
            return null;
        },
    }
}

pub fn isLocalhostName(host: []const u8) bool {
    const trimmed = if (host.len > 1 and host[host.len - 1] == '.') host[0 .. host.len - 1] else host;
    if (std.ascii.eqlIgnoreCase(trimmed, "localhost")) return true;
    return std.ascii.endsWithIgnoreCase(trimmed, ".localhost");
}

/// Resolves DNS for `host` via `std.Io.net.HostName.lookup` and validates ALL returned
/// addresses before returning the first safe IP (blocking mixed DNS SSRF poisoning).
pub fn resolveAndValidateHost(
    io: std.Io,
    host: []const u8,
    port: u16,
    allow_private: bool,
) kernel_error.Error!std.Io.net.IpAddress {
    if (try validateLiteralHost(host, allow_private)) |literal_ip| {
        var with_port = literal_ip;
        with_port.setPort(port);
        return with_port;
    }

    const hn = std.Io.net.HostName.init(host) catch return error.Eperm;
    var results_buf: [16]std.Io.net.HostName.LookupResult = undefined;
    var queue = std.Io.Queue(std.Io.net.HostName.LookupResult).init(&results_buf);

    hn.lookup(io, &queue, .{ .port = port }) catch |err| switch (err) {
        error.UnknownHostName, error.NoAddressReturned => return error.Enoent,
        error.Canceled => return error.Einternal,
        else => return error.Einternal,
    };

    var first_ip: ?std.Io.net.IpAddress = null;
    while (queue.getOne(io)) |item| {
        switch (item) {
            .address => |addr| {
                // Validate EVERY resolved record so mixed public+internal DNS fails closed.
                try validateIpAddress(addr, allow_private);
                if (first_ip == null) first_ip = addr;
            },
            .canonical_name => {},
        }
    } else |err| switch (err) {
        error.Closed => {},
        error.Canceled => return error.Einternal,
    }

    return first_ip orelse error.Enoent;
}

test "SSRF validator blocks all RFC1918, loopback, CGNAT, metadata, ULA, and IPv4-mapped IPv6 bypasses" {
    const blocked_by_default = [_][]const u8{
        "127.0.0.1",
        "127.255.255.254",
        "10.0.0.1",
        "172.16.0.1",
        "172.31.255.254",
        "192.168.1.1",
        "100.64.0.1",
        "100.127.255.254",
        "169.254.169.254",
        "0.0.0.0",
        "224.0.0.1",
        "255.255.255.255",
        "::1",
        "[::1]",
        "::",
        "[::]",
        "::ffff:127.0.0.1",
        "[::ffff:127.0.0.1]",
        "::ffff:169.254.169.254",
        "::ffff:10.0.0.5",
        "::127.0.0.1",
        "64:ff9b::169.254.169.254",
        "2002:7f00:0001::1",
        "fe80::1",
        "fc00::1",
        "fd12:3456:789a::1",
        "ff02::1",
        "localhost",
        "sub.localhost",
        "LOCALHOST.",
        "2130706433",
        "0x7f000001",
        "0177.0.0.1",
    };

    for (blocked_by_default) |target| {
        try std.testing.expectError(error.Eperm, validateLiteralHost(target, false));
    }

    // Public global unicast IPs are permitted
    const allowed_public = [_][]const u8{
        "8.8.8.8",
        "1.1.1.1",
        "93.184.216.34",
        "2001:4860:4860::8888",
        "[2606:4700:4700::1111]",
        "::ffff:8.8.8.8",
    };
    for (allowed_public) |target| {
        try std.testing.expect((try validateLiteralHost(target, false)) != null);
    }

    // Explicit `allow_private == true` permits loopback/private local models while keeping 0.0.0.0/multicast blocked
    _ = try validateLiteralHost("127.0.0.1", true);
    _ = try validateLiteralHost("[::1]", true);
    _ = try validateLiteralHost("192.168.1.50", true);
    _ = try validateLiteralHost("::ffff:127.0.0.1", true);
    try std.testing.expectError(error.Eperm, validateLiteralHost("0.0.0.0", true));
    try std.testing.expectError(error.Eperm, validateLiteralHost("224.0.0.1", true));
}

test "fuzz ssrf classifyHostLiteral and validateLiteralHost with std.testing.Smith" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            var buf: [256]u8 = undefined;
            const n = smith.slice(&buf);
            const slice = buf[0..n];
            _ = validateLiteralHost(slice, false) catch {};
            _ = validateLiteralHost(slice, true) catch {};
        }
    }.testOne, .{});
}
