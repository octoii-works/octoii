//! RFC-0002 §2.1: Unified Object-Capability `Caps`, `NetScope`, Ed25519 chained
//! `SignedGrant` with RFC 8949 §4.2 deterministic CBOR signing, monotonic attenuation,
//! and O(1) instant revocation.

const std = @import("std");
const cbor = @import("../cbor/cbor.zig");
const ids = @import("ids.zig");
const kernel_error = @import("error.zig");
const AccessMode = @import("access.zig").AccessMode;
const fs_scope_mod = @import("fs_scope.zig");

pub const GRANT_SIGNATURE_DOMAIN = "octoii-grant-cbor-v1\x00";
/// Hard upper bound on delegation chain length to prevent signature verification DoS.
pub const MAX_GRANT_CHAIN_LEN: usize = 16;

pub const ActorId = ids.ActorId;
pub const GrantId = ids.GrantId;

/// 8-bit orthogonal capability bitmap per RFC-0002 §2.1 (`packed struct(u8)`).
pub const Caps = packed struct(u8) {
    read: bool = false,
    send: bool = false,
    spawn: bool = false,
    cross_session: bool = false,
    remote: bool = false,
    vault: bool = false,
    approve: bool = false,
    admin: bool = false,

    pub const NONE: Caps = fromU8(0);
    pub const READ: Caps = .{ .read = true };
    pub const SEND: Caps = .{ .send = true };
    pub const SPAWN: Caps = .{ .spawn = true };
    pub const CROSS_SESSION: Caps = .{ .cross_session = true };
    pub const REMOTE: Caps = .{ .remote = true };
    pub const VAULT: Caps = .{ .vault = true };
    pub const APPROVE: Caps = .{ .approve = true };
    pub const ADMIN: Caps = .{ .admin = true };

    pub const ALL: Caps = fromU8(0xff);
    pub const OWNER_FULL: Caps = ALL;
    pub const COLLABORATOR_RO: Caps = READ;
    pub const COLLABORATOR_RW: Caps = .{ .read = true, .send = true };
    pub const CHANNEL_BRIDGE: Caps = .{ .read = true, .send = true };

    pub fn toU8(self: Caps) u8 {
        return @bitCast(self);
    }

    pub fn fromU8(bits: u8) Caps {
        return @bitCast(bits);
    }

    pub fn eql(self: Caps, other: Caps) bool {
        return self.toU8() == other.toU8();
    }

    pub fn contains(self: Caps, required: Caps) bool {
        return (self.toU8() & required.toU8()) == required.toU8();
    }

    pub fn isSubsetOf(self: Caps, superset: Caps) bool {
        return (self.toU8() & ~superset.toU8()) == 0;
    }

    pub fn unionWith(self: Caps, other: Caps) Caps {
        return fromU8(self.toU8() | other.toU8());
    }

    pub fn intersection(self: Caps, other: Caps) Caps {
        return fromU8(self.toU8() & other.toU8());
    }

    pub fn difference(self: Caps, other: Caps) Caps {
        return fromU8(self.toU8() & ~other.toU8());
    }

    pub fn format(self: Caps, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.print("0x{x:0>2}", .{self.toU8()});
    }
};

/// Monotonic network access ladder (`none < proxy_only < full`) per RFC-0002 §2.1.
pub const NetScope = enum(u8) {
    none = 0,
    proxy_only = 1,
    full = 2,

    pub const default: NetScope = .full;

    pub fn asStr(self: NetScope) []const u8 {
        return switch (self) {
            .none => "none",
            .proxy_only => "proxy_only",
            .full => "full",
        };
    }

    pub fn fromStr(s: []const u8) ?NetScope {
        if (std.mem.eql(u8, s, "none")) return .none;
        if (std.mem.eql(u8, s, "proxy_only")) return .proxy_only;
        if (std.mem.eql(u8, s, "full")) return .full;
        return null;
    }

    pub fn isAtMost(self: NetScope, ceiling: NetScope) bool {
        return @backingInt(self) <= @backingInt(ceiling);
    }

    pub fn min(a: NetScope, b: NetScope) NetScope {
        return if (@backingInt(a) <= @backingInt(b)) a else b;
    }

    pub fn format(self: NetScope, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.writeAll(self.asStr());
    }
};

/// Physical scope constraints attached to a `GrantClaims`.
pub const GrantScope = struct {
    /// `null` means all sessions owned by issuer; non-null restricts to exact sessions.
    sessions: ?[]const ids.SessionId = null,
    /// Optional directory scope ceiling.
    fs_scope: ?fs_scope_mod.FsScope = null,
    /// Monotonic network egress ceiling (`none < proxy_only < full`).
    net_scope: NetScope = .full,
    /// Monotonic access-mode ceiling (`read_only < ask < auto < full`).
    max_access: AccessMode = .full,
    /// Secret references permitted to be consumed via `vault.proxy` / `proc.spawn`.
    allowed_secrets: []const []const u8 = &.{},
    /// `null` means any authorized node; non-null restricts to specific `NodeId`s.
    allowed_nodes: ?[]const ids.NodeId = null,

    pub fn clone(self: GrantScope, gpa: std.mem.Allocator) std.mem.Allocator.Error!GrantScope {
        const sess_copy: ?[]const ids.SessionId = if (self.sessions) |s|
            try gpa.dupe(ids.SessionId, s)
        else
            null;
        errdefer if (sess_copy) |s| gpa.free(s);

        var fs_copy: ?fs_scope_mod.FsScope = if (self.fs_scope) |fs|
            try fs.clone(gpa)
        else
            null;
        errdefer if (fs_copy) |*fs| fs.deinit(gpa);

        const secrets_copy = try dupeStrings(gpa, self.allowed_secrets);
        errdefer freeStrings(gpa, secrets_copy);

        const nodes_copy: ?[]const ids.NodeId = if (self.allowed_nodes) |n|
            try gpa.dupe(ids.NodeId, n)
        else
            null;

        return .{
            .sessions = sess_copy,
            .fs_scope = fs_copy,
            .net_scope = self.net_scope,
            .max_access = self.max_access,
            .allowed_secrets = secrets_copy,
            .allowed_nodes = nodes_copy,
        };
    }

    pub fn deinit(self: *GrantScope, gpa: std.mem.Allocator) void {
        if (self.sessions) |s| {
            if (s.len > 0) gpa.free(s);
        }
        if (self.fs_scope) |*fs| fs.deinit(gpa);
        freeStrings(gpa, self.allowed_secrets);
        if (self.allowed_nodes) |n| {
            if (n.len > 0) gpa.free(n);
        }
        self.* = .{};
    }

    pub fn eql(a: GrantScope, b: GrantScope) bool {
        if (a.net_scope != b.net_scope or a.max_access != b.max_access) return false;
        if (!optIdSliceEql(ids.SessionId, a.sessions, b.sessions)) return false;
        if (!optIdSliceEql(ids.NodeId, a.allowed_nodes, b.allowed_nodes)) return false;
        if (a.fs_scope == null and b.fs_scope != null) return false;
        if (a.fs_scope != null and b.fs_scope == null) return false;
        if (a.fs_scope != null and !a.fs_scope.?.eql(b.fs_scope.?)) return false;
        if (a.allowed_secrets.len != b.allowed_secrets.len) return false;
        for (a.allowed_secrets, b.allowed_secrets) |sa, sb| {
            if (!std.mem.eql(u8, sa, sb)) return false;
        }
        return true;
    }
};

