//! Portable RFC-0001, RFC-0003 and RFC-0004 identity and version types.
//! Cross-language u128 ThreadIds and 16-byte FileVersions use 32-char lowercase
//! hex strings in JSON. Cross-language u64 IDs and offsets use decimal strings.
const std = @import("std");
const Allocator = std.mem.Allocator;

pub const Digest = [32]u8;

pub fn formatHexLower(comptime N: usize, bytes: [N]u8) [N * 2]u8 {
    return std.fmt.bytesToHex(bytes, .lower);
}

pub fn parseHexLower(comptime N: usize, text: []const u8) error{InvalidHex}![N]u8 {
    if (text.len != N * 2) return error.InvalidHex;
    for (text) |c| {
        if (!((c >= '0' and c <= '9') or (c >= 'a' and c <= 'f'))) return error.InvalidHex;
    }
    var out: [N]u8 = undefined;
    _ = std.fmt.hexToBytes(&out, text) catch return error.InvalidHex;
    return out;
}

pub fn formatDigest(d: Digest) [64]u8 {
    return formatHexLower(32, d);
}

pub fn parseDigest(text: []const u8) error{InvalidHex}!Digest {
    return parseHexLower(32, text);
}

pub fn parseDecimalU64(text: []const u8) error{InvalidInteger}!u64 {
    if (text.len == 0 or text.len > 20) return error.InvalidInteger;
    if (text.len > 1 and text[0] == '0') return error.InvalidInteger;
    for (text) |c| if (!std.ascii.isDigit(c)) return error.InvalidInteger;
    return std.fmt.parseInt(u64, text, 10) catch return error.InvalidInteger;
}

pub fn writeDecimalU64(writer: *std.json.Stringify, value: u64) std.json.Stringify.Error!void {
    var buf: [24]u8 = undefined;
    const text = std.fmt.bufPrint(&buf, "{d}", .{value}) catch unreachable;
    try writer.write(text);
}

fn parseU64Token(source: anytype) std.json.ParseError(@TypeOf(source.*))!u64 {
    const token = try source.next();
    return switch (token) {
        .string => |s| parseDecimalU64(s) catch error.UnexpectedToken,
        .number => |s| parseDecimalU64(s) catch error.UnexpectedToken,
        else => error.UnexpectedToken,
    };
}

fn parseU64Value(value: std.json.Value) std.json.ParseFromValueError!u64 {
    return switch (value) {
        .string => |s| parseDecimalU64(s) catch error.UnexpectedToken,
        .integer => |n| if (n < 0) error.UnexpectedToken else @intCast(n),
        else => error.UnexpectedToken,
    };
}

/// Globally unique host-generated u128 Thread identifier.
/// Encoded in JSON and filesystem paths as 32 lowercase hexadecimal digits.
pub const ThreadId = enum(u128) {
    _,

    pub fn fromU128(v: u128) ThreadId {
        return @fromBackingInt(v);
    }

    pub fn toU128(self: ThreadId) u128 {
        return @backingInt(self);
    }

    pub fn formatHex(self: ThreadId) [32]u8 {
        var bytes: [16]u8 = undefined;
        std.mem.writeInt(u128, &bytes, @backingInt(self), .big);
        return formatHexLower(16, bytes);
    }

    pub fn parseHex(text: []const u8) error{InvalidThreadId}!ThreadId {
        const bytes = parseHexLower(16, text) catch return error.InvalidThreadId;
        return @fromBackingInt(std.mem.readInt(u128, &bytes, .big));
    }

    pub fn jsonStringify(self: ThreadId, writer: *std.json.Stringify) std.json.Stringify.Error!void {
        const hex = self.formatHex();
        try writer.write(&hex);
    }

    pub fn jsonParse(_: Allocator, source: anytype, _: std.json.ParseOptions) std.json.ParseError(@TypeOf(source.*))!ThreadId {
        const token = try source.next();
        if (token != .string) return error.UnexpectedToken;
        return parseHex(token.string) catch error.UnexpectedToken;
    }

    pub fn jsonParseFromValue(_: Allocator, value: std.json.Value, _: std.json.ParseOptions) std.json.ParseFromValueError!ThreadId {
        if (value != .string) return error.UnexpectedToken;
        return parseHex(value.string) catch error.UnexpectedToken;
    }
};

