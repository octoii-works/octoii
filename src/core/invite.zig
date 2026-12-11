//! Compact deterministic CBOR + Base64url `octoii://pair` and `octoii://join` URI codecs
//! with human-verifiable anti-phishing summaries (RFC-0005 §4).

const std = @import("std");
const cbor = @import("../cbor/cbor.zig");
const ids = @import("ids.zig");
const kernel_error = @import("error.zig");
const grant = @import("grant.zig");

pub const PAIR_URI_PREFIX = "octoii://pair?p=";
pub const JOIN_URI_PREFIX = "octoii://join?p=";
pub const INVITE_SCHEMA_VERSION: u8 = 1;
/// Upper bound on encoded invite URI length to prevent QR / deep-link DoS.
pub const MAX_INVITE_URI_BYTES: usize = 8 * 1024;

/// Formats a 32-byte `NodeId` as a short human-verifiable fingerprint (`XXXX-XXXX-XXXX-XXXX`).
pub fn formatNodeFingerprint(node_id: ids.NodeId) [19]u8 {
    const hex = std.fmt.bytesToHex(node_id.bytes[0..8].*, .upper);
    var out: [19]u8 = undefined;
    @memcpy(out[0..4], hex[0..4]);
    out[4] = '-';
    @memcpy(out[5..9], hex[4..8]);
    out[9] = '-';
    @memcpy(out[10..14], hex[8..12]);
    out[14] = '-';
    @memcpy(out[15..19], hex[12..16]);
    return out;
}

