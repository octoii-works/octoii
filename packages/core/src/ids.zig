//! RFC-0001 identities. The host supplies time and entropy.
const std = @import("std");
const Allocator = std.mem.Allocator;
const json = std.json;
const testing = std.testing;

pub const ThreadId = enum(u128) {
    _,

    pub fn init(unix_ms: u48, random: u74) ThreadId {
        const rand_a: u12 = @intCast(random >> 62);
        const rand_b: u62 = @truncate(random);
        const bits = (@as(u128, unix_ms) << 80) | (7 << 76) |
            (@as(u128, rand_a) << 64) | (2 << 62) | rand_b;
        return @fromBackingInt(bits);
    }

    pub fn timestamp(self: ThreadId) u48 {
        return @intCast(@backingInt(self) >> 80);
    }

    pub fn hex(self: ThreadId) [32]u8 {
        var bytes: [16]u8 = undefined;
        std.mem.writeInt(u128, &bytes, @backingInt(self), .big);
        return std.fmt.bytesToHex(bytes, .lower);
    }

    pub fn parse(text: []const u8) error{InvalidThreadId}!ThreadId {
        if (text.len != 32 or text[12] != '7' or
            std.mem.findScalar(u8, "89ab", text[16]) == null) return error.InvalidThreadId;
        for (text) |c| if (!std.ascii.isHex(c) or std.ascii.isUpper(c)) return error.InvalidThreadId;
        return @fromBackingInt(std.fmt.parseInt(u128, text, 16) catch return error.InvalidThreadId);
    }

    pub fn jsonStringify(self: ThreadId, out: *json.Stringify) json.Stringify.Error!void {
        try out.write(&self.hex());
    }

    pub fn jsonParse(_: Allocator, source: anytype, _: json.ParseOptions) json.ParseError(@TypeOf(source.*))!ThreadId {
        const token = try source.next();
        if (token != .string) return error.UnexpectedToken;
        return parse(token.string) catch error.UnexpectedToken;
    }

    pub fn jsonParseFromValue(_: Allocator, value: json.Value, _: json.ParseOptions) json.ParseFromValueError!ThreadId {
        if (value != .string) return error.UnexpectedToken;
        return parse(value.string) catch error.UnexpectedToken;
    }
};

pub const RequestId = []const u8;
pub const EntryId = Id(.entry);
pub const CallId = Id(.call);

fn Id(comptime kind: enum { entry, call }) type {
    return enum(u64) {
        _,
        const Self = @This();
        pub const domain = kind;

        pub fn parse(text: []const u8) error{InvalidId}!Self {
            if (text.len == 0 or text.len > 20 or text[0] == '0') return error.InvalidId;
            for (text) |c| if (!std.ascii.isDigit(c)) return error.InvalidId;
            return @fromBackingInt(std.fmt.parseInt(u64, text, 10) catch return error.InvalidId);
        }

        pub fn jsonStringify(self: Self, out: *json.Stringify) json.Stringify.Error!void {
            var buf: [20]u8 = undefined;
            try out.write(std.fmt.bufPrint(&buf, "{d}", .{@backingInt(self)}) catch unreachable);
        }

        pub fn jsonParse(_: Allocator, source: anytype, _: json.ParseOptions) json.ParseError(@TypeOf(source.*))!Self {
            const token = try source.next();
            if (token != .string) return error.UnexpectedToken;
            return parse(token.string) catch error.UnexpectedToken;
        }

        pub fn jsonParseFromValue(_: Allocator, value: json.Value, _: json.ParseOptions) json.ParseFromValueError!Self {
            if (value != .string) return error.UnexpectedToken;
            return parse(value.string) catch error.UnexpectedToken;
        }
    };
}

/// One high-water mark for all entries and calls, including nested calls.
pub const IdSequence = struct {
    next: u64 = 1,

    pub fn take(self: *IdSequence, comptime T: type) error{ InvalidNextId, IdExhausted }!T {
        if (T != EntryId and T != CallId) @compileError("Expected EntryId or CallId");
        const value = self.next;
        if (value == 0) return error.InvalidNextId;
        self.next = std.math.add(u64, value, 1) catch return error.IdExhausted;
        return @fromBackingInt(value);
    }
};