/// Monotonic resource budget carried by a `GrantClaims`.
pub const GrantBudget = struct {
    max_depth: u8 = 3,
    max_concurrent_children: u16 = 8,
    max_total_spawns: u32 = 64,
    idle_ttl_secs: ?u64 = null,

    pub fn eql(a: GrantBudget, b: GrantBudget) bool {
        return a.max_depth == b.max_depth and
            a.max_concurrent_children == b.max_concurrent_children and
            a.max_total_spawns == b.max_total_spawns and
            a.idle_ttl_secs == b.idle_ttl_secs;
    }
};

/// Unsigned grant claims signed with Ed25519 under domain `octoii-grant-cbor-v1\x00`.
pub const GrantClaims = struct {
    id: GrantId,
    parent_grant_id: ?GrantId = null,
    issuer: ActorId,
    subject: ActorId,
    caps: Caps,
    scope: GrantScope = .{},
    budget: GrantBudget = .{},
    issued_ms: u64,
    /// Optional expiration timestamp in Unix milliseconds (`null` = non-expiring until revoked).
    expires_ms: ?u64 = null,

    pub fn clone(self: GrantClaims, gpa: std.mem.Allocator) std.mem.Allocator.Error!GrantClaims {
        return .{
            .id = self.id,
            .parent_grant_id = self.parent_grant_id,
            .issuer = self.issuer,
            .subject = self.subject,
            .caps = self.caps,
            .scope = try self.scope.clone(gpa),
            .budget = self.budget,
            .issued_ms = self.issued_ms,
            .expires_ms = self.expires_ms,
        };
    }

    pub fn deinit(self: *GrantClaims, gpa: std.mem.Allocator) void {
        self.scope.deinit(gpa);
        self.* = undefined;
    }

    pub fn eql(a: GrantClaims, b: GrantClaims) bool {
        if (!a.id.eql(b.id)) return false;
        if (a.parent_grant_id == null and b.parent_grant_id != null) return false;
        if (a.parent_grant_id != null and b.parent_grant_id == null) return false;
        if (a.parent_grant_id != null and !a.parent_grant_id.?.eql(b.parent_grant_id.?)) return false;
        return a.issuer.eql(b.issuer) and
            a.subject.eql(b.subject) and
            a.caps.eql(b.caps) and
            a.scope.eql(b.scope) and
            a.budget.eql(b.budget) and
            a.issued_ms == b.issued_ms and
            a.expires_ms == b.expires_ms;
    }

    /// Encodes `self` into RFC 8949 §4.2 deterministic CBOR bytes.
    pub fn writeDeterministicCbor(
        self: GrantClaims,
        gpa: std.mem.Allocator,
        enc: *cbor.Encoder,
    ) cbor.EncodeError!void {
        comptime cbor.comptimeAssertCanonicalKeys(&.{
            "id",
            "caps",
            "scope",
            "budget",
            "issuer",
            "subject",
            "issued_ms",
            "expires_ms",
            "parent_grant_id",
        });

        try enc.writeMapHeader(9);

        try enc.writeText("id");
        try enc.writeBytes(&self.id.bytes);

        try enc.writeText("caps");
        try enc.writeUint(self.caps.toU8());

        try enc.writeText("scope");
        try writeGrantScopeCbor(self.scope, gpa, enc);

        try enc.writeText("budget");
        try writeGrantBudgetCbor(self.budget, enc);

        try enc.writeText("issuer");
        try enc.writeBytes(&self.issuer.bytes);

        try enc.writeText("subject");
        try enc.writeBytes(&self.subject.bytes);

        try enc.writeText("issued_ms");
        try enc.writeUint(self.issued_ms);

        try enc.writeText("expires_ms");
        try enc.writeOptionalUint(self.expires_ms);

        try enc.writeText("parent_grant_id");
        if (self.parent_grant_id) |pid| {
            try enc.writeBytes(&pid.bytes);
        } else {
            try enc.writeNull();
        }
    }

    /// Returns domain-separated RFC 8949 §4.2 deterministic CBOR bytes for Ed25519 signing.
    pub fn canonicalSigningBytes(
        self: GrantClaims,
        gpa: std.mem.Allocator,
    ) (kernel_error.Error || std.mem.Allocator.Error)![]u8 {
        var aw: std.Io.Writer.Allocating = .init(gpa);
        errdefer aw.deinit();

        aw.writer.writeAll(GRANT_SIGNATURE_DOMAIN) catch return error.OutOfMemory;
        var enc: cbor.Encoder = .init(&aw.writer);
        self.writeDeterministicCbor(gpa, &enc) catch |err| switch (err) {
            error.OutOfMemory, error.WriteFailed => return error.OutOfMemory,
            else => return error.Einternal,
        };
        return try aw.toOwnedSlice();
    }

    /// Validates that `self` (child) is monotonically narrower than or equal to `parent`.
    pub fn checkAttenuationOf(
        self: GrantClaims,
        gpa: std.mem.Allocator,
        parent: GrantClaims,
    ) (kernel_error.Error || std.mem.Allocator.Error)!void {
        if (!self.issuer.eql(parent.subject)) return error.Eperm;
        if (self.parent_grant_id == null or !self.parent_grant_id.?.eql(parent.id)) {
            return error.Eperm;
        }
        // ADMIN is strictly root-owner-only and cannot be escalated or delegated down.
        if (!self.caps.isSubsetOf(parent.caps.difference(Caps.ADMIN))) {
            return error.Eperm;
        }
        if (!self.scope.net_scope.isAtMost(parent.scope.net_scope)) return error.Eperm;
        if (!self.scope.max_access.isAtMost(parent.scope.max_access)) return error.Eperm;

        // Session scope monotonicity
        if (parent.scope.sessions) |p_sessions| {
            const c_sessions = self.scope.sessions orelse return error.Eperm;
            for (c_sessions) |cs| {
                if (!containsId(ids.SessionId, p_sessions, cs)) return error.Eperm;
            }
        }

        // Node scope monotonicity
        if (parent.scope.allowed_nodes) |p_nodes| {
            const c_nodes = self.scope.allowed_nodes orelse return error.Eperm;
            for (c_nodes) |cn| {
                if (!containsId(ids.NodeId, p_nodes, cn)) return error.Eperm;
            }
        }

        // Secret whitelist monotonicity (unless parent holds ADMIN)
        if (!parent.caps.admin) {
            for (self.scope.allowed_secrets) |c_sec| {
                if (!containsString(parent.scope.allowed_secrets, c_sec)) return error.Eperm;
            }
        }

        // FsScope monotonicity
        if (parent.scope.fs_scope) |p_fs| {
            const c_fs = self.scope.fs_scope orelse return error.Eperm;
            var attenuated = try p_fs.attenuate(gpa, c_fs, self.scope.max_access);
            attenuated.deinit(gpa);
        }

        // Budget monotonicity
        if (self.budget.max_depth > parent.budget.max_depth or
            self.budget.max_concurrent_children > parent.budget.max_concurrent_children or
            self.budget.max_total_spawns > parent.budget.max_total_spawns)
        {
            return error.Eperm;
        }
        if (parent.budget.idle_ttl_secs) |p_ttl| {
            const c_ttl = self.budget.idle_ttl_secs orelse return error.Eperm;
            if (c_ttl > p_ttl) return error.Eperm;
        }

        // Expiry monotonicity
        if (parent.expires_ms) |p_exp| {
            const c_exp = self.expires_ms orelse return error.Eperm;
            if (c_exp > p_exp) return error.Eperm;
        }
    }
};