/// Device pairing invitation encoded into a compact QR-friendly `octoii://pair?p=<b64url(cbor)>` URI.
pub const PairInvite = struct {
    version: u8 = INVITE_SCHEMA_VERSION,
    node_id: ids.NodeId,
    node_name: []const u8,
    addrs: []const []const u8 = &.{},
    relay_url: ?[]const u8 = null,
    expires_ms: u64,
    nonce: [16]u8,

    pub fn init(
        gpa: std.mem.Allocator,
        node_id: ids.NodeId,
        node_name: []const u8,
        addrs: []const []const u8,
        relay_url: ?[]const u8,
        expires_ms: u64,
        nonce: [16]u8,
    ) (kernel_error.Error || std.mem.Allocator.Error)!PairInvite {
        const name_copy = try gpa.dupe(u8, node_name);
        errdefer gpa.free(name_copy);
        const addrs_copy = try dupeStrings(gpa, addrs);
        errdefer freeStrings(gpa, addrs_copy);
        const relay_copy: ?[]const u8 = if (relay_url) |r| try gpa.dupe(u8, r) else null;
        errdefer if (relay_copy) |r| gpa.free(r);

        const invite: PairInvite = .{
            .version = INVITE_SCHEMA_VERSION,
            .node_id = node_id,
            .node_name = name_copy,
            .addrs = addrs_copy,
            .relay_url = relay_copy,
            .expires_ms = expires_ms,
            .nonce = nonce,
        };
        try invite.validate();
        return invite;
    }

    pub fn deinit(self: *PairInvite, gpa: std.mem.Allocator) void {
        if (self.node_name.len > 0) gpa.free(self.node_name);
        freeStrings(gpa, self.addrs);
        if (self.relay_url) |r| gpa.free(r);
        self.* = undefined;
    }

    pub fn fingerprint(self: PairInvite) [19]u8 {
        return formatNodeFingerprint(self.node_id);
    }

    pub fn validate(self: PairInvite) kernel_error.Error!void {
        if (self.version != INVITE_SCHEMA_VERSION) return error.Eperm;
        if (std.mem.trim(u8, self.node_name, " \t\r\n").len == 0) return error.Eperm;
        if (!std.unicode.utf8ValidateSlice(self.node_name)) return error.Eperm;
        if (self.relay_url) |r| {
            if (!std.unicode.utf8ValidateSlice(r)) return error.Eperm;
        }
        for (self.addrs) |a| {
            if (!std.unicode.utf8ValidateSlice(a)) return error.Eperm;
        }
    }

    pub fn eql(a: PairInvite, b: PairInvite) bool {
        if (a.version != b.version or
            !a.node_id.eql(b.node_id) or
            !std.mem.eql(u8, a.node_name, b.node_name) or
            a.expires_ms != b.expires_ms or
            !std.mem.eql(u8, &a.nonce, &b.nonce))
        {
            return false;
        }
        if (a.relay_url == null and b.relay_url != null) return false;
        if (a.relay_url != null and b.relay_url == null) return false;
        if (a.relay_url != null and !std.mem.eql(u8, a.relay_url.?, b.relay_url.?)) return false;
        if (a.addrs.len != b.addrs.len) return false;
        for (a.addrs, b.addrs) |aa, ab| {
            if (!std.mem.eql(u8, aa, ab)) return false;
        }
        return true;
    }

    pub fn encodeUri(self: PairInvite, gpa: std.mem.Allocator) (kernel_error.Error || std.mem.Allocator.Error)![]u8 {
        try self.validate();

        var aw: std.Io.Writer.Allocating = .init(gpa);
        defer aw.deinit();
        var enc: cbor.Encoder = .init(&aw.writer);
        self.writeDeterministicCbor(&enc) catch |err| switch (err) {
            error.OutOfMemory, error.WriteFailed => return error.OutOfMemory,
            else => return error.Einternal,
        };

        return try encodePrefixedBase64UrlUri(gpa, PAIR_URI_PREFIX, aw.written());
    }

    pub fn decodeUri(gpa: std.mem.Allocator, uri: []const u8) (kernel_error.Error || std.mem.Allocator.Error)!PairInvite {
        const payload = try extractPayload(gpa, uri, PAIR_URI_PREFIX);
        defer gpa.free(payload);

        var dec = cbor.Decoder.init(payload, .{ .max_bytes = MAX_INVITE_URI_BYTES }) catch return error.Eperm;
        const map_len = dec.readMapLen() catch return error.Eperm;

        var seen: u8 = 0;
        var version: u8 = 0;
        var node_id: ids.NodeId = undefined;
        var node_name: []const u8 = "";
        errdefer if (node_name.len > 0) gpa.free(node_name);
        var addrs: []const []const u8 = &.{};
        errdefer freeStrings(gpa, addrs);
        var relay_url: ?[]const u8 = null;
        errdefer if (relay_url) |r| gpa.free(r);
        var expires_ms: u64 = 0;
        var nonce: [16]u8 = undefined;

        for (0..map_len) |_| {
            const key = dec.readText() catch return error.Eperm;
            if (std.mem.eql(u8, key, "version")) {
                if ((seen & (1 << 0)) != 0) return error.Eperm;
                seen |= 1 << 0;
                version = dec.readU8() catch return error.Eperm;
            } else if (std.mem.eql(u8, key, "node_id")) {
                if ((seen & (1 << 1)) != 0) return error.Eperm;
                seen |= 1 << 1;
                const b = dec.readBytes() catch return error.Eperm;
                node_id = ids.NodeId.fromSlice(b) catch return error.Eperm;
            } else if (std.mem.eql(u8, key, "node_name")) {
                if ((seen & (1 << 2)) != 0) return error.Eperm;
                seen |= 1 << 2;
                const s = dec.readText() catch return error.Eperm;
                node_name = try gpa.dupe(u8, s);
            } else if (std.mem.eql(u8, key, "addrs")) {
                if ((seen & (1 << 3)) != 0) return error.Eperm;
                seen |= 1 << 3;
                addrs = try decodeStrings(gpa, &dec);
            } else if (std.mem.eql(u8, key, "relay_url")) {
                if ((seen & (1 << 4)) != 0) return error.Eperm;
                seen |= 1 << 4;
                const opt_s = dec.readOptionalText() catch return error.Eperm;
                if (opt_s) |s| {
                    relay_url = try gpa.dupe(u8, s);
                }
            } else if (std.mem.eql(u8, key, "expires_ms")) {
                if ((seen & (1 << 5)) != 0) return error.Eperm;
                seen |= 1 << 5;
                expires_ms = dec.readUint() catch return error.Eperm;
            } else if (std.mem.eql(u8, key, "nonce")) {
                if ((seen & (1 << 6)) != 0) return error.Eperm;
                seen |= 1 << 6;
                const b = dec.readBytes() catch return error.Eperm;
                if (b.len != 16) return error.Eperm;
                nonce = b[0..16].*;
            } else {
                dec.skipValue(1) catch return error.Eperm;
            }
        }
        dec.expectEnd() catch return error.Eperm;

        const required: u8 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 5) | (1 << 6);
        if ((seen & required) != required) return error.Eperm;

        var invite: PairInvite = .{
            .version = version,
            .node_id = node_id,
            .node_name = node_name,
            .addrs = addrs,
            .relay_url = relay_url,
            .expires_ms = expires_ms,
            .nonce = nonce,
        };
        errdefer invite.deinit(gpa);
        try invite.validate();
        return invite;
    }

    fn writeDeterministicCbor(self: PairInvite, enc: *cbor.Encoder) cbor.EncodeError!void {
        comptime cbor.comptimeAssertCanonicalKeys(&.{
            "addrs",
            "nonce",
            "node_id",
            "version",
            "node_name",
            "relay_url",
            "expires_ms",
        });

        try enc.writeMapHeader(7);

        try enc.writeText("addrs");
        try enc.writeArrayHeader(self.addrs.len);
        for (self.addrs) |a| try enc.writeText(a);

        try enc.writeText("nonce");
        try enc.writeBytes(&self.nonce);

        try enc.writeText("node_id");
        try enc.writeBytes(&self.node_id.bytes);

        try enc.writeText("version");
        try enc.writeUint(self.version);

        try enc.writeText("node_name");
        try enc.writeText(self.node_name);

        try enc.writeText("relay_url");
        try enc.writeOptionalText(self.relay_url);

        try enc.writeText("expires_ms");
        try enc.writeUint(self.expires_ms);
    }
};

