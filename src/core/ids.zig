//! Fixed-width strongly typed identifiers with lowercase hex formatting (`{f}`)
//! and strict lowercase hex parsing.

const std = @import("std");

pub const IdKind = enum {
    generic,
    node,
    actor,
    session,
    proc,
    grant,
    ask,
    queue_item,
    terminal_attachment,
    event_sub,
};

pub const ParseError = error{
    InvalidLength,
    InvalidHex,
};

/// Generic fixed-width binary identifier.
pub fn Id(comptime len: usize) type {
    return TaggedId(len, .generic);
}

/// Distinct fixed-width identifier parameterized by `(len, kind)` so IDs of the same width
/// (e.g. `SessionId` vs `ProcId`, `NodeId` vs `ActorId`) remain incompatible at compile time.
pub fn TaggedId(comptime len: usize, comptime kind: IdKind) type {
    return struct {
        const Self = @This();
        pub const id_kind = kind;
        pub const byte_len = len;
        pub const hex_len = len * 2;

        bytes: [len]u8,

        pub const zero: Self = .{ .bytes = @splat(0) };

        pub fn fromBytes(bytes: [len]u8) Self {
            return .{ .bytes = bytes };
        }

        pub fn fromSlice(slice: []const u8) error{InvalidLength}!Self {
            if (slice.len != len) return error.InvalidLength;
            return .{ .bytes = slice[0..len].* };
        }

        pub fn eql(self: Self, other: Self) bool {
            return std.mem.eql(u8, &self.bytes, &other.bytes);
        }

        pub fn order(self: Self, other: Self) std.math.Order {
            return std.mem.order(u8, &self.bytes, &other.bytes);
        }

        pub fn toHex(self: Self) [len * 2]u8 {
            return std.fmt.bytesToHex(self.bytes, .lower);
        }

        /// Strictly parses `len * 2` lowercase hexadecimal characters (`0-9a-f`).
        /// Uppercase hex, odd/wrong lengths, and non-hex characters are rejected.
        pub fn fromHex(hex: []const u8) ParseError!Self {
            if (hex.len != hex_len) return error.InvalidLength;
            for (hex) |ch| {
                const valid = (ch >= '0' and ch <= '9') or (ch >= 'a' and ch <= 'f');
                if (!valid) return error.InvalidHex;
            }
            var out: [len]u8 = undefined;
            _ = std.fmt.hexToBytes(&out, hex) catch return error.InvalidHex;
            return .{ .bytes = out };
        }

        pub fn format(self: Self, w: *std.Io.Writer) std.Io.Writer.Error!void {
            const hex = self.toHex();
            try w.writeAll(&hex);
        }
    };
}

/// 32-byte Ed25519 node identity (`octoii-tunnel::PeerId` bitwise equivalent).
pub const NodeId = struct {
    pub const byte_len = 32;
    pub const hex_len = 64;

    bytes: [32]u8,

    pub const zero: NodeId = .{ .bytes = @splat(0) };

    pub fn fromBytes(bytes: [32]u8) NodeId {
        return .{ .bytes = bytes };
    }

    pub fn fromSlice(slice: []const u8) error{InvalidLength}!NodeId {
        if (slice.len != 32) return error.InvalidLength;
        return .{ .bytes = slice[0..32].* };
    }

    pub fn fromPublicKey(pk: std.crypto.sign.Ed25519.PublicKey) NodeId {
        return .{ .bytes = pk.toBytes() };
    }

    pub fn publicKey(self: NodeId) std.crypto.errors.NonCanonicalError!std.crypto.sign.Ed25519.PublicKey {
        return try std.crypto.sign.Ed25519.PublicKey.fromBytes(self.bytes);
    }

    pub fn matchesPublicKey(self: NodeId, pk: std.crypto.sign.Ed25519.PublicKey) bool {
        return self.eql(fromPublicKey(pk));
    }

    pub fn toActorId(self: NodeId) ActorId {
        return .{ .bytes = self.bytes };
    }

    pub fn eql(self: NodeId, other: NodeId) bool {
        return std.mem.eql(u8, &self.bytes, &other.bytes);
    }

    pub fn order(self: NodeId, other: NodeId) std.math.Order {
        return std.mem.order(u8, &self.bytes, &other.bytes);
    }

    pub fn toHex(self: NodeId) [64]u8 {
        return std.fmt.bytesToHex(self.bytes, .lower);
    }

    pub fn fromHex(hex: []const u8) ParseError!NodeId {
        const inner = try TaggedId(32, .node).fromHex(hex);
        return .{ .bytes = inner.bytes };
    }

    pub fn format(self: NodeId, w: *std.Io.Writer) std.Io.Writer.Error!void {
        const hex = self.toHex();
        try w.writeAll(&hex);
    }
};

