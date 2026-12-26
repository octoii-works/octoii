//! Deterministic, schema-bound State codec. Struct field order and enum tags
//! belong to the format version. No maps, indefinite lengths or native pointers.
const std = @import("std");
const Allocator = std.mem.Allocator;
const limit = 9 * 1024 * 1024;

const Encoder = struct {
    gpa: Allocator,
    out: std.ArrayList(u8) = .empty,

    fn raw(self: *Encoder, data: []const u8) !void {
        if (data.len > limit - self.out.items.len) return error.CheckpointTooLarge;
        try self.out.appendSlice(self.gpa, data);
    }

    fn head(self: *Encoder, major: u8, n: u64) !void {
        if (n < 24) return self.raw(&.{major | @as(u8, @intCast(n))});
        inline for (.{ u8, u16, u32, u64 }, 0..) |T, i| {
            if (n <= std.math.maxInt(T)) {
                var buf: [1 + @sizeOf(T)]u8 = undefined;
                buf[0] = major | @as(u8, 24 + i);
                std.mem.writeInt(T, buf[1..], @intCast(n), .big);
                return self.raw(&buf);
            }
        }
    }

    fn write(self: *Encoder, value: anytype) !void {
        switch (@typeInfo(@TypeOf(value))) {
            .bool => try self.raw(&.{if (value) 0xf5 else 0xf4}),
            .void => try self.raw(&.{0xf6}),
            .int => try self.head(0, value),
            .@"enum" => try self.head(0, @backingInt(value)),
            .optional => if (value) |v| try self.write(v) else try self.raw(&.{0xf6}),
            .@"struct" => |s| {
                try self.head(0x80, s.field_names.len);
                inline for (s.field_names) |name| try self.write(@field(value, name));
            },
            .@"union" => {
                try self.head(0x80, 2);
                try self.write(std.meta.activeTag(value));
                switch (value) {
                    inline else => |v| try self.write(v),
                }
            },
            .array => {
                try self.head(0x40, value.len);
                try self.raw(&value);
            },
            .pointer => |p| {
                if (p.size != .slice) @compileError("State pointers must be slices");
                if (p.child == u8) {
                    try self.head(0x40, value.len);
                    try self.raw(value);
                } else {
                    if (value.len > 65536) return error.CheckpointTooLarge;
                    try self.head(0x80, value.len);
                    for (value) |v| try self.write(v);
                }
            },
            else => @compileError(@typeName(@TypeOf(value))),
        }
    }
};

pub fn encode(gpa: Allocator, value: anytype) ![]u8 {
    var writer: Encoder = .{ .gpa = gpa };
    errdefer writer.out.deinit(gpa);
    try writer.write(value);
    return writer.out.toOwnedSlice(gpa);
}

const Decoder = struct {
    arena: Allocator,
    bytes: []const u8,
    budget: usize = 4 * limit,

    fn take(self: *Decoder, n: usize) ![]const u8 {
        if (n > self.bytes.len) return error.Corrupt;
        const result = self.bytes[0..n];
        self.bytes = self.bytes[n..];
        return result;
    }

    fn head(self: *Decoder, major: u8) !u64 {
        const b = (try self.take(1))[0];
        if (b & 0xe0 != major) return error.Corrupt;
        const n = b & 31;
        if (n < 24) return n;
        if (n > 27) return error.Corrupt;
        const size = @as(usize, 1) << @intCast(n - 24);
        var v: u64 = 0;
        for (try self.take(size)) |byte| v = (v << 8) | byte;
        if (v < 24 or (size > 1 and v >> @intCast(size * 4) == 0)) return error.Corrupt;
        return v;
    }

    fn read(self: *Decoder, comptime T: type) !T {
        switch (@typeInfo(T)) {
            .bool => return switch ((try self.take(1))[0]) {
                0xf4 => false,
                0xf5 => true,
                else => error.Corrupt,
            },
            .void => if ((try self.take(1))[0] != 0xf6) return error.Corrupt,
            .int => return std.math.cast(T, try self.head(0)) orelse error.Corrupt,
            .@"enum" => return std.enums.fromInt(T, try self.head(0)) orelse error.Corrupt,
            .optional => |o| {
                if (self.bytes.len != 0 and self.bytes[0] == 0xf6) {
                    self.bytes = self.bytes[1..];
                    return null;
                }
                return try self.read(o.child);
            },
            .@"struct" => |s| {
                if (try self.head(0x80) != s.field_names.len) return error.Corrupt;
                var result: T = undefined;
                inline for (s.field_names, s.field_types) |name, F| @field(result, name) = try self.read(F);
                return result;
            },
            .@"union" => |u| {
                if (try self.head(0x80) != 2) return error.Corrupt;
                const tag = try self.read(std.meta.Tag(T));
                inline for (u.field_names, u.field_types) |name, F| if (tag == @field(std.meta.Tag(T), name)) return @unionInit(T, name, try self.read(F));
                return error.Corrupt;
            },
            .array => |a| {
                if (try self.head(0x40) != a.len) return error.Corrupt;
                return (try self.take(a.len))[0..a.len].*;
            },
            .pointer => |p| {
                const n = std.math.cast(usize, try self.head(if (p.child == u8) 0x40 else 0x80)) orelse return error.Corrupt;
                if (n > self.bytes.len or (p.child != u8 and n > 65536) or n > self.budget / @sizeOf(p.child)) return error.Corrupt;
                self.budget -= n * @sizeOf(p.child);
                if (p.child == u8) return self.arena.dupe(u8, try self.take(n));
                const items = try self.arena.alloc(p.child, n);
                for (items) |*item| item.* = try self.read(p.child);
                return items;
            },
            else => @compileError(@typeName(T)),
        }
    }
};

/// Returned slices are owned by arena, including when the source is temporary.
pub fn decode(comptime T: type, arena: Allocator, bytes: []const u8) !T {
    if (bytes.len > limit) return error.Corrupt;
    var reader: Decoder = .{ .arena = arena, .bytes = bytes };
    const value = try reader.read(T);
    if (reader.bytes.len != 0) return error.Corrupt;
    return value;
}

test "schema tuple, shortest integers, bounded strings and enum tags" {
    const T = struct { v: u64, flag: bool, text: []const u8, tag: enum { a, b } };
    const t = std.testing;
    const bytes = try encode(t.allocator, T{ .v = 256, .flag = true, .text = "ok", .tag = .b });
    defer t.allocator.free(bytes);
    try t.expectEqualSlices(u8, "\x84\x19\x01\x00\xf5\x42ok\x01", bytes);
    var a = std.heap.ArenaAllocator.init(t.allocator);
    defer a.deinit();
    try t.expectEqualStrings("ok", (try decode(T, a.allocator(), bytes)).text);
    for (0..bytes.len) |n| try t.expectError(error.Corrupt, decode(T, a.allocator(), bytes[0..n]));
    try t.expectError(error.Corrupt, decode(u64, a.allocator(), "\x18\x01"));
    bytes[bytes.len - 1] = 2;
    try t.expectError(error.Corrupt, decode(T, a.allocator(), bytes));
}