/// Anti-phishing confirmation summary displayed before accepting an external `octoii://join` link.
pub const InviteSummary = struct {
    node_id: ids.NodeId,
    node_fingerprint: [19]u8,
    node_name: []const u8,
    granted_caps: grant.Caps,
    is_wildcard_sessions: bool,
    session_count: usize,
    expires_ms: ?u64,
};

/// Delegated session/node join invitation carrying an Ed25519 `SignedGrant` chain
/// encoded into a compact `octoii://join?p=<b64url(cbor)>` URI.
pub const JoinInvite = struct {
    version: u8 = INVITE_SCHEMA_VERSION,
    node_id: ids.NodeId,
    node_name: []const u8,
    addrs: []const []const u8 = &.{},
    relay_url: ?[]const u8 = null,
    grant_chain: []const grant.SignedGrant,

    pub fn init(
        gpa: std.mem.Allocator,
        node_id: ids.NodeId,
        node_name: []const u8,
        addrs: []const []const u8,
        relay_url: ?[]const u8,
        grant_chain: []const grant.SignedGrant,
    ) (kernel_error.Error || std.mem.Allocator.Error)!JoinInvite {
        const name_copy = try gpa.dupe(u8, node_name);
        errdefer gpa.free(name_copy);
        const addrs_copy = try dupeStrings(gpa, addrs);
        errdefer freeStrings(gpa, addrs_copy);
        const relay_copy: ?[]const u8 = if (relay_url) |r| try gpa.dupe(u8, r) else null;
        errdefer if (relay_copy) |r| gpa.free(r);

        const chain_copy = try gpa.alloc(grant.SignedGrant, grant_chain.len);
        var initialized: usize = 0;
        errdefer {
            for (chain_copy[0..initialized]) |*g| g.deinit(gpa);
            gpa.free(chain_copy);
        }
        for (grant_chain, 0..) |g, i| {
            chain_copy[i] = try g.clone(gpa);
            initialized += 1;
        }

        var invite: JoinInvite = .{
            .version = INVITE_SCHEMA_VERSION,
            .node_id = node_id,
            .node_name = name_copy,
            .addrs = addrs_copy,
            .relay_url = relay_copy,
            .grant_chain = chain_copy,
        };
        errdefer invite.deinit(gpa);
        try invite.validate();
        return invite;
    }

    pub fn deinit(self: *JoinInvite, gpa: std.mem.Allocator) void {
        if (self.node_name.len > 0) gpa.free(self.node_name);
        freeStrings(gpa, self.addrs);
        if (self.relay_url) |r| gpa.free(r);
        if (self.grant_chain.len > 0) {
            for (@constCast(self.grant_chain)) |*g| g.deinit(gpa);
            gpa.free(self.grant_chain);
        }
        self.* = undefined;
    }

    pub fn validate(self: JoinInvite) kernel_error.Error!void {
        if (self.version != INVITE_SCHEMA_VERSION) return error.Eperm;
        if (std.mem.trim(u8, self.node_name, " \t\r\n").len == 0) return error.Eperm;
        if (!std.unicode.utf8ValidateSlice(self.node_name)) return error.Eperm;
        if (self.relay_url) |r| {
            if (!std.unicode.utf8ValidateSlice(r)) return error.Eperm;
        }
        for (self.addrs) |a| {
            if (!std.unicode.utf8ValidateSlice(a)) return error.Eperm;
        }
        if (self.grant_chain.len == 0) return error.Eperm;
    }

    pub fn eql(a: JoinInvite, b: JoinInvite) bool {
        if (a.version != b.version or
            !a.node_id.eql(b.node_id) or
            !std.mem.eql(u8, a.node_name, b.node_name))
        {
            return false;
        }
        if (a.relay_url == null and b.relay_url != null) return false;
        if (a.relay_url != null and b.relay_url == null) return false;
        if (a.relay_url != null and !std.mem.eql(u8, a.relay_url.?, b.relay_url.?)) return false;
        if (a.addrs.len != b.addrs.len) return false;
        for (a.addrs, b.addrs) |aa, ab| {
            if (!std.mem.eql(u8, aa, ab)) return false;
        }
        if (a.grant_chain.len != b.grant_chain.len) return false;
        for (a.grant_chain, b.grant_chain) |ga, gb| {
            if (!ga.eql(gb)) return false;
        }
        return true;
    }

    pub fn summary(self: JoinInvite) kernel_error.Error!InviteSummary {
        if (self.grant_chain.len == 0) return error.Eperm;
        const leaf = &self.grant_chain[self.grant_chain.len - 1];
        const is_wildcard = leaf.claims.scope.sessions == null;
        const session_count = if (leaf.claims.scope.sessions) |s| s.len else 0;
        return .{
            .node_id = self.node_id,
            .node_fingerprint = formatNodeFingerprint(self.node_id),
            .node_name = self.node_name,
            .granted_caps = leaf.claims.caps,
            .is_wildcard_sessions = is_wildcard,
            .session_count = session_count,
            .expires_ms = leaf.claims.expires_ms,
        };
    }

    pub fn encodeUri(self: JoinInvite, gpa: std.mem.Allocator) (kernel_error.Error || std.mem.Allocator.Error)![]u8 {
        try self.validate();

        var aw: std.Io.Writer.Allocating = .init(gpa);
        defer aw.deinit();
        var enc: cbor.Encoder = .init(&aw.writer);
        self.writeDeterministicCbor(gpa, &enc) catch |err| switch (err) {
            error.OutOfMemory, error.WriteFailed => return error.OutOfMemory,
            else => return error.Einternal,
        };

        return try encodePrefixedBase64UrlUri(gpa, JOIN_URI_PREFIX, aw.written());
    }

    pub fn decodeUri(gpa: std.mem.Allocator, uri: []const u8) (kernel_error.Error || std.mem.Allocator.Error)!JoinInvite {
        const payload = try extractPayload(gpa, uri, JOIN_URI_PREFIX);
        defer gpa.free(payload);

        var dec = cbor.Decoder.init(payload, .{ .max_bytes = MAX_INVITE_URI_BYTES }) catch return error.Eperm;
        const map_len = dec.readMapLen() catch return error.Eperm;

        var seen: u8 = 0;
        var version: u8 = 0;
        var node_id: ids.NodeId = undefined;
        var node_name: []const u8 = "";
        errdefer if (node_name.len > 0) gpa.free(node_name);
        var addrs: []const []const u8 = &.{};
        errdefer freeStrings(gpa, addrs);
        var relay_url: ?[]const u8 = null;
        errdefer if (relay_url) |r| gpa.free(r);
        var chain: std.ArrayList(grant.SignedGrant) = .empty;
        defer {
            for (chain.items) |*g| g.deinit(gpa);
            chain.deinit(gpa);
        }

        for (0..map_len) |_| {
            const key = dec.readText() catch return error.Eperm;
            if (std.mem.eql(u8, key, "version")) {
                if ((seen & (1 << 0)) != 0) return error.Eperm;
                seen |= 1 << 0;
                version = dec.readU8() catch return error.Eperm;
            } else if (std.mem.eql(u8, key, "node_id")) {
                if ((seen & (1 << 1)) != 0) return error.Eperm;
                seen |= 1 << 1;
                const b = dec.readBytes() catch return error.Eperm;
                node_id = ids.NodeId.fromSlice(b) catch return error.Eperm;
            } else if (std.mem.eql(u8, key, "node_name")) {
                if ((seen & (1 << 2)) != 0) return error.Eperm;
                seen |= 1 << 2;
                const s = dec.readText() catch return error.Eperm;
                node_name = try gpa.dupe(u8, s);
            } else if (std.mem.eql(u8, key, "addrs")) {
                if ((seen & (1 << 3)) != 0) return error.Eperm;
                seen |= 1 << 3;
                addrs = try decodeStrings(gpa, &dec);
            } else if (std.mem.eql(u8, key, "relay_url")) {
                if ((seen & (1 << 4)) != 0) return error.Eperm;
                seen |= 1 << 4;
                const opt_s = dec.readOptionalText() catch return error.Eperm;
                if (opt_s) |s| {
                    relay_url = try gpa.dupe(u8, s);
                }
            } else if (std.mem.eql(u8, key, "grant_chain")) {
                if ((seen & (1 << 5)) != 0) return error.Eperm;
                seen |= 1 << 5;
                const arr_len = dec.readArrayLen() catch return error.Eperm;
                for (0..arr_len) |_| {
                    var g = try grant.SignedGrant.decodeCbor(gpa, &dec);
                    errdefer g.deinit(gpa);
                    try chain.append(gpa, g);
                }
            } else {
                dec.skipValue(1) catch return error.Eperm;
            }
        }
        dec.expectEnd() catch return error.Eperm;

        const required: u8 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 5);
        if ((seen & required) != required) return error.Eperm;

        const owned_chain = try chain.toOwnedSlice(gpa);
        errdefer {
            for (owned_chain) |*g| g.deinit(gpa);
            gpa.free(owned_chain);
        }

        var invite: JoinInvite = .{
            .version = version,
            .node_id = node_id,
            .node_name = node_name,
            .addrs = addrs,
            .relay_url = relay_url,
            .grant_chain = owned_chain,
        };
        errdefer invite.deinit(gpa);
        try invite.validate();
        return invite;
    }

    fn writeDeterministicCbor(
        self: JoinInvite,
        gpa: std.mem.Allocator,
        enc: *cbor.Encoder,
    ) cbor.EncodeError!void {
        comptime cbor.comptimeAssertCanonicalKeys(&.{
            "addrs",
            "node_id",
            "version",
            "node_name",
            "relay_url",
            "grant_chain",
        });

        try enc.writeMapHeader(6);

        try enc.writeText("addrs");
        try enc.writeArrayHeader(self.addrs.len);
        for (self.addrs) |a| try enc.writeText(a);

        try enc.writeText("node_id");
        try enc.writeBytes(&self.node_id.bytes);

        try enc.writeText("version");
        try enc.writeUint(self.version);

        try enc.writeText("node_name");
        try enc.writeText(self.node_name);

        try enc.writeText("relay_url");
        try enc.writeOptionalText(self.relay_url);

        try enc.writeText("grant_chain");
        try enc.writeArrayHeader(self.grant_chain.len);
        for (self.grant_chain) |g| {
            try g.writeDeterministicCbor(gpa, enc);
        }
    }
};