/// Signed capability grant verifiable against its issuer's Ed25519 key.
pub const SignedGrant = struct {
    claims: GrantClaims,
    signature: [64]u8,

    pub fn sign(
        gpa: std.mem.Allocator,
        claims: GrantClaims,
        key_pair: std.crypto.sign.Ed25519.KeyPair,
    ) (kernel_error.Error || std.mem.Allocator.Error)!SignedGrant {
        if (!claims.issuer.matchesPublicKey(key_pair.public_key)) {
            return error.Eperm;
        }
        const msg = try claims.canonicalSigningBytes(gpa);
        defer gpa.free(msg);
        const sig = key_pair.sign(msg, null) catch return error.Eperm;
        return .{
            .claims = try claims.clone(gpa),
            .signature = sig.toBytes(),
        };
    }

    pub fn clone(self: SignedGrant, gpa: std.mem.Allocator) std.mem.Allocator.Error!SignedGrant {
        return .{
            .claims = try self.claims.clone(gpa),
            .signature = self.signature,
        };
    }

    pub fn deinit(self: *SignedGrant, gpa: std.mem.Allocator) void {
        self.claims.deinit(gpa);
        self.* = undefined;
    }

    pub fn eql(a: SignedGrant, b: SignedGrant) bool {
        return a.claims.eql(b.claims) and std.mem.eql(u8, &a.signature, &b.signature);
    }

    pub fn verifySignature(
        self: SignedGrant,
        gpa: std.mem.Allocator,
    ) (kernel_error.Error || std.mem.Allocator.Error)!void {
        const pk = self.claims.issuer.publicKey() catch return error.Eperm;
        const sig = std.crypto.sign.Ed25519.Signature.fromBytes(self.signature);
        const msg = try self.claims.canonicalSigningBytes(gpa);
        defer gpa.free(msg);
        sig.verify(msg, pk) catch return error.Eperm;
    }

    pub fn writeDeterministicCbor(
        self: SignedGrant,
        gpa: std.mem.Allocator,
        enc: *cbor.Encoder,
    ) cbor.EncodeError!void {
        comptime cbor.comptimeAssertCanonicalKeys(&.{
            "claims",
            "signature",
        });

        try enc.writeMapHeader(2);

        try enc.writeText("claims");
        try self.claims.writeDeterministicCbor(gpa, enc);

        try enc.writeText("signature");
        try enc.writeBytes(&self.signature);
    }

    pub fn decodeCbor(
        gpa: std.mem.Allocator,
        dec: *cbor.Decoder,
    ) (kernel_error.Error || std.mem.Allocator.Error)!SignedGrant {
        const map_len = dec.readMapLen() catch return error.Eperm;
        var claims: ?GrantClaims = null;
        errdefer if (claims) |*c| c.deinit(gpa);
        var signature: ?[64]u8 = null;

        for (0..map_len) |_| {
            const key = dec.readText() catch return error.Eperm;
            if (std.mem.eql(u8, key, "claims")) {
                if (claims != null) return error.Eperm;
                claims = try decodeGrantClaimsCbor(gpa, dec);
            } else if (std.mem.eql(u8, key, "signature")) {
                if (signature != null) return error.Eperm;
                const sig_slice = dec.readBytes() catch return error.Eperm;
                if (sig_slice.len != 64) return error.Eperm;
                signature = sig_slice[0..64].*;
            } else {
                dec.skipValue(1) catch return error.Eperm;
            }
        }

        return .{
            .claims = claims orelse return error.Eperm,
            .signature = signature orelse return error.Eperm,
        };
    }
};

/// In-memory O(1) revocation table for instant grant/actor revocation.
pub const RevocationTable = struct {
    revoked_grants: std.AutoHashMapUnmanaged(GrantId, void) = .empty,
    revoked_actors: std.AutoHashMapUnmanaged(ActorId, void) = .empty,

    pub const empty: RevocationTable = .{};

    pub fn deinit(self: *RevocationTable, gpa: std.mem.Allocator) void {
        self.revoked_grants.deinit(gpa);
        self.revoked_actors.deinit(gpa);
        self.* = .empty;
    }

    pub fn revokeGrant(self: *RevocationTable, gpa: std.mem.Allocator, id: GrantId) std.mem.Allocator.Error!void {
        try self.revoked_grants.put(gpa, id, {});
    }

    pub fn revokeActor(self: *RevocationTable, gpa: std.mem.Allocator, actor: ActorId) std.mem.Allocator.Error!void {
        try self.revoked_actors.put(gpa, actor, {});
    }

    pub fn isGrantRevoked(self: *const RevocationTable, id: GrantId) bool {
        return self.revoked_grants.contains(id);
    }

    pub fn isActorRevoked(self: *const RevocationTable, actor: ActorId) bool {
        return self.revoked_actors.contains(actor);
    }
};