pub const Ticket = struct {
    id: CallId,
    attempt: u32 = 1,

    pub fn retry(self: Ticket) error{ InvalidAttempt, AttemptExhausted }!Ticket {
        if (self.attempt == 0) return error.InvalidAttempt;
        return .{ .id = self.id, .attempt = std.math.add(u32, self.attempt, 1) catch return error.AttemptExhausted };
    }
};

test "UUIDv7 host inputs occupy exactly the timestamp and random fields" {
    const id = ThreadId.init(0x019b8a120000, 1);
    try testing.expectEqual(0x019b8a120000, id.timestamp());
    try testing.expectEqualStrings("019b8a12000070008000000000000001", &id.hex());
    try testing.expectEqualStrings("ffffffffffff7fffbfffffffffffffff", &ThreadId.init(std.math.maxInt(u48), std.math.maxInt(u74)).hex());
    const wire = try json.Stringify.valueAlloc(testing.allocator, id, .{});
    defer testing.allocator.free(wire);
    const decoded = try json.parseFromSlice(ThreadId, testing.allocator, wire, .{});
    defer decoded.deinit();
    try testing.expectEqual(id, decoded.value);
    for ([_][]const u8{ "", "019b8a12000040008000000000000001", "019b8a1200007000c000000000000001", "019B8a12000070008000000000000001", "019b8a1200007000800000000000000_" }) |bad|
        try testing.expectError(error.InvalidThreadId, ThreadId.parse(bad));
}

test "entry and call identities share nextId, retries keep their call" {
    try testing.expect(EntryId != CallId);
    var ids: IdSequence = .{};
    try testing.expectEqual(1, @backingInt(try ids.take(EntryId)));
    const ticket: Ticket = .{ .id = try ids.take(CallId) };
    try testing.expectEqual(2, @backingInt(ticket.id));
    const again = try ticket.retry();
    try testing.expectEqual(ticket.id, again.id);
    try testing.expectEqual(2, again.attempt);
    var restored: IdSequence = .{ .next = ids.next };
    try testing.expectEqual(3, @backingInt(try restored.take(EntryId)));
    try testing.expectError(error.AttemptExhausted, (Ticket{ .id = ticket.id, .attempt = std.math.maxInt(u32) }).retry());
    try testing.expectError(error.InvalidAttempt, (Ticket{ .id = ticket.id, .attempt = 0 }).retry());
    ids.next = std.math.maxInt(u64);
    try testing.expectError(error.IdExhausted, ids.take(CallId));
    try testing.expectEqual(std.math.maxInt(u64), ids.next);
    ids.next = 0;
    try testing.expectError(error.InvalidNextId, ids.take(EntryId));
}

test "decimal JSON strings preserve integers above the JavaScript safe range" {
    const value = try EntryId.parse("18446744073709551615");
    const wire = try json.Stringify.valueAlloc(testing.allocator, value, .{});
    defer testing.allocator.free(wire);
    try testing.expectEqualStrings("\"18446744073709551615\"", wire);
    const parsed = try json.parseFromSlice(EntryId, testing.allocator, wire, .{});
    defer parsed.deinit();
    try testing.expectEqual(value, parsed.value);
    try testing.expectError(error.UnexpectedToken, json.parseFromSlice(CallId, testing.allocator, "1", .{}));
    for ([_][]const u8{ "", "0", "01", "-1", "+1", "1_0", "18446744073709551616" }) |bad|
        try testing.expectError(error.InvalidId, CallId.parse(bad));
}

test "fuzz canonical thread and local identifiers" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var buf: [48]u8 = undefined;
            const s = buf[0..smith.slice(&buf)];
            if (ThreadId.parse(s)) |id| try testing.expectEqualStrings(s, &id.hex()) else |_| {}
            if (EntryId.parse(s)) |id| {
                var out: [20]u8 = undefined;
                try testing.expectEqualStrings(s, try std.fmt.bufPrint(&out, "{d}", .{@backingInt(id)}));
            } else |_| {}
        }
    }.check, .{});
}