/// 32-byte Ed25519 actor identity (`Owner`, peer device, teammate, or channel bridge).
pub const ActorId = struct {
    pub const byte_len = 32;
    pub const hex_len = 64;

    bytes: [32]u8,

    pub const zero: ActorId = .{ .bytes = @splat(0) };

    pub fn fromBytes(bytes: [32]u8) ActorId {
        return .{ .bytes = bytes };
    }

    pub fn fromSlice(slice: []const u8) error{InvalidLength}!ActorId {
        if (slice.len != 32) return error.InvalidLength;
        return .{ .bytes = slice[0..32].* };
    }

    pub fn fromNodeId(node_id: NodeId) ActorId {
        return .{ .bytes = node_id.bytes };
    }

    pub fn fromPublicKey(pk: std.crypto.sign.Ed25519.PublicKey) ActorId {
        return .{ .bytes = pk.toBytes() };
    }

    pub fn publicKey(self: ActorId) std.crypto.errors.NonCanonicalError!std.crypto.sign.Ed25519.PublicKey {
        return try std.crypto.sign.Ed25519.PublicKey.fromBytes(self.bytes);
    }

    pub fn matchesPublicKey(self: ActorId, pk: std.crypto.sign.Ed25519.PublicKey) bool {
        return self.eql(fromPublicKey(pk));
    }

    pub fn eql(self: ActorId, other: ActorId) bool {
        return std.mem.eql(u8, &self.bytes, &other.bytes);
    }

    pub fn order(self: ActorId, other: ActorId) std.math.Order {
        return std.mem.order(u8, &self.bytes, &other.bytes);
    }

    pub fn toHex(self: ActorId) [64]u8 {
        return std.fmt.bytesToHex(self.bytes, .lower);
    }

    pub fn fromHex(hex: []const u8) ParseError!ActorId {
        const inner = try TaggedId(32, .actor).fromHex(hex);
        return .{ .bytes = inner.bytes };
    }

    pub fn format(self: ActorId, w: *std.Io.Writer) std.Io.Writer.Error!void {
        const hex = self.toHex();
        try w.writeAll(&hex);
    }
};

pub const SessionId = TaggedId(16, .session);
pub const ProcId = TaggedId(16, .proc);
pub const GrantId = TaggedId(16, .grant);
pub const AskId = TaggedId(16, .ask);
pub const QueueItemId = TaggedId(16, .queue_item);
pub const TerminalAttachmentId = TaggedId(16, .terminal_attachment);
pub const EventSubId = TaggedId(16, .event_sub);

/// Generation-pinned handle for a single live `Proc` instance.
pub const ProcInstance = struct {
    proc_id: ProcId,
    instance_gen: u64,

    pub fn eql(self: ProcInstance, other: ProcInstance) bool {
        return self.proc_id.eql(other.proc_id) and self.instance_gen == other.instance_gen;
    }

    pub fn format(self: ProcInstance, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.print("{f}#{d}", .{ self.proc_id, self.instance_gen });
    }
};

test "ids format lowercase hex and enforce strict lowercase fromHex" {
    const id16_types = .{ SessionId, ProcId, GrantId, AskId, QueueItemId, TerminalAttachmentId, EventSubId };
    inline for (id16_types) |T| {
        const raw: [16]u8 = @splat(0xae);
        const id = T.fromBytes(raw);
        var buf: [32]u8 = undefined;
        const hex = try std.fmt.bufPrint(&buf, "{f}", .{id});
        try std.testing.expectEqualStrings(&repeatPair("ae", 16), hex);
        try std.testing.expect(id.eql(try T.fromHex(hex)));
        try std.testing.expectError(error.InvalidHex, T.fromHex(&repeatPair("AE", 16)));
        try std.testing.expectError(error.InvalidLength, T.fromHex("ae"));
        try std.testing.expectError(error.InvalidHex, T.fromHex(&repeatPair("zz", 16)));
    }

    const id32_types = .{ NodeId, ActorId };
    inline for (id32_types) |T| {
        const raw: [32]u8 = @splat(0x0f);
        const id = T.fromBytes(raw);
        var buf: [64]u8 = undefined;
        const hex = try std.fmt.bufPrint(&buf, "{f}", .{id});
        try std.testing.expectEqualStrings(&repeatPair("0f", 32), hex);
        try std.testing.expect(id.eql(try T.fromHex(hex)));
        try std.testing.expectError(error.InvalidHex, T.fromHex(&repeatPair("0F", 32)));
        try std.testing.expectError(error.InvalidLength, T.fromHex("0f"));
    }

    // Generic Id(N)
    const CustomId = Id(8);
    const cid = CustomId.fromBytes(.{ 0, 1, 2, 3, 4, 5, 6, 7 });
    var cbuf: [16]u8 = undefined;
    const chex = try std.fmt.bufPrint(&cbuf, "{f}", .{cid});
    try std.testing.expectEqualStrings("0001020304050607", chex);
    try std.testing.expect(cid.eql(try CustomId.fromHex(chex)));
}

fn repeatPair(comptime pair: *const [2]u8, comptime n: usize) [n * 2]u8 {
    var out: [n * 2]u8 = undefined;
    for (0..n) |i| {
        out[i * 2] = pair[0];
        out[i * 2 + 1] = pair[1];
    }
    return out;
}

test "NodeId and ActorId derive and verify Ed25519 public keys" {
    const kp = try std.crypto.sign.Ed25519.KeyPair.generateDeterministic(@splat(0x42));
    const nid = NodeId.fromPublicKey(kp.public_key);
    const aid = ActorId.fromPublicKey(kp.public_key);
    try std.testing.expect(nid.matchesPublicKey(kp.public_key));
    try std.testing.expect(aid.matchesPublicKey(kp.public_key));
    try std.testing.expect(nid.toActorId().eql(aid));
    _ = try nid.publicKey();
    _ = try aid.publicKey();
}