/// Verifies a root-to-leaf Ed25519 delegation chain in O(chain_len), checking signatures,
/// revocation, expiration (`now_ms`), monotonic attenuation, required capabilities, and scope.
pub fn verifyGrantChain(
    gpa: std.mem.Allocator,
    root_owner: ActorId,
    chain: []const SignedGrant,
    revocations: *const RevocationTable,
    now_ms: u64,
    required_caps: Caps,
    session: ?ids.SessionId,
    node: ?ids.NodeId,
) (kernel_error.Error || std.mem.Allocator.Error)!*const GrantClaims {
    if (chain.len == 0 or chain.len > MAX_GRANT_CHAIN_LEN) return error.Eperm;
    if (revocations.isActorRevoked(root_owner)) return error.Eperm;

    const first = &chain[0];
    if (!first.claims.issuer.eql(root_owner) or first.claims.parent_grant_id != null) {
        return error.Eperm;
    }

    for (chain, 0..) |grant, idx| {
        try grant.verifySignature(gpa);
        if (revocations.isGrantRevoked(grant.claims.id) or
            revocations.isActorRevoked(grant.claims.issuer) or
            revocations.isActorRevoked(grant.claims.subject))
        {
            return error.Eperm;
        }
        if (grant.claims.expires_ms) |exp| {
            if (now_ms >= exp) return error.Eperm;
        }
        if (idx > 0) {
            try grant.claims.checkAttenuationOf(gpa, chain[idx - 1].claims);
        }
    }

    const leaf = &chain[chain.len - 1].claims;
    if (!leaf.caps.contains(required_caps)) return error.Eperm;

    if (session) |target_session| {
        if (leaf.scope.sessions) |allowed| {
            if (!containsId(ids.SessionId, allowed, target_session)) return error.Eperm;
        }
    }
    if (node) |target_node| {
        if (leaf.scope.allowed_nodes) |allowed| {
            if (!containsId(ids.NodeId, allowed, target_node)) return error.Eperm;
        }
    }
    return leaf;
}

// -----------------------------------------------------------------------------
// Canonical CBOR serialization & decoding helpers
// -----------------------------------------------------------------------------

fn writeGrantScopeCbor(
    scope: GrantScope,
    gpa: std.mem.Allocator,
    enc: *cbor.Encoder,
) cbor.EncodeError!void {
    comptime cbor.comptimeAssertCanonicalKeys(&.{
        "fs_scope",
        "sessions",
        "net_scope",
        "max_access",
        "allowed_nodes",
        "allowed_secrets",
    });

    try enc.writeMapHeader(6);

    try enc.writeText("fs_scope");
    if (scope.fs_scope) |fs| {
        try writeFsScopeCbor(fs, enc);
    } else {
        try enc.writeNull();
    }

    try enc.writeText("sessions");
    if (scope.sessions) |sess_slice| {
        const sorted = try sortedUniqueIds(ids.SessionId, gpa, sess_slice);
        defer gpa.free(sorted);
        try enc.writeArrayHeader(sorted.len);
        for (sorted) |sid| {
            try enc.writeBytes(&sid.bytes);
        }
    } else {
        try enc.writeNull();
    }

    try enc.writeText("net_scope");
    try enc.writeText(scope.net_scope.asStr());

    try enc.writeText("max_access");
    try enc.writeText(scope.max_access.asStr());

    try enc.writeText("allowed_nodes");
    if (scope.allowed_nodes) |node_slice| {
        const sorted = try sortedUniqueIds(ids.NodeId, gpa, node_slice);
        defer gpa.free(sorted);
        try enc.writeArrayHeader(sorted.len);
        for (sorted) |nid| {
            try enc.writeBytes(&nid.bytes);
        }
    } else {
        try enc.writeNull();
    }

    try enc.writeText("allowed_secrets");
    const sorted_secrets = try sortedUniqueStrings(gpa, scope.allowed_secrets);
    defer gpa.free(sorted_secrets);
    try enc.writeArrayHeader(sorted_secrets.len);
    for (sorted_secrets) |sec| {
        try enc.writeText(sec);
    }
}

fn writeGrantBudgetCbor(budget: GrantBudget, enc: *cbor.Encoder) cbor.EncodeError!void {
    comptime cbor.comptimeAssertCanonicalKeys(&.{
        "max_depth",
        "idle_ttl_secs",
        "max_total_spawns",
        "max_concurrent_children",
    });

    try enc.writeMapHeader(4);

    try enc.writeText("max_depth");
    try enc.writeUint(budget.max_depth);

    try enc.writeText("idle_ttl_secs");
    try enc.writeOptionalUint(budget.idle_ttl_secs);

    try enc.writeText("max_total_spawns");
    try enc.writeUint(budget.max_total_spawns);

    try enc.writeText("max_concurrent_children");
    try enc.writeUint(budget.max_concurrent_children);
}

fn writeFsScopeCbor(fs: fs_scope_mod.FsScope, enc: *cbor.Encoder) cbor.EncodeError!void {
    comptime cbor.comptimeAssertCanonicalKeys(&.{ "cwd", "mounts" });
    comptime cbor.comptimeAssertCanonicalKeys(&.{ "mode", "path", "inode", "device" });

    try enc.writeMapHeader(2);
    try enc.writeText("cwd");
    try enc.writeText(fs.cwd);
    try enc.writeText("mounts");
    try enc.writeArrayHeader(fs.mounts.len);
    for (fs.mounts) |m| {
        try enc.writeMapHeader(4);
        try enc.writeText("mode");
        try enc.writeText(m.mode.asStr());
        try enc.writeText("path");
        try enc.writeText(m.path);
        try enc.writeText("inode");
        try enc.writeUint(m.inode);
        try enc.writeText("device");
        try enc.writeUint(m.device);
    }
}