/// Monotonically increasing u64 input identifier scoped to one Thread.
pub const InputId = enum(u64) {
    _,

    pub fn fromU64(v: u64) InputId {
        return @fromBackingInt(v);
    }

    pub fn toU64(self: InputId) u64 {
        return @backingInt(self);
    }

    pub fn jsonStringify(self: InputId, writer: *std.json.Stringify) std.json.Stringify.Error!void {
        try writeDecimalU64(writer, @backingInt(self));
    }

    pub fn jsonParse(_: Allocator, source: anytype, _: std.json.ParseOptions) std.json.ParseError(@TypeOf(source.*))!InputId {
        return @fromBackingInt(try parseU64Token(source));
    }

    pub fn jsonParseFromValue(_: Allocator, value: std.json.Value, _: std.json.ParseOptions) std.json.ParseFromValueError!InputId {
        return @fromBackingInt(try parseU64Value(value));
    }
};

/// Turn identifier equal to the InputId that opened the Turn.
pub const TurnId = enum(u64) {
    _,

    pub fn fromInput(id: InputId) TurnId {
        return @fromBackingInt(@backingInt(id));
    }

    pub fn fromU64(v: u64) TurnId {
        return @fromBackingInt(v);
    }

    pub fn toU64(self: TurnId) u64 {
        return @backingInt(self);
    }

    pub fn jsonStringify(self: TurnId, writer: *std.json.Stringify) std.json.Stringify.Error!void {
        try writeDecimalU64(writer, @backingInt(self));
    }

    pub fn jsonParse(_: Allocator, source: anytype, _: std.json.ParseOptions) std.json.ParseError(@TypeOf(source.*))!TurnId {
        return @fromBackingInt(try parseU64Token(source));
    }

    pub fn jsonParseFromValue(_: Allocator, value: std.json.Value, _: std.json.ParseOptions) std.json.ParseFromValueError!TurnId {
        return @fromBackingInt(try parseU64Value(value));
    }
};

/// Monotonically allocated u64 operation identifier scoped to one Thread.
pub const OperationId = enum(u64) {
    _,

    pub fn fromU64(v: u64) OperationId {
        return @fromBackingInt(v);
    }

    pub fn toU64(self: OperationId) u64 {
        return @backingInt(self);
    }

    pub fn jsonStringify(self: OperationId, writer: *std.json.Stringify) std.json.Stringify.Error!void {
        try writeDecimalU64(writer, @backingInt(self));
    }

    pub fn jsonParse(_: Allocator, source: anytype, _: std.json.ParseOptions) std.json.ParseError(@TypeOf(source.*))!OperationId {
        return @fromBackingInt(try parseU64Token(source));
    }

    pub fn jsonParseFromValue(_: Allocator, value: std.json.Value, _: std.json.ParseOptions) std.json.ParseFromValueError!OperationId {
        return @fromBackingInt(try parseU64Value(value));
    }
};

/// Portable decimal-string u64 wrapper for Seq and offsets in JSON wire types.
pub const DecimalU64 = struct {
    value: u64,

    pub fn jsonStringify(self: DecimalU64, writer: *std.json.Stringify) std.json.Stringify.Error!void {
        try writeDecimalU64(writer, self.value);
    }

    pub fn jsonParse(_: Allocator, source: anytype, _: std.json.ParseOptions) std.json.ParseError(@TypeOf(source.*))!DecimalU64 {
        return .{ .value = try parseU64Token(source) };
    }

    pub fn jsonParseFromValue(_: Allocator, value: std.json.Value, _: std.json.ParseOptions) std.json.ParseFromValueError!DecimalU64 {
        return .{ .value = try parseU64Value(value) };
    }
};

/// RFC-0001 Effect/Result routing ticket. TurnId lives on Turn facts and cancel commands.
pub const Ticket = struct {
    thread: ThreadId,
    operation: OperationId,
    attempt: u32 = 1,
};