fn encodePrefixedBase64UrlUri(
    gpa: std.mem.Allocator,
    prefix: []const u8,
    cbor_bytes: []const u8,
) (kernel_error.Error || std.mem.Allocator.Error)![]u8 {
    const b64_len = std.base64.url_safe_no_pad.Encoder.calcSize(cbor_bytes.len);
    const total_len = prefix.len + b64_len;
    if (total_len > MAX_INVITE_URI_BYTES) return error.Enospc;

    const out = try gpa.alloc(u8, total_len);
    errdefer gpa.free(out);
    @memcpy(out[0..prefix.len], prefix);
    _ = std.base64.url_safe_no_pad.Encoder.encode(out[prefix.len..], cbor_bytes);
    return out;
}

fn extractPayload(
    gpa: std.mem.Allocator,
    uri: []const u8,
    prefix: []const u8,
) (kernel_error.Error || std.mem.Allocator.Error)![]u8 {
    if (uri.len > MAX_INVITE_URI_BYTES) return error.Eperm;
    if (!std.mem.startsWith(u8, uri, prefix)) return error.Eperm;
    const encoded = uri[prefix.len..];
    if (encoded.len == 0) return error.Eperm;

    const decoded_len = std.base64.url_safe_no_pad.Decoder.calcSizeForSlice(encoded) catch return error.Eperm;
    const out = try gpa.alloc(u8, decoded_len);
    errdefer gpa.free(out);
    std.base64.url_safe_no_pad.Decoder.decode(out, encoded) catch return error.Eperm;
    return out;
}