fn decodeGrantClaimsCbor(
    gpa: std.mem.Allocator,
    dec: *cbor.Decoder,
) (kernel_error.Error || std.mem.Allocator.Error)!GrantClaims {
    const map_len = dec.readMapLen() catch return error.Eperm;

    var seen: u16 = 0;
    var id: GrantId = undefined;
    var parent_grant_id: ?GrantId = null;
    var issuer: ActorId = undefined;
    var subject: ActorId = undefined;
    var caps: Caps = undefined;
    var scope: ?GrantScope = null;
    errdefer if (scope) |*s| s.deinit(gpa);
    var budget: ?GrantBudget = null;
    var issued_ms: u64 = 0;
    var expires_ms: ?u64 = null;

    for (0..map_len) |_| {
        const key = dec.readText() catch return error.Eperm;
        if (std.mem.eql(u8, key, "id")) {
            if ((seen & (1 << 0)) != 0) return error.Eperm;
            seen |= 1 << 0;
            const b = dec.readBytes() catch return error.Eperm;
            id = GrantId.fromSlice(b) catch return error.Eperm;
        } else if (std.mem.eql(u8, key, "parent_grant_id")) {
            if ((seen & (1 << 1)) != 0) return error.Eperm;
            seen |= 1 << 1;
            if (dec.peekIsNull() catch return error.Eperm) {
                dec.readNull() catch return error.Eperm;
                parent_grant_id = null;
            } else {
                const b = dec.readBytes() catch return error.Eperm;
                parent_grant_id = GrantId.fromSlice(b) catch return error.Eperm;
            }
        } else if (std.mem.eql(u8, key, "issuer")) {
            if ((seen & (1 << 2)) != 0) return error.Eperm;
            seen |= 1 << 2;
            const b = dec.readBytes() catch return error.Eperm;
            issuer = ActorId.fromSlice(b) catch return error.Eperm;
        } else if (std.mem.eql(u8, key, "subject")) {
            if ((seen & (1 << 3)) != 0) return error.Eperm;
            seen |= 1 << 3;
            const b = dec.readBytes() catch return error.Eperm;
            subject = ActorId.fromSlice(b) catch return error.Eperm;
        } else if (std.mem.eql(u8, key, "caps")) {
            if ((seen & (1 << 4)) != 0) return error.Eperm;
            seen |= 1 << 4;
            const bits = dec.readU8() catch return error.Eperm;
            caps = Caps.fromU8(bits);
        } else if (std.mem.eql(u8, key, "scope")) {
            if ((seen & (1 << 5)) != 0) return error.Eperm;
            seen |= 1 << 5;
            scope = try decodeGrantScopeCbor(gpa, dec);
        } else if (std.mem.eql(u8, key, "budget")) {
            if ((seen & (1 << 6)) != 0) return error.Eperm;
            seen |= 1 << 6;
            budget = try decodeGrantBudgetCbor(dec);
        } else if (std.mem.eql(u8, key, "issued_ms")) {
            if ((seen & (1 << 7)) != 0) return error.Eperm;
            seen |= 1 << 7;
            issued_ms = dec.readUint() catch return error.Eperm;
        } else if (std.mem.eql(u8, key, "expires_ms")) {
            if ((seen & (1 << 8)) != 0) return error.Eperm;
            seen |= 1 << 8;
            expires_ms = dec.readOptionalUint() catch return error.Eperm;
        } else {
            dec.skipValue(2) catch return error.Eperm;
        }
    }

    const required_mask: u16 = (1 << 0) | (1 << 2) | (1 << 3) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 7);
    if ((seen & required_mask) != required_mask) return error.Eperm;

    return .{
        .id = id,
        .parent_grant_id = parent_grant_id,
        .issuer = issuer,
        .subject = subject,
        .caps = caps,
        .scope = scope.?,
        .budget = budget.?,
        .issued_ms = issued_ms,
        .expires_ms = expires_ms,
    };
}

fn decodeGrantScopeCbor(
    gpa: std.mem.Allocator,
    dec: *cbor.Decoder,
) (kernel_error.Error || std.mem.Allocator.Error)!GrantScope {
    const map_len = dec.readMapLen() catch return error.Eperm;
    var seen: u8 = 0;

    var sessions: ?[]const ids.SessionId = null;
    errdefer if (sessions) |s| if (s.len > 0) gpa.free(s);
    var fs_scope: ?fs_scope_mod.FsScope = null;
    errdefer if (fs_scope) |*fs| fs.deinit(gpa);
    var net_scope: NetScope = undefined;
    var max_access: AccessMode = undefined;
    var allowed_secrets: []const []const u8 = &.{};
    errdefer freeStrings(gpa, allowed_secrets);
    var allowed_nodes: ?[]const ids.NodeId = null;
    errdefer if (allowed_nodes) |n| if (n.len > 0) gpa.free(n);

    for (0..map_len) |_| {
        const key = dec.readText() catch return error.Eperm;
        if (std.mem.eql(u8, key, "sessions")) {
            if ((seen & (1 << 0)) != 0) return error.Eperm;
            seen |= 1 << 0;
            sessions = try decodeOptIdArray(ids.SessionId, gpa, dec);
        } else if (std.mem.eql(u8, key, "fs_scope")) {
            if ((seen & (1 << 1)) != 0) return error.Eperm;
            seen |= 1 << 1;
            if (dec.peekIsNull() catch return error.Eperm) {
                dec.readNull() catch return error.Eperm;
                fs_scope = null;
            } else {
                fs_scope = try decodeFsScopeCbor(gpa, dec);
            }
        } else if (std.mem.eql(u8, key, "net_scope")) {
            if ((seen & (1 << 2)) != 0) return error.Eperm;
            seen |= 1 << 2;
            const s = dec.readText() catch return error.Eperm;
            net_scope = NetScope.fromStr(s) orelse return error.Eperm;
        } else if (std.mem.eql(u8, key, "max_access")) {
            if ((seen & (1 << 3)) != 0) return error.Eperm;
            seen |= 1 << 3;
            const s = dec.readText() catch return error.Eperm;
            max_access = AccessMode.fromStr(s) orelse return error.Eperm;
        } else if (std.mem.eql(u8, key, "allowed_secrets")) {
            if ((seen & (1 << 4)) != 0) return error.Eperm;
            seen |= 1 << 4;
            allowed_secrets = try decodeStringArray(gpa, dec);
        } else if (std.mem.eql(u8, key, "allowed_nodes")) {
            if ((seen & (1 << 5)) != 0) return error.Eperm;
            seen |= 1 << 5;
            allowed_nodes = try decodeOptIdArray(ids.NodeId, gpa, dec);
        } else {
            dec.skipValue(3) catch return error.Eperm;
        }
    }

    if ((seen & ((1 << 2) | (1 << 3))) != ((1 << 2) | (1 << 3))) return error.Eperm;

    return .{
        .sessions = sessions,
        .fs_scope = fs_scope,
        .net_scope = net_scope,
        .max_access = max_access,
        .allowed_secrets = allowed_secrets,
        .allowed_nodes = allowed_nodes,
    };
}