/// RFC-0003 opaque 16-byte file version, serialized as 32 lowercase hex digits.
pub const FileVersion = struct {
    bytes: [16]u8,

    pub fn fromU128(v: u128) FileVersion {
        var bytes: [16]u8 = undefined;
        std.mem.writeInt(u128, &bytes, v, .big);
        return .{ .bytes = bytes };
    }

    pub fn fromContent(data: []const u8) FileVersion {
        var hash: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(data, &hash, .{});
        return .{ .bytes = hash[0..16].* };
    }

    pub fn eql(a: FileVersion, b: FileVersion) bool {
        return std.mem.eql(u8, &a.bytes, &b.bytes);
    }

    pub fn formatHex(self: FileVersion) [32]u8 {
        return formatHexLower(16, self.bytes);
    }

    pub fn parseHex(text: []const u8) error{InvalidVersion}!FileVersion {
        const bytes = parseHexLower(16, text) catch return error.InvalidVersion;
        return .{ .bytes = bytes };
    }

    pub fn jsonStringify(self: FileVersion, writer: *std.json.Stringify) std.json.Stringify.Error!void {
        const hex = self.formatHex();
        try writer.write(&hex);
    }

    pub fn jsonParse(_: Allocator, source: anytype, _: std.json.ParseOptions) std.json.ParseError(@TypeOf(source.*))!FileVersion {
        const token = try source.next();
        if (token != .string) return error.UnexpectedToken;
        return parseHex(token.string) catch error.UnexpectedToken;
    }

    pub fn jsonParseFromValue(_: Allocator, value: std.json.Value, _: std.json.ParseOptions) std.json.ParseFromValueError!FileVersion {
        if (value != .string) return error.UnexpectedToken;
        return parseHex(value.string) catch error.UnexpectedToken;
    }
};

/// RFC-0003 explicit write precondition.
pub const WriteCondition = enum { any, missing, version };

/// Portable 32-byte digest JSON wrapper (64 lowercase hex digits).
pub const HexDigest = struct {
    bytes: Digest,

    pub fn jsonStringify(self: HexDigest, writer: *std.json.Stringify) std.json.Stringify.Error!void {
        const hex = formatDigest(self.bytes);
        try writer.write(&hex);
    }

    pub fn jsonParse(_: Allocator, source: anytype, _: std.json.ParseOptions) std.json.ParseError(@TypeOf(source.*))!HexDigest {
        const token = try source.next();
        if (token != .string) return error.UnexpectedToken;
        return .{ .bytes = parseDigest(token.string) catch return error.UnexpectedToken };
    }

    pub fn jsonParseFromValue(_: Allocator, value: std.json.Value, _: std.json.ParseOptions) std.json.ParseFromValueError!HexDigest {
        if (value != .string) return error.UnexpectedToken;
        return .{ .bytes = parseDigest(value.string) catch return error.UnexpectedToken };
    }
};

const testing = std.testing;

test "ThreadId, FileVersion and u64 IDs round-trip in canonical RFC JSON encodings" {
    const gpa = testing.allocator;
    const id = ThreadId.fromU128(1);
    const hex = id.formatHex();
    try testing.expectEqualStrings("00000000000000000000000000000001", &hex);
    try testing.expectEqual(id, try ThreadId.parseHex(&hex));
    try testing.expectError(error.InvalidThreadId, ThreadId.parseHex("0000000000000000000000000000000A"));
    try testing.expectError(error.InvalidThreadId, ThreadId.parseHex("th0000000000000001"));

    const fv = FileVersion.fromContent("hello");
    const fv_hex = fv.formatHex();
    try testing.expectEqual(fv, try FileVersion.parseHex(&fv_hex));
    try testing.expectError(error.InvalidVersion, FileVersion.parseHex("short"));

    const ticket: Ticket = .{
        .thread = id,
        .operation = OperationId.fromU64(std.math.maxInt(u64)),
        .attempt = 2,
    };
    const encoded = try std.json.Stringify.valueAlloc(gpa, ticket, .{});
    defer gpa.free(encoded);
    try testing.expectEqualStrings(
        "{\"thread\":\"00000000000000000000000000000001\",\"operation\":\"18446744073709551615\",\"attempt\":2}",
        encoded,
    );
    const decoded = try std.json.parseFromSlice(Ticket, gpa, encoded, .{});
    defer decoded.deinit();
    try testing.expectEqual(ticket, decoded.value);
}

test "fuzz identity and decimal parsers" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var buf: [128]u8 = undefined;
            const s = buf[0..smith.slice(&buf)];
            if (ThreadId.parseHex(s)) |tid| {
                const hex = tid.formatHex();
                try testing.expectEqualStrings(s, &hex);
            } else |_| {}
            if (FileVersion.parseHex(s)) |fv| {
                const hex = fv.formatHex();
                try testing.expectEqualStrings(s, &hex);
            } else |_| {}
            if (parseDecimalU64(s)) |n| {
                var out: [24]u8 = undefined;
                try testing.expectEqualStrings(s, std.fmt.bufPrint(&out, "{d}", .{n}) catch unreachable);
            } else |_| {}
        }
    }.check, .{});
}