fn decodeStrings(
    gpa: std.mem.Allocator,
    dec: *cbor.Decoder,
) (kernel_error.Error || std.mem.Allocator.Error)![]const []const u8 {
    const len = dec.readArrayLen() catch return error.Eperm;
    if (len == 0) return &.{};
    const out = try gpa.alloc([]const u8, len);
    var initialized: usize = 0;
    errdefer {
        for (out[0..initialized]) |s| gpa.free(s);
        gpa.free(out);
    }
    for (out) |*slot| {
        const s = dec.readText() catch return error.Eperm;
        slot.* = try gpa.dupe(u8, s);
        initialized += 1;
    }
    return out;
}

fn dupeStrings(gpa: std.mem.Allocator, slice: []const []const u8) std.mem.Allocator.Error![]const []const u8 {
    if (slice.len == 0) return &.{};
    const out = try gpa.alloc([]const u8, slice.len);
    var initialized: usize = 0;
    errdefer {
        for (out[0..initialized]) |s| gpa.free(s);
        gpa.free(out);
    }
    for (slice, 0..) |s, i| {
        out[i] = try gpa.dupe(u8, s);
        initialized += 1;
    }
    return out;
}

fn freeStrings(gpa: std.mem.Allocator, slice: []const []const u8) void {
    if (slice.len == 0) return;
    for (slice) |s| gpa.free(s);
    gpa.free(slice);
}