fn decodeGrantBudgetCbor(dec: *cbor.Decoder) kernel_error.Error!GrantBudget {
    const map_len = dec.readMapLen() catch return error.Eperm;
    var seen: u8 = 0;
    var budget: GrantBudget = .{};

    for (0..map_len) |_| {
        const key = dec.readText() catch return error.Eperm;
        if (std.mem.eql(u8, key, "max_depth")) {
            if ((seen & (1 << 0)) != 0) return error.Eperm;
            seen |= 1 << 0;
            budget.max_depth = dec.readU8() catch return error.Eperm;
        } else if (std.mem.eql(u8, key, "max_concurrent_children")) {
            if ((seen & (1 << 1)) != 0) return error.Eperm;
            seen |= 1 << 1;
            budget.max_concurrent_children = dec.readU16() catch return error.Eperm;
        } else if (std.mem.eql(u8, key, "max_total_spawns")) {
            if ((seen & (1 << 2)) != 0) return error.Eperm;
            seen |= 1 << 2;
            budget.max_total_spawns = dec.readU32() catch return error.Eperm;
        } else if (std.mem.eql(u8, key, "idle_ttl_secs")) {
            if ((seen & (1 << 3)) != 0) return error.Eperm;
            seen |= 1 << 3;
            budget.idle_ttl_secs = dec.readOptionalUint() catch return error.Eperm;
        } else {
            dec.skipValue(3) catch return error.Eperm;
        }
    }

    if ((seen & 0b0111) != 0b0111) return error.Eperm;
    return budget;
}

fn decodeFsScopeCbor(
    gpa: std.mem.Allocator,
    dec: *cbor.Decoder,
) (kernel_error.Error || std.mem.Allocator.Error)!fs_scope_mod.FsScope {
    const map_len = dec.readMapLen() catch return error.Eperm;
    var seen: u8 = 0;
    var raw_cwd: []const u8 = "";
    var mounts: std.ArrayList(fs_scope_mod.VerifiedMount) = .empty;
    defer {
        for (mounts.items) |m| m.deinit(gpa);
        mounts.deinit(gpa);
    }

    for (0..map_len) |_| {
        const key = dec.readText() catch return error.Eperm;
        if (std.mem.eql(u8, key, "cwd")) {
            if ((seen & 1) != 0) return error.Eperm;
            seen |= 1;
            raw_cwd = dec.readText() catch return error.Eperm;
        } else if (std.mem.eql(u8, key, "mounts")) {
            if ((seen & 2) != 0) return error.Eperm;
            seen |= 2;
            const arr_len = dec.readArrayLen() catch return error.Eperm;
            for (0..arr_len) |_| {
                const m = try decodeVerifiedMountCbor(gpa, dec);
                errdefer m.deinit(gpa);
                try mounts.append(gpa, m);
            }
        } else {
            dec.skipValue(3) catch return error.Eperm;
        }
    }
    if (seen != 3) return error.Eperm;
    return try fs_scope_mod.FsScope.init(gpa, raw_cwd, mounts.items);
}

fn decodeVerifiedMountCbor(
    gpa: std.mem.Allocator,
    dec: *cbor.Decoder,
) (kernel_error.Error || std.mem.Allocator.Error)!fs_scope_mod.VerifiedMount {
    const map_len = dec.readMapLen() catch return error.Eperm;
    var seen: u8 = 0;
    var path: []const u8 = "";
    var device: u64 = 0;
    var inode: u64 = 0;
    var mode: fs_scope_mod.MountMode = undefined;

    for (0..map_len) |_| {
        const key = dec.readText() catch return error.Eperm;
        if (std.mem.eql(u8, key, "path")) {
            if ((seen & 1) != 0) return error.Eperm;
            seen |= 1;
            path = dec.readText() catch return error.Eperm;
        } else if (std.mem.eql(u8, key, "device")) {
            if ((seen & 2) != 0) return error.Eperm;
            seen |= 2;
            device = dec.readUint() catch return error.Eperm;
        } else if (std.mem.eql(u8, key, "inode")) {
            if ((seen & 4) != 0) return error.Eperm;
            seen |= 4;
            inode = dec.readUint() catch return error.Eperm;
        } else if (std.mem.eql(u8, key, "mode")) {
            if ((seen & 8) != 0) return error.Eperm;
            seen |= 8;
            const s = dec.readText() catch return error.Eperm;
            mode = fs_scope_mod.MountMode.fromStr(s) orelse return error.Eperm;
        } else {
            dec.skipValue(4) catch return error.Eperm;
        }
    }
    if (seen != 15) return error.Eperm;
    return try fs_scope_mod.VerifiedMount.init(gpa, path, device, inode, mode);
}

fn decodeOptIdArray(
    comptime T: type,
    gpa: std.mem.Allocator,
    dec: *cbor.Decoder,
) (kernel_error.Error || std.mem.Allocator.Error)!?[]const T {
    if (dec.peekIsNull() catch return error.Eperm) {
        dec.readNull() catch return error.Eperm;
        return null;
    }
    const len = dec.readArrayLen() catch return error.Eperm;
    if (len == 0) return &.{};
    const out = try gpa.alloc(T, len);
    errdefer gpa.free(out);
    for (out) |*slot| {
        const b = dec.readBytes() catch return error.Eperm;
        slot.* = T.fromSlice(b) catch return error.Eperm;
    }
    return out;
}