// -----------------------------------------------------------------------------
// Unit & Fuzz Tests
// -----------------------------------------------------------------------------

test "PairInvite and JoinInvite roundtrip via golden URIs and validate summaries" {
    const gpa = std.testing.allocator;

    const host_kp = try std.crypto.sign.Ed25519.KeyPair.generateDeterministic(@splat(0x42));
    const node_id = ids.NodeId.fromPublicKey(host_kp.public_key);
    const peer_actor = grant.ActorId.fromBytes(@splat(0x99));

    var pair = try PairInvite.init(
        gpa,
        node_id,
        "macbook-pro",
        &.{"192.168.1.10:4433"},
        "https://relay.octoii.dev",
        999_000,
        @splat(0xaa),
    );
    defer pair.deinit(gpa);

    try std.testing.expectEqualStrings("2152-F8D1-9B79-1D24", &pair.fingerprint());

    const pair_uri = try pair.encodeUri(gpa);
    defer gpa.free(pair_uri);
    try std.testing.expectEqualStrings(
        "octoii://pair?p=p2VhZGRyc4FxMTkyLjE2OC4xLjEwOjQ0MzNlbm9uY2VQqqqqqqqqqqqqqqqqqqqqqmdub2RlX2lkWCAhUvjRm3kdJEUyQuFfLqtst8_6e2pe0wCXlg4GmIHbEmd2ZXJzaW9uAWlub2RlX25hbWVrbWFjYm9vay1wcm9pcmVsYXlfdXJseBhodHRwczovL3JlbGF5Lm9jdG9paS5kZXZqZXhwaXJlc19tcxoADz5Y",
        pair_uri,
    );

    var decoded_pair = try PairInvite.decodeUri(gpa, pair_uri);
    defer decoded_pair.deinit(gpa);
    try std.testing.expect(pair.eql(decoded_pair));

    const claims: grant.GrantClaims = .{
        .id = grant.GrantId.fromBytes(@splat(0x11)),
        .parent_grant_id = null,
        .issuer = grant.ActorId.fromNodeId(node_id),
        .subject = peer_actor,
        .caps = grant.Caps.READ.unionWith(grant.Caps.SEND),
        .scope = .{
            .sessions = &.{ids.SessionId.fromBytes(@splat(0x22))},
            .allowed_nodes = &.{node_id},
            .max_access = .ask,
            .net_scope = .proxy_only,
        },
        .budget = .{},
        .issued_ms = 10_000,
        .expires_ms = 86_400_000,
    };
    var signed = try grant.SignedGrant.sign(gpa, claims, host_kp);
    defer signed.deinit(gpa);

    var join = try JoinInvite.init(
        gpa,
        node_id,
        "macbook-pro",
        &.{"192.168.1.10:4433"},
        null,
        &.{signed},
    );
    defer join.deinit(gpa);

    const join_uri = try join.encodeUri(gpa);
    defer gpa.free(join_uri);
    try std.testing.expectEqualStrings(
        "octoii://join?p=pmVhZGRyc4FxMTkyLjE2OC4xLjEwOjQ0MzNnbm9kZV9pZFggIVL40Zt5HSRFMkLhXy6rbLfP-ntqXtMAl5YOBpiB2xJndmVyc2lvbgFpbm9kZV9uYW1la21hY2Jvb2stcHJvaXJlbGF5X3VybPZrZ3JhbnRfY2hhaW6BomZjbGFpbXOpYmlkUBERERERERERERERERERERFkY2FwcwNlc2NvcGWmaGZzX3Njb3Bl9mhzZXNzaW9uc4FQIiIiIiIiIiIiIiIiIiIiImluZXRfc2NvcGVqcHJveHlfb25seWptYXhfYWNjZXNzY2Fza21hbGxvd2VkX25vZGVzgVggIVL40Zt5HSRFMkLhXy6rbLfP-ntqXtMAl5YOBpiB2xJvYWxsb3dlZF9zZWNyZXRzgGZidWRnZXSkaW1heF9kZXB0aANtaWRsZV90dGxfc2Vjc_ZwbWF4X3RvdGFsX3NwYXducxhAd21heF9jb25jdXJyZW50X2NoaWxkcmVuCGZpc3N1ZXJYICFS-NGbeR0kRTJC4V8uq2y3z_p7al7TAJeWDgaYgdsSZ3N1YmplY3RYIJmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZmZaWlzc3VlZF9tcxknEGpleHBpcmVzX21zGgUmXABvcGFyZW50X2dyYW50X2lk9mlzaWduYXR1cmVYQBzLMsWku-GJkM4ICVvThjgsuJU-7rlO5kOS9bcDvE4OczqtFTywZkI56NnTFW05nyMmGT-GoiXwA--F1WtRMQI",
        join_uri,
    );

    var decoded_join = try JoinInvite.decodeUri(gpa, join_uri);
    defer decoded_join.deinit(gpa);
    try std.testing.expect(join.eql(decoded_join));
    try decoded_join.grant_chain[0].verifySignature(gpa);

    const summary = try decoded_join.summary();
    try std.testing.expect(summary.node_id.eql(node_id));
    try std.testing.expectEqualStrings(&pair.fingerprint(), &summary.node_fingerprint);
    try std.testing.expect(summary.granted_caps.eql(grant.Caps.READ.unionWith(grant.Caps.SEND)));
    try std.testing.expect(!summary.is_wildcard_sessions);
    try std.testing.expectEqual(@as(usize, 1), summary.session_count);
    try std.testing.expectEqual(@as(?u64, 86_400_000), summary.expires_ms);

    // Reject wrong scheme and mismatched invite kind
    try std.testing.expectError(error.Eperm, PairInvite.decodeUri(gpa, join_uri));
    try std.testing.expectError(error.Eperm, JoinInvite.decodeUri(gpa, pair_uri));
    try std.testing.expectError(error.Eperm, JoinInvite.decodeUri(gpa, "https://evil.example/join?p=abc"));
}

test "fuzz invite URI decoders with std.testing.Smith" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var raw: [1024]u8 = undefined;
            const n = smith.slice(&raw);
            const slice = raw[0..n];

            // Test both raw bytes and prefixed base64url payloads
            if (PairInvite.decodeUri(gpa, slice)) |p| {
                var owned = p;
                owned.deinit(gpa);
            } else |_| {}

            if (JoinInvite.decodeUri(gpa, slice)) |j| {
                var owned = j;
                owned.deinit(gpa);
            } else |_| {}

            const pair_uri = try encodePrefixedBase64UrlUri(gpa, PAIR_URI_PREFIX, slice);
            defer gpa.free(pair_uri);
            if (PairInvite.decodeUri(gpa, pair_uri)) |p| {
                var owned = p;
                owned.deinit(gpa);
            } else |_| {}

            const join_uri = try encodePrefixedBase64UrlUri(gpa, JOIN_URI_PREFIX, slice);
            defer gpa.free(join_uri);
            if (JoinInvite.decodeUri(gpa, join_uri)) |j| {
                var owned = j;
                owned.deinit(gpa);
            } else |_| {}
        }
    }.testOne, .{});
}