fn decodeStringArray(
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

fn sortedUniqueIds(comptime T: type, gpa: std.mem.Allocator, slice: []const T) std.mem.Allocator.Error![]T {
    const tmp = try gpa.dupe(T, slice);
    errdefer gpa.free(tmp);
    std.sort.pdq(T, tmp, {}, struct {
        fn lt(_: void, a: T, b: T) bool {
            return a.order(b) == .lt;
        }
    }.lt);
    var write_idx: usize = 0;
    for (tmp) |item| {
        if (write_idx == 0 or !tmp[write_idx - 1].eql(item)) {
            tmp[write_idx] = item;
            write_idx += 1;
        }
    }
    if (write_idx == tmp.len) return tmp;
    return try gpa.realloc(tmp, write_idx);
}

fn sortedUniqueStrings(gpa: std.mem.Allocator, slice: []const []const u8) std.mem.Allocator.Error![]const []const u8 {
    const tmp = try gpa.dupe([]const u8, slice);
    errdefer gpa.free(tmp);
    std.sort.pdq([]const u8, tmp, {}, struct {
        fn lt(_: void, a: []const u8, b: []const u8) bool {
            return std.mem.order(u8, a, b) == .lt;
        }
    }.lt);
    var write_idx: usize = 0;
    for (tmp) |item| {
        if (write_idx == 0 or !std.mem.eql(u8, tmp[write_idx - 1], item)) {
            tmp[write_idx] = item;
            write_idx += 1;
        }
    }
    if (write_idx == tmp.len) return tmp;
    return try gpa.realloc(tmp, write_idx);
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

fn containsId(comptime T: type, hay: []const T, needle: T) bool {
    for (hay) |item| {
        if (item.eql(needle)) return true;
    }
    return false;
}

fn containsString(hay: []const []const u8, needle: []const u8) bool {
    for (hay) |item| {
        if (std.mem.eql(u8, item, needle)) return true;
    }
    return false;
}

fn optIdSliceEql(comptime T: type, a: ?[]const T, b: ?[]const T) bool {
    if (a == null and b == null) return true;
    if (a == null or b == null) return false;
    const sa = a.?;
    const sb = b.?;
    if (sa.len != sb.len) return false;
    for (sa, sb) |ia, ib| {
        if (!ia.eql(ib)) return false;
    }
    return true;
}

// -----------------------------------------------------------------------------
// Unit Tests & Golden Vector Parity
// -----------------------------------------------------------------------------

test "Caps packed struct(u8) matches RFC-0002 orthogonal bit positions and set operations" {
    try std.testing.expectEqual(@as(u8, 0x01), Caps.READ.toU8());
    try std.testing.expectEqual(@as(u8, 0x02), Caps.SEND.toU8());
    try std.testing.expectEqual(@as(u8, 0x04), Caps.SPAWN.toU8());
    try std.testing.expectEqual(@as(u8, 0x08), Caps.CROSS_SESSION.toU8());
    try std.testing.expectEqual(@as(u8, 0x10), Caps.REMOTE.toU8());
    try std.testing.expectEqual(@as(u8, 0x20), Caps.VAULT.toU8());
    try std.testing.expectEqual(@as(u8, 0x40), Caps.APPROVE.toU8());
    try std.testing.expectEqual(@as(u8, 0x80), Caps.ADMIN.toU8());
    try std.testing.expectEqual(@as(u8, 0xff), Caps.ALL.toU8());

    const rw = Caps.READ.unionWith(Caps.SEND);
    try std.testing.expect(rw.eql(Caps.COLLABORATOR_RW));
    try std.testing.expect(rw.contains(Caps.READ));
    try std.testing.expect(!rw.contains(Caps.ADMIN));
    try std.testing.expect(rw.isSubsetOf(Caps.ALL.difference(Caps.ADMIN)));
    try std.testing.expect(rw.intersection(Caps.SEND).eql(Caps.SEND));
}

test "grant chain enforces signatures, monotonic attenuation, ADMIN non-delegation, expiry, and revocation" {
    const gpa = std.testing.allocator;

    const owner_kp = try std.crypto.sign.Ed25519.KeyPair.generateDeterministic(@splat(1));
    const teammate_kp = try std.crypto.sign.Ed25519.KeyPair.generateDeterministic(@splat(2));
    const bridge_kp = try std.crypto.sign.Ed25519.KeyPair.generateDeterministic(@splat(3));
    const owner_id = ActorId.fromPublicKey(owner_kp.public_key);
    const teammate_id = ActorId.fromPublicKey(teammate_kp.public_key);
    const bridge_id = ActorId.fromPublicKey(bridge_kp.public_key);
    const sess_a = ids.SessionId.fromBytes(@splat(0xaa));
    const sess_b = ids.SessionId.fromBytes(@splat(0xbb));
    const node = ids.NodeId.fromBytes(@splat(0x11));

    var g1_scope = GrantScope{
        .sessions = &.{sess_a},
        .net_scope = .proxy_only,
        .max_access = .ask,
        .allowed_nodes = &.{node},
    };
    _ = &g1_scope;
    const g1_claims: GrantClaims = .{
        .id = GrantId.fromBytes(@splat(1)),
        .parent_grant_id = null,
        .issuer = owner_id,
        .subject = teammate_id,
        .caps = Caps.READ.unionWith(Caps.SEND).unionWith(Caps.APPROVE),
        .scope = g1_scope,
        .budget = .{
            .max_depth = 2,
            .max_concurrent_children = 4,
            .max_total_spawns = 16,
            .idle_ttl_secs = 3600,
        },
        .issued_ms = 1_000,
        .expires_ms = 10_000,
    };
    var g1 = try SignedGrant.sign(gpa, g1_claims, owner_kp);
    defer g1.deinit(gpa);

    const g2_claims: GrantClaims = .{
        .id = GrantId.fromBytes(@splat(2)),
        .parent_grant_id = g1_claims.id,
        .issuer = teammate_id,
        .subject = bridge_id,
        .caps = Caps.CHANNEL_BRIDGE,
        .scope = .{
            .sessions = &.{sess_a},
            .net_scope = .none,
            .max_access = .read_only,
            .allowed_nodes = &.{node},
        },
        .budget = .{
            .max_depth = 1,
            .max_concurrent_children = 2,
            .max_total_spawns = 4,
            .idle_ttl_secs = 600,
        },
        .issued_ms = 2_000,
        .expires_ms = 8_000,
    };
    var g2 = try SignedGrant.sign(gpa, g2_claims, teammate_kp);
    defer g2.deinit(gpa);

    var revocations: RevocationTable = .empty;
    defer revocations.deinit(gpa);

    const chain = [_]SignedGrant{ g1, g2 };
    const leaf = try verifyGrantChain(gpa, owner_id, &chain, &revocations, 5_000, Caps.SEND, sess_a, node);
    try std.testing.expect(leaf.subject.eql(bridge_id));

    // Missing APPROVE -> Eperm
    try std.testing.expectError(
        error.Eperm,
        verifyGrantChain(gpa, owner_id, &chain, &revocations, 5_000, Caps.APPROVE, sess_a, node),
    );
    // Wrong session -> Eperm
    try std.testing.expectError(
        error.Eperm,
        verifyGrantChain(gpa, owner_id, &chain, &revocations, 5_000, Caps.READ, sess_b, node),
    );
    // Expired at now_ms == 8000 -> Eperm
    try std.testing.expectError(
        error.Eperm,
        verifyGrantChain(gpa, owner_id, &chain, &revocations, 8_000, Caps.READ, sess_a, node),
    );

    // Escalated NetScope rejected
    var escalated_claims = g2_claims;
    escalated_claims.scope.net_scope = .full;
    var g2_bad = try SignedGrant.sign(gpa, escalated_claims, teammate_kp);
    defer g2_bad.deinit(gpa);
    try std.testing.expectError(
        error.Eperm,
        verifyGrantChain(gpa, owner_id, &.{ g1, g2_bad }, &revocations, 5_000, Caps.READ, sess_a, node),
    );

    // Attempt to delegate ADMIN down from root grant holding ADMIN must fail
    var admin_root_claims = g1_claims;
    admin_root_claims.caps = Caps.ALL;
    var admin_root = try SignedGrant.sign(gpa, admin_root_claims, owner_kp);
    defer admin_root.deinit(gpa);
    var admin_child_claims = g2_claims;
    admin_child_claims.caps = Caps.READ.unionWith(Caps.ADMIN);
    var admin_child = try SignedGrant.sign(gpa, admin_child_claims, teammate_kp);
    defer admin_child.deinit(gpa);
    try std.testing.expectError(
        error.Eperm,
        verifyGrantChain(gpa, owner_id, &.{ admin_root, admin_child }, &revocations, 5_000, Caps.READ, sess_a, node),
    );

    // Instant revocation invalidates chain
    try revocations.revokeGrant(gpa, g1_claims.id);
    try std.testing.expectError(
        error.Eperm,
        verifyGrantChain(gpa, owner_id, &chain, &revocations, 5_000, Caps.READ, sess_a, node),
    );
}

test "GrantClaims canonical CBOR and Ed25519 signature match RFC 8949 §4.2 golden vectors" {
    const gpa = std.testing.allocator;

    const host_kp = try std.crypto.sign.Ed25519.KeyPair.generateDeterministic(@splat(0x42));
    const node_id = ids.NodeId.fromPublicKey(host_kp.public_key);
    const peer_actor = ActorId.fromBytes(@splat(0x99));

    var fs = try fs_scope_mod.FsScope.init(gpa, "/workspace/app", &.{
        .{ .path = "/workspace/app", .device = 1, .inode = 10, .mode = .read_write },
        .{ .path = "/workspace/docs", .device = 1, .inode = 20, .mode = .read_only },
    });
    defer fs.deinit(gpa);

    const claims: GrantClaims = .{
        .id = GrantId.fromBytes(@splat(0x33)),
        .parent_grant_id = GrantId.fromBytes(@splat(0x11)),
        .issuer = ActorId.fromNodeId(node_id),
        .subject = peer_actor,
        .caps = Caps.READ.unionWith(Caps.SPAWN).unionWith(Caps.VAULT),
        .scope = .{
            .sessions = &.{ ids.SessionId.fromBytes(@splat(0xbb)), ids.SessionId.fromBytes(@splat(0xaa)) },
            .fs_scope = fs,
            .net_scope = .none,
            .max_access = .read_only,
            .allowed_secrets = &.{ "openai_key", "anthropic" },
            .allowed_nodes = null,
        },
        .budget = .{
            .max_depth = 2,
            .max_concurrent_children = 4,
            .max_total_spawns = 16,
            .idle_ttl_secs = 3600,
        },
        .issued_ms = 50_000,
        .expires_ms = null,
    };

    const signing_bytes = try claims.canonicalSigningBytes(gpa);
    defer gpa.free(signing_bytes);

    const actual_hex = try std.fmt.allocPrint(gpa, "{x}", .{signing_bytes});
    defer gpa.free(actual_hex);

    const expected_signing_hex =
        "6f63746f69692d6772616e742d63626f722d763100a96269645033333333333333333333333333333333" ++
        "646361707318256573636f7065a66866735f73636f7065a2636377646e2f776f726b73706163652f6170" ++
        "70666d6f756e747382a4646d6f64656a726561645f777269746564706174686e2f776f726b7370616365" ++
        "2f61707065696e6f64650a6664657669636501a4646d6f646569726561645f6f6e6c7964706174686f2f" ++
        "776f726b73706163652f646f637365696e6f64651466646576696365016873657373696f6e738250aaaa" ++
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaa50bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb696e65745f73636f706564" ++
        "6e6f6e656a6d61785f61636365737369726561645f6f6e6c796d616c6c6f7765645f6e6f646573f66f61" ++
        "6c6c6f7765645f736563726574738269616e7468726f7069636a6f70656e61695f6b6579666275646765" ++
        "74a4696d61785f6465707468026d69646c655f74746c5f73656373190e10706d61785f746f74616c5f73" ++
        "7061776e7310776d61785f636f6e63757272656e745f6368696c6472656e046669737375657258202152" ++
        "f8d19b791d24453242e15f2eab6cb7cffa7b6a5ed30097960e069881db12677375626a65637458209999" ++
        "999999999999999999999999999999999999999999999999999999999999696973737565645f6d7319c3" ++
        "506a657870697265735f6d73f66f706172656e745f6772616e745f696450111111111111111111111111" ++
        "11111111";

    try std.testing.expectEqualStrings(expected_signing_hex, actual_hex);

    var signed = try SignedGrant.sign(gpa, claims, host_kp);
    defer signed.deinit(gpa);

    const sig_hex = try std.fmt.allocPrint(gpa, "{x}", .{&signed.signature});
    defer gpa.free(sig_hex);
    try std.testing.expectEqualStrings(
        "f28271587b10e7be41489ecc6a8cbb3e240f0f1c0db327e827a73e1c422ead4be5d1ba325ee9f533f01bce8ec346a151b8faa3fe64d1ac372fd9e65e71a17704",
        sig_hex,
    );

    // Encode SignedGrant via CBOR and decode back cleanly
    var aw: std.Io.Writer.Allocating = .init(gpa);
    defer aw.deinit();
    var enc: cbor.Encoder = .init(&aw.writer);
    try signed.writeDeterministicCbor(gpa, &enc);

    var dec = try cbor.Decoder.init(aw.written(), .{});
    var decoded = try SignedGrant.decodeCbor(gpa, &dec);
    defer decoded.deinit(gpa);
    try dec.expectEnd();
    try decoded.verifySignature(gpa);
}

test "fuzz SignedGrant CBOR decoder never panics or leaks" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var buf: [2048]u8 = undefined;
            const n = smith.slice(&buf);
            var dec = cbor.Decoder.init(buf[0..n], .{}) catch return;
            var granted = SignedGrant.decodeCbor(gpa, &dec) catch return;
            defer granted.deinit(gpa);
            dec.expectEnd() catch return;
            granted.verifySignature(gpa) catch {};
        }
    }.testOne, .{});
}
