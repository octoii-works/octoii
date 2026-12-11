//! Deterministic RFC 8949 §4.2 CBOR codec (zero external dependencies, pure functions).
//!
//! Features:
//! - Major Types 0 (u64), 1 (negative i64), 2 (bytes), 3 (UTF-8 text), 4 (array), 5 (map),
//!   and 7 (false, true, null, f16/f32/f64 decoded to f64; shortest lossless float encoded).
//! - Always emits shortest fixed-length integer/length headers (never indefinite-length).
//! - DOM `Value` + `canonicalize` + `encodeCanonical` (RFC 8949 §4.2.1 bytewise lexicographic
//!   key order over deterministically encoded keys).
//! - Bounded decoder (`max_depth`, `max_elements`, `max_bytes`, pre-allocation byte bounds)
//!   plus streaming `Encoder` and `Decoder` primitives for zero-DOM struct codecs.

const std = @import("std");

pub const default_max_depth: usize = 32;
pub const default_max_elements: usize = 4096;
pub const default_max_bytes: usize = 4 * 1024 * 1024;

pub const Error = error{
    UnexpectedEof,
    TrailingBytes,
    IndefiniteLengthUnsupported,
    ReservedAdditionalInfo,
    UnsupportedMajorType,
    UnsupportedSimpleValue,
    IntegerOverflow,
    InvalidNegativeInteger,
    InvalidUtf8,
    MaxDepthExceeded,
    TooManyElements,
    InputTooLarge,
    LengthTooLarge,
    DuplicateMapKey,
    TypeMismatch,
    UnexpectedMapLength,
    UnexpectedArrayLength,
    OutOfMemory,
};

pub const EncodeError = std.Io.Writer.Error || error{
    InvalidNegativeInteger,
    InvalidUtf8,
    MaxDepthExceeded,
    DuplicateMapKey,
    OutOfMemory,
};

pub const DecodeOptions = struct {
    max_depth: usize = default_max_depth,
    max_elements: usize = default_max_elements,
    max_bytes: usize = default_max_bytes,
    reject_duplicate_keys: bool = false,
};

pub const Entry = struct {
    key: Value,
    value: Value,
};

pub const Value = union(enum) {
    uint: u64,
    nint: i64,
    bytes: []const u8,
    text: []const u8,
    array: []const Value,
    map: []const Entry,
    bool: bool,
    null,
    float: f64,

    pub fn fromInt(v: i64) Value {
        if (v >= 0) {
            return .{ .uint = @intCast(v) };
        }
        return .{ .nint = v };
    }

    pub fn get(self: Value, key_text: []const u8) ?Value {
        if (self != .map) return null;
        for (self.map) |entry| {
            if (entry.key == .text and std.mem.eql(u8, entry.key.text, key_text)) {
                return entry.value;
            }
        }
        return null;
    }

    pub fn eql(a: Value, b: Value) bool {
        if (@as(std.meta.Tag(Value), a) != @as(std.meta.Tag(Value), b)) return false;
        return switch (a) {
            .uint => |v| v == b.uint,
            .nint => |v| v == b.nint,
            .bytes => |v| std.mem.eql(u8, v, b.bytes),
            .text => |v| std.mem.eql(u8, v, b.text),
            .bool => |v| v == b.bool,
            .null => true,
            .float => |v| @as(u64, @bitCast(v)) == @as(u64, @bitCast(b.float)),
            .array => |arr_a| {
                const arr_b = b.array;
                if (arr_a.len != arr_b.len) return false;
                for (arr_a, arr_b) |item_a, item_b| {
                    if (!item_a.eql(item_b)) return false;
                }
                return true;
            },
            .map => |map_a| {
                const map_b = b.map;
                if (map_a.len != map_b.len) return false;
                for (map_a, map_b) |entry_a, entry_b| {
                    if (!entry_a.key.eql(entry_b.key)) return false;
                    if (!entry_a.value.eql(entry_b.value)) return false;
                }
                return true;
            },
        };
    }
};

pub const Parsed = struct {
    arena: std.heap.ArenaAllocator,
    value: Value,
    bytes_read: usize,

    pub fn deinit(self: *Parsed) void {
        self.arena.deinit();
    }
};

pub const DecodedLeaky = struct {
    value: Value,
    bytes_read: usize,
};

pub const MajorType = enum(u3) {
    uint = 0,
    nint = 1,
    bytes = 2,
    text = 3,
    array = 4,
    map = 5,
    tag = 6,
    other = 7,
};

/// Compile-time check that a static slice of ASCII/UTF-8 map keys is strictly sorted
/// according to RFC 8949 §4.2.1 bytewise lexicographic order of encoded CBOR keys.
pub fn comptimeAssertCanonicalKeys(comptime keys: []const []const u8) void {
    comptime {
        for (keys, 0..) |key, i| {
            if (!std.unicode.utf8ValidateSlice(key)) {
                @compileError("CBOR map key must be valid UTF-8");
            }
            if (i > 0) {
                const prev = keys[i - 1];
                if (cborTextKeyOrder(prev, key) != .lt) {
                    @compileError("CBOR map keys are not in strict RFC 8949 §4.2.1 canonical order");
                }
            }
        }
    }
}

fn cborTextKeyOrder(comptime a: []const u8, comptime b: []const u8) std.math.Order {
    const len_ord = std.math.order(a.len, b.len);
    if (len_ord != .eq) return len_ord;
    return std.mem.order(u8, a, b);
}

/// Streaming RFC 8949 §4.2 deterministic CBOR encoder writing into `*std.Io.Writer`.
pub const Encoder = struct {
    w: *std.Io.Writer,

    pub fn init(w: *std.Io.Writer) Encoder {
        return .{ .w = w };
    }

    pub fn writeHeader(self: *Encoder, major: MajorType, arg: u64) std.Io.Writer.Error!void {
        const prefix: u8 = @as(u8, @intCast(@backingInt(major))) << 5;
        if (arg < 24) {
            try self.w.writeByte(prefix | @as(u8, @intCast(arg)));
        } else if (arg <= std.math.maxInt(u8)) {
            try self.w.writeAll(&.{ prefix | 24, @intCast(arg) });
        } else if (arg <= std.math.maxInt(u16)) {
            var buf: [3]u8 = undefined;
            buf[0] = prefix | 25;
            std.mem.writeInt(u16, buf[1..3], @intCast(arg), .big);
            try self.w.writeAll(&buf);
        } else if (arg <= std.math.maxInt(u32)) {
            var buf: [5]u8 = undefined;
            buf[0] = prefix | 26;
            std.mem.writeInt(u32, buf[1..5], @intCast(arg), .big);
            try self.w.writeAll(&buf);
        } else {
            var buf: [9]u8 = undefined;
            buf[0] = prefix | 27;
            std.mem.writeInt(u64, buf[1..9], arg, .big);
            try self.w.writeAll(&buf);
        }
    }

    pub fn writeUint(self: *Encoder, v: u64) std.Io.Writer.Error!void {
        try self.writeHeader(.uint, v);
    }

    pub fn writeNint(self: *Encoder, v: i64) EncodeError!void {
        if (v >= 0) return error.InvalidNegativeInteger;
        const mag: u64 = @bitCast(~v);
        try self.writeHeader(.nint, mag);
    }

    pub fn writeInt(self: *Encoder, v: i64) std.Io.Writer.Error!void {
        if (v >= 0) {
            try self.writeUint(@intCast(v));
        } else {
            const mag: u64 = @bitCast(~v);
            try self.writeHeader(.nint, mag);
        }
    }

    pub fn writeBool(self: *Encoder, v: bool) std.Io.Writer.Error!void {
        try self.w.writeByte(if (v) 0xf5 else 0xf4);
    }

    pub fn writeNull(self: *Encoder) std.Io.Writer.Error!void {
        try self.w.writeByte(0xf6);
    }

    /// Encodes IEEE 754 float in RFC 8949 §4.2.1 shortest lossless representation (`f16` -> `f32` -> `f64`).
    pub fn writeFloat(self: *Encoder, v: f64) std.Io.Writer.Error!void {
        if (std.math.isNan(v)) {
            try self.w.writeAll(&.{ 0xf9, 0x7e, 0x00 });
            return;
        }
        const target_bits: u64 = @bitCast(v);
        const h: f16 = @floatCast(v);
        if (@as(u64, @bitCast(@as(f64, h))) == target_bits) {
            var buf: [3]u8 = undefined;
            buf[0] = 0xf9;
            std.mem.writeInt(u16, buf[1..3], @bitCast(h), .big);
            try self.w.writeAll(&buf);
            return;
        }
        const f: f32 = @floatCast(v);
        if (@as(u64, @bitCast(@as(f64, f))) == target_bits) {
            var buf: [5]u8 = undefined;
            buf[0] = 0xfa;
            std.mem.writeInt(u32, buf[1..5], @bitCast(f), .big);
            try self.w.writeAll(&buf);
            return;
        }
        var buf: [9]u8 = undefined;
        buf[0] = 0xfb;
        std.mem.writeInt(u64, buf[1..9], target_bits, .big);
        try self.w.writeAll(&buf);
    }

    pub fn writeBytes(self: *Encoder, bytes: []const u8) std.Io.Writer.Error!void {
        try self.writeHeader(.bytes, bytes.len);
        try self.w.writeAll(bytes);
    }

    pub fn writeText(self: *Encoder, text: []const u8) EncodeError!void {
        if (!std.unicode.utf8ValidateSlice(text)) return error.InvalidUtf8;
        try self.writeHeader(.text, text.len);
        try self.w.writeAll(text);
    }

    pub fn writeArrayHeader(self: *Encoder, len: usize) std.Io.Writer.Error!void {
        try self.writeHeader(.array, len);
    }

    pub fn writeMapHeader(self: *Encoder, len: usize) std.Io.Writer.Error!void {
        try self.writeHeader(.map, len);
    }

    pub fn writeOptionalText(self: *Encoder, maybe: ?[]const u8) EncodeError!void {
        if (maybe) |s| {
            try self.writeText(s);
        } else {
            try self.writeNull();
        }
    }

    pub fn writeOptionalUint(self: *Encoder, maybe: ?u64) std.Io.Writer.Error!void {
        if (maybe) |u| {
            try self.writeUint(u);
        } else {
            try self.writeNull();
        }
    }

    pub fn writeValue(self: *Encoder, value: Value, max_depth: usize) EncodeError!void {
        try self.writeValueAtDepth(value, 0, max_depth);
    }

    fn writeValueAtDepth(self: *Encoder, value: Value, depth: usize, max_depth: usize) EncodeError!void {
        switch (value) {
            .uint => |v| try self.writeUint(v),
            .nint => |v| try self.writeNint(v),
            .bytes => |v| try self.writeBytes(v),
            .text => |v| try self.writeText(v),
            .bool => |v| try self.writeBool(v),
            .null => try self.writeNull(),
            .float => |v| try self.writeFloat(v),
            .array => |items| {
                if (depth >= max_depth) return error.MaxDepthExceeded;
                try self.writeArrayHeader(items.len);
                for (items) |item| {
                    try self.writeValueAtDepth(item, depth + 1, max_depth);
                }
            },
            .map => |entries| {
                if (depth >= max_depth) return error.MaxDepthExceeded;
                try self.writeMapHeader(entries.len);
                for (entries) |entry| {
                    try self.writeValueAtDepth(entry.key, depth + 1, max_depth);
                    try self.writeValueAtDepth(entry.value, depth + 1, max_depth);
                }
            },
        }
    }
};

pub fn writeValue(w: *std.Io.Writer, value: Value) EncodeError!void {
    var enc: Encoder = .init(w);
    try enc.writeValue(value, default_max_depth * 2);
}

pub fn encodeAlloc(gpa: std.mem.Allocator, value: Value) EncodeError![]u8 {
    var aw: std.Io.Writer.Allocating = .init(gpa);
    errdefer aw.deinit();
    try writeValue(&aw.writer, value);
    return try aw.toOwnedSlice();
}

const KeyedEntry = struct {
    key_bytes: []const u8,
    entry: Entry,

    fn lessThan(_: void, a: KeyedEntry, b: KeyedEntry) bool {
        return std.mem.order(u8, a.key_bytes, b.key_bytes) == .lt;
    }
};

/// Recursively canonicalizes `value` into `arena`, sorting every CBOR map in RFC 8949 §4.2.1
/// bytewise lexicographic order of the deterministically encoded keys and rejecting duplicate keys.
pub fn canonicalize(arena: std.mem.Allocator, value: Value) EncodeError!Value {
    return try canonicalizeAtDepth(arena, value, 0, default_max_depth * 2);
}

fn canonicalizeAtDepth(
    arena: std.mem.Allocator,
    value: Value,
    depth: usize,
    max_depth: usize,
) EncodeError!Value {
    switch (value) {
        .uint, .bytes, .bool, .null => return value,
        .nint => |v| {
            if (v >= 0) return error.InvalidNegativeInteger;
            return value;
        },
        .text => |s| {
            if (!std.unicode.utf8ValidateSlice(s)) return error.InvalidUtf8;
            return value;
        },
        .float => |v| {
            if (std.math.isNan(v)) {
                return .{ .float = std.math.nan(f64) };
            }
            return value;
        },
        .array => |items| {
            if (depth >= max_depth) return error.MaxDepthExceeded;
            const out = try arena.alloc(Value, items.len);
            for (items, 0..) |item, i| {
                out[i] = try canonicalizeAtDepth(arena, item, depth + 1, max_depth);
            }
            return .{ .array = out };
        },
        .map => |entries| {
            if (depth >= max_depth) return error.MaxDepthExceeded;
            const keyed = try arena.alloc(KeyedEntry, entries.len);
            for (entries, 0..) |entry, i| {
                const canon_key = try canonicalizeAtDepth(arena, entry.key, depth + 1, max_depth);
                const canon_val = try canonicalizeAtDepth(arena, entry.value, depth + 1, max_depth);
                var aw: std.Io.Writer.Allocating = .init(arena);
                var enc: Encoder = .init(&aw.writer);
                try enc.writeValue(canon_key, max_depth);
                keyed[i] = .{
                    .key_bytes = try aw.toOwnedSlice(),
                    .entry = .{ .key = canon_key, .value = canon_val },
                };
            }
            std.sort.block(KeyedEntry, keyed, {}, KeyedEntry.lessThan);
            const sorted = try arena.alloc(Entry, entries.len);
            for (keyed, 0..) |item, i| {
                if (i > 0 and std.mem.eql(u8, keyed[i - 1].key_bytes, item.key_bytes)) {
                    return error.DuplicateMapKey;
                }
                sorted[i] = item.entry;
            }
            return .{ .map = sorted };
        },
    }
}

pub fn writeCanonical(gpa: std.mem.Allocator, w: *std.Io.Writer, value: Value) EncodeError!void {
    var tmp_arena: std.heap.ArenaAllocator = .init(gpa);
    defer tmp_arena.deinit();
    const canon = try canonicalize(tmp_arena.allocator(), value);
    try writeValue(w, canon);
}

pub fn encodeCanonical(gpa: std.mem.Allocator, value: Value) EncodeError![]u8 {
    var aw: std.Io.Writer.Allocating = .init(gpa);
    errdefer aw.deinit();
    try writeCanonical(gpa, &aw.writer, value);
    return try aw.toOwnedSlice();
}

pub const Header = union(enum) {
    uint: u64,
    nint: i64,
    bytes: usize,
    text: usize,
    array: usize,
    map: usize,
    bool: bool,
    null,
    float: f64,
};

/// Bounded streaming CBOR decoder over an immutable byte slice.
pub const Decoder = struct {
    input: []const u8,
    pos: usize = 0,
    opts: DecodeOptions = .{},
    elements_used: usize = 0,

    pub fn init(input: []const u8, opts: DecodeOptions) Error!Decoder {
        if (input.len > opts.max_bytes) return error.InputTooLarge;
        return .{
            .input = input,
            .pos = 0,
            .opts = opts,
            .elements_used = 0,
        };
    }

    pub fn remaining(self: *const Decoder) usize {
        return self.input.len - self.pos;
    }

    pub fn expectEnd(self: *const Decoder) Error!void {
        if (self.pos != self.input.len) return error.TrailingBytes;
    }

    fn takeByte(self: *Decoder) Error!u8 {
        if (self.pos >= self.input.len) return error.UnexpectedEof;
        const b = self.input[self.pos];
        self.pos += 1;
        return b;
    }

    fn takeSlice(self: *Decoder, n: usize) Error![]const u8 {
        if (n > self.remaining()) return error.UnexpectedEof;
        const slice = self.input[self.pos .. self.pos + n];
        self.pos += n;
        return slice;
    }

    fn readArg(self: *Decoder, ai: u5) Error!u64 {
        return switch (ai) {
            0...23 => ai,
            24 => try self.takeByte(),
            25 => std.mem.readInt(u16, (try self.takeSlice(2))[0..2], .big),
            26 => std.mem.readInt(u32, (try self.takeSlice(4))[0..4], .big),
            27 => std.mem.readInt(u64, (try self.takeSlice(8))[0..8], .big),
            28...30 => error.ReservedAdditionalInfo,
            31 => error.IndefiniteLengthUnsupported,
        };
    }

    pub fn readHeader(self: *Decoder) Error!Header {
        const first = try self.takeByte();
        const major_raw: u3 = @intCast(first >> 5);
        const ai: u5 = @intCast(first & 0x1f);
        const major: MajorType = @fromBackingInt(major_raw);

        switch (major) {
            .uint => return .{ .uint = try self.readArg(ai) },
            .nint => {
                const mag = try self.readArg(ai);
                if (mag > @as(u64, std.math.maxInt(i64))) return error.IntegerOverflow;
                const val: i64 = ~@as(i64, @bitCast(mag));
                return .{ .nint = val };
            },
            .bytes => {
                const len = std.math.cast(usize, try self.readArg(ai)) orelse return error.LengthTooLarge;
                if (len > self.remaining()) return error.UnexpectedEof;
                return .{ .bytes = len };
            },
            .text => {
                const len = std.math.cast(usize, try self.readArg(ai)) orelse return error.LengthTooLarge;
                if (len > self.remaining()) return error.UnexpectedEof;
                return .{ .text = len };
            },
            .array => {
                const len = std.math.cast(usize, try self.readArg(ai)) orelse return error.LengthTooLarge;
                return .{ .array = len };
            },
            .map => {
                const len = std.math.cast(usize, try self.readArg(ai)) orelse return error.LengthTooLarge;
                return .{ .map = len };
            },
            .tag => return error.UnsupportedMajorType,
            .other => {
                return switch (ai) {
                    20 => .{ .bool = false },
                    21 => .{ .bool = true },
                    22 => .null,
                    25 => {
                        const raw = std.mem.readInt(u16, (try self.takeSlice(2))[0..2], .big);
                        const h: f16 = @bitCast(raw);
                        return .{ .float = @floatCast(h) };
                    },
                    26 => {
                        const raw = std.mem.readInt(u32, (try self.takeSlice(4))[0..4], .big);
                        const f: f32 = @bitCast(raw);
                        return .{ .float = @floatCast(f) };
                    },
                    27 => {
                        const raw = std.mem.readInt(u64, (try self.takeSlice(8))[0..8], .big);
                        return .{ .float = @bitCast(raw) };
                    },
                    28...30 => error.ReservedAdditionalInfo,
                    31 => error.IndefiniteLengthUnsupported,
                    else => error.UnsupportedSimpleValue,
                };
            },
        }
    }

    pub fn peekIsNull(self: *const Decoder) Error!bool {
        if (self.pos >= self.input.len) return error.UnexpectedEof;
        return self.input[self.pos] == 0xf6;
    }

    pub fn readUint(self: *Decoder) Error!u64 {
        const h = try self.readHeader();
        return switch (h) {
            .uint => |v| v,
            else => error.TypeMismatch,
        };
    }

    pub fn readU8(self: *Decoder) Error!u8 {
        const v = try self.readUint();
        return std.math.cast(u8, v) orelse error.IntegerOverflow;
    }

    pub fn readU16(self: *Decoder) Error!u16 {
        const v = try self.readUint();
        return std.math.cast(u16, v) orelse error.IntegerOverflow;
    }

    pub fn readU32(self: *Decoder) Error!u32 {
        const v = try self.readUint();
        return std.math.cast(u32, v) orelse error.IntegerOverflow;
    }

    pub fn readInt(self: *Decoder) Error!i64 {
        const h = try self.readHeader();
        return switch (h) {
            .uint => |v| std.math.cast(i64, v) orelse error.IntegerOverflow,
            .nint => |v| v,
            else => error.TypeMismatch,
        };
    }

    pub fn readBool(self: *Decoder) Error!bool {
        const h = try self.readHeader();
        return switch (h) {
            .bool => |v| v,
            else => error.TypeMismatch,
        };
    }

    pub fn readNull(self: *Decoder) Error!void {
        const h = try self.readHeader();
        if (h != .null) return error.TypeMismatch;
    }

    pub fn readBytes(self: *Decoder) Error![]const u8 {
        const h = try self.readHeader();
        return switch (h) {
            .bytes => |len| try self.takeSlice(len),
            else => error.TypeMismatch,
        };
    }

    pub fn readText(self: *Decoder) Error![]const u8 {
        const h = try self.readHeader();
        return switch (h) {
            .text => |len| {
                const slice = try self.takeSlice(len);
                if (!std.unicode.utf8ValidateSlice(slice)) return error.InvalidUtf8;
                return slice;
            },
            else => error.TypeMismatch,
        };
    }

    pub fn readArrayLen(self: *Decoder) Error!usize {
        const h = try self.readHeader();
        return switch (h) {
            .array => |len| {
                if (len > self.remaining()) return error.UnexpectedEof;
                return len;
            },
            else => error.TypeMismatch,
        };
    }

    pub fn readMapLen(self: *Decoder) Error!usize {
        const h = try self.readHeader();
        return switch (h) {
            .map => |len| {
                if (len > self.remaining() / 2) return error.UnexpectedEof;
                return len;
            },
            else => error.TypeMismatch,
        };
    }

    pub fn readOptionalText(self: *Decoder) Error!?[]const u8 {
        if (try self.peekIsNull()) {
            _ = try self.takeByte();
            return null;
        }
        return try self.readText();
    }

    pub fn readOptionalUint(self: *Decoder) Error!?u64 {
        if (try self.peekIsNull()) {
            _ = try self.takeByte();
            return null;
        }
        return try self.readUint();
    }

    pub fn skipValue(self: *Decoder, depth: usize) Error!void {
        if (self.elements_used >= self.opts.max_elements) return error.TooManyElements;
        self.elements_used += 1;

        const h = try self.readHeader();
        switch (h) {
            .uint, .nint, .bool, .null, .float => {},
            .bytes => |len| _ = try self.takeSlice(len),
            .text => |len| {
                const slice = try self.takeSlice(len);
                if (!std.unicode.utf8ValidateSlice(slice)) return error.InvalidUtf8;
            },
            .array => |len| {
                if (depth >= self.opts.max_depth) return error.MaxDepthExceeded;
                if (len > self.remaining()) return error.UnexpectedEof;
                for (0..len) |_| {
                    try self.skipValue(depth + 1);
                }
            },
            .map => |len| {
                if (depth >= self.opts.max_depth) return error.MaxDepthExceeded;
                if (len > self.remaining() / 2) return error.UnexpectedEof;
                for (0..len) |_| {
                    try self.skipValue(depth + 1);
                    try self.skipValue(depth + 1);
                }
            },
        }
    }

    pub fn decodeValue(self: *Decoder, arena: std.mem.Allocator) Error!Value {
        return try self.decodeValueAtDepth(arena, 0);
    }

    fn decodeValueAtDepth(self: *Decoder, arena: std.mem.Allocator, depth: usize) Error!Value {
        if (self.elements_used >= self.opts.max_elements) return error.TooManyElements;
        self.elements_used += 1;

        const h = try self.readHeader();
        return switch (h) {
            .uint => |v| .{ .uint = v },
            .nint => |v| .{ .nint = v },
            .bool => |v| .{ .bool = v },
            .null => .null,
            .float => |v| .{ .float = v },
            .bytes => |len| .{ .bytes = try self.takeSlice(len) },
            .text => |len| {
                const slice = try self.takeSlice(len);
                if (!std.unicode.utf8ValidateSlice(slice)) return error.InvalidUtf8;
                return .{ .text = slice };
            },
            .array => |len| {
                if (depth >= self.opts.max_depth) return error.MaxDepthExceeded;
                const avail_elems = self.opts.max_elements - self.elements_used;
                if (len > avail_elems) return error.TooManyElements;
                if (len > self.remaining()) return error.UnexpectedEof;

                const items = try arena.alloc(Value, len);
                for (items) |*slot| {
                    slot.* = try self.decodeValueAtDepth(arena, depth + 1);
                }
                return .{ .array = items };
            },
            .map => |len| {
                if (depth >= self.opts.max_depth) return error.MaxDepthExceeded;
                const avail_elems = self.opts.max_elements - self.elements_used;
                if (len > avail_elems / 2) return error.TooManyElements;
                if (len > self.remaining() / 2) return error.UnexpectedEof;

                const entries = try arena.alloc(Entry, len);
                for (entries) |*slot| {
                    const k = try self.decodeValueAtDepth(arena, depth + 1);
                    const v = try self.decodeValueAtDepth(arena, depth + 1);
                    slot.* = .{ .key = k, .value = v };
                }
                if (self.opts.reject_duplicate_keys and entries.len > 1) {
                    try ensureUniqueKeys(arena, entries);
                }
                return .{ .map = entries };
            },
        };
    }
};

fn ensureUniqueKeys(arena: std.mem.Allocator, entries: []const Entry) Error!void {
    const key_slices = try arena.alloc([]const u8, entries.len);
    for (entries, 0..) |entry, i| {
        var aw: std.Io.Writer.Allocating = .init(arena);
        var enc: Encoder = .init(&aw.writer);
        enc.writeValue(entry.key, default_max_depth * 2) catch |err| switch (err) {
            error.OutOfMemory, error.WriteFailed => return error.OutOfMemory,
            error.MaxDepthExceeded => return error.MaxDepthExceeded,
            error.InvalidUtf8 => return error.InvalidUtf8,
            error.InvalidNegativeInteger => return error.InvalidNegativeInteger,
            error.DuplicateMapKey => return error.DuplicateMapKey,
        };
        key_slices[i] = try aw.toOwnedSlice();
    }
    std.sort.pdq([]const u8, key_slices, {}, struct {
        fn lt(_: void, a: []const u8, b: []const u8) bool {
            return std.mem.order(u8, a, b) == .lt;
        }
    }.lt);
    for (1..key_slices.len) |i| {
        if (std.mem.eql(u8, key_slices[i - 1], key_slices[i])) {
            return error.DuplicateMapKey;
        }
    }
}

pub fn decodeLeaky(arena: std.mem.Allocator, input: []const u8, opts: DecodeOptions) Error!DecodedLeaky {
    var dec: Decoder = try .init(input, opts);
    const val = try dec.decodeValue(arena);
    return .{ .value = val, .bytes_read = dec.pos };
}

pub fn decodeExactLeaky(arena: std.mem.Allocator, input: []const u8, opts: DecodeOptions) Error!Value {
    var dec: Decoder = try .init(input, opts);
    const val = try dec.decodeValue(arena);
    try dec.expectEnd();
    return val;
}

pub fn decode(gpa: std.mem.Allocator, input: []const u8, opts: DecodeOptions) Error!Parsed {
    var arena_state: std.heap.ArenaAllocator = .init(gpa);
    errdefer arena_state.deinit();

    const res = try decodeLeaky(arena_state.allocator(), input, opts);
    return .{
        .arena = arena_state,
        .value = res.value,
        .bytes_read = res.bytes_read,
    };
}

pub fn decodeExact(gpa: std.mem.Allocator, input: []const u8, opts: DecodeOptions) Error!Parsed {
    var arena_state: std.heap.ArenaAllocator = .init(gpa);
    errdefer arena_state.deinit();

    const val = try decodeExactLeaky(arena_state.allocator(), input, opts);
    return .{
        .arena = arena_state,
        .value = val,
        .bytes_read = input.len,
    };
}

// -----------------------------------------------------------------------------
// Unit & Fuzz Tests
// -----------------------------------------------------------------------------

test "cbor RFC 8949 golden vectors for integers, floats, bytes, text, arrays, and maps" {
    const gpa = std.testing.allocator;

    const Vector = struct {
        val: Value,
        hex: []const u8,
    };
    const vectors = [_]Vector{
        .{ .val = .{ .uint = 0 }, .hex = "00" },
        .{ .val = .{ .uint = 23 }, .hex = "17" },
        .{ .val = .{ .uint = 24 }, .hex = "1818" },
        .{ .val = .{ .uint = 255 }, .hex = "18ff" },
        .{ .val = .{ .uint = 256 }, .hex = "190100" },
        .{ .val = .{ .uint = 1000 }, .hex = "1903e8" },
        .{ .val = .{ .uint = 1_000_000 }, .hex = "1a000f4240" },
        .{ .val = .{ .uint = 1_000_000_000_000 }, .hex = "1b000000e8d4a51000" },
        .{ .val = .{ .uint = std.math.maxInt(u64) }, .hex = "1bffffffffffffffff" },
        .{ .val = .{ .nint = -1 }, .hex = "20" },
        .{ .val = .{ .nint = -10 }, .hex = "29" },
        .{ .val = .{ .nint = -100 }, .hex = "3863" },
        .{ .val = .{ .nint = -1000 }, .hex = "3903e7" },
        .{ .val = .{ .nint = std.math.minInt(i64) }, .hex = "3b7fffffffffffffff" },
        .{ .val = .{ .bool = false }, .hex = "f4" },
        .{ .val = .{ .bool = true }, .hex = "f5" },
        .{ .val = .null, .hex = "f6" },
        .{ .val = .{ .float = 0.0 }, .hex = "f90000" },
        .{ .val = .{ .float = -0.0 }, .hex = "f98000" },
        .{ .val = .{ .float = 1.0 }, .hex = "f93c00" },
        .{ .val = .{ .float = 1.5 }, .hex = "f93e00" },
        .{ .val = .{ .float = 100000.0 }, .hex = "fa47c35000" },
        .{ .val = .{ .float = 1.1 }, .hex = "fb3ff199999999999a" },
        .{ .val = .{ .float = std.math.inf(f64) }, .hex = "f97c00" },
        .{ .val = .{ .float = -std.math.inf(f64) }, .hex = "f9fc00" },
        .{ .val = .{ .float = std.math.nan(f64) }, .hex = "f97e00" },
        .{ .val = .{ .bytes = &.{ 1, 2, 3, 4 } }, .hex = "4401020304" },
        .{ .val = .{ .text = "IETF" }, .hex = "6449455446" },
        .{ .val = .{ .array = &.{ .{ .uint = 1 }, .{ .uint = 2 }, .{ .uint = 3 } } }, .hex = "83010203" },
    };

    for (vectors) |vec| {
        const encoded = try encodeCanonical(gpa, vec.val);
        defer gpa.free(encoded);
        const encoded_hex = try std.fmt.allocPrint(gpa, "{x}", .{encoded});
        defer gpa.free(encoded_hex);
        try std.testing.expectEqualStrings(vec.hex, encoded_hex);

        var parsed = try decodeExact(gpa, encoded, .{});
        defer parsed.deinit();
        if (vec.val == .float and std.math.isNan(vec.val.float)) {
            try std.testing.expect(parsed.value == .float and std.math.isNan(parsed.value.float));
        } else {
            try std.testing.expect(vec.val.eql(parsed.value));
        }
    }
}

test "cbor canonicalize sorts maps recursively per RFC 8949 section 4.2.1" {
    const gpa = std.testing.allocator;

    const nested_unsorted: Value = .{
        .map = &.{
            .{ .key = .{ .text = "z" }, .value = .{ .uint = 1 } },
            .{ .key = .{ .text = "aa" }, .value = .{ .uint = 2 } },
            .{
                .key = .{ .text = "b" },
                .value = .{
                    .map = &.{
                        .{ .key = .{ .uint = 100 }, .value = .{ .bool = true } },
                        .{ .key = .{ .uint = 10 }, .value = .{ .bool = false } },
                        .{ .key = .{ .nint = -1 }, .value = .null },
                    },
                },
            },
        },
    };

    const encoded = try encodeCanonical(gpa, nested_unsorted);
    defer gpa.free(encoded);

    // Outer map key order: "b" (0x61 62) < "z" (0x61 7a) < "aa" (0x62 61 61)
    // Inner map key order: 10 (0x0a) < 100 (0x18 64) < -1 (0x20)
    const expected_hex = "a36162a30af41864f520f6617a0162616102";
    const actual_hex = try std.fmt.allocPrint(gpa, "{x}", .{encoded});
    defer gpa.free(actual_hex);
    try std.testing.expectEqualStrings(expected_hex, actual_hex);

    // Duplicate map keys rejected
    const dup_map: Value = .{
        .map = &.{
            .{ .key = .{ .text = "dup" }, .value = .{ .uint = 1 } },
            .{ .key = .{ .text = "dup" }, .value = .{ .uint = 2 } },
        },
    };
    try std.testing.expectError(error.DuplicateMapKey, encodeCanonical(gpa, dup_map));
}

test "cbor decoder enforces limits, rejects indefinite length, truncation, invalid UTF-8, and trailing bytes" {
    const gpa = std.testing.allocator;

    // Indefinite length array / map / bytes / text / break
    for ([_][]const u8{
        &.{ 0x9f, 0xff },
        &.{ 0xbf, 0xff },
        &.{ 0x5f, 0xff },
        &.{ 0x7f, 0xff },
        &.{0xff},
    }) |bad| {
        try std.testing.expectError(error.IndefiniteLengthUnsupported, decodeExact(gpa, bad, .{}));
    }

    // Truncated input & absurd length bomb (2^64-1 elements)
    try std.testing.expectError(error.UnexpectedEof, decodeExact(gpa, &.{}, .{}));
    try std.testing.expectError(error.UnexpectedEof, decodeExact(gpa, &.{ 0x44, 0x01, 0x02 }, .{}));
    try std.testing.expectError(
        error.TooManyElements,
        decodeExact(gpa, &.{ 0x9b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff }, .{}),
    );
    try std.testing.expectError(
        error.UnexpectedEof,
        decodeExact(gpa, &.{ 0x99, 0x01, 0x00, 0x01 }, .{}),
    );

    // Trailing bytes rejected by decodeExact, accepted by decode
    {
        const trailing = [_]u8{ 0x01, 0x02 };
        var parsed = try decode(gpa, &trailing, .{});
        defer parsed.deinit();
        try std.testing.expectEqual(@as(usize, 1), parsed.bytes_read);
        try std.testing.expectEqual(@as(u64, 1), parsed.value.uint);

        try std.testing.expectError(error.TrailingBytes, decodeExact(gpa, &trailing, .{}));
    }

    // Max depth (default 32): 32 nested arrays = ok, 33 nested arrays = MaxDepthExceeded
    var nested_ok: [33]u8 = undefined;
    @memset(nested_ok[0..32], 0x81);
    nested_ok[32] = 0x00;
    {
        var p = try decodeExact(gpa, &nested_ok, .{});
        defer p.deinit();
    }
    var nested_too_deep: [34]u8 = undefined;
    @memset(nested_too_deep[0..33], 0x81);
    nested_too_deep[33] = 0x00;
    try std.testing.expectError(error.MaxDepthExceeded, decodeExact(gpa, &nested_too_deep, .{}));

    // Invalid UTF-8 in text string rejected
    try std.testing.expectError(error.InvalidUtf8, decodeExact(gpa, &.{ 0x62, 0xff, 0xfe }, .{}));

    // Negative integer overflow (< minInt(i64)) rejected
    try std.testing.expectError(
        error.IntegerOverflow,
        decodeExact(gpa, &.{ 0x3b, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00 }, .{}),
    );
}

test "fuzz cbor decoder and canonical roundtrip with std.testing.Smith" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var buf: [2048]u8 = undefined;
            const n = smith.slice(&buf);
            const data = buf[0..n];

            var parsed = decodeExact(gpa, data, .{ .max_depth = 32, .max_elements = 1024 }) catch return;
            defer parsed.deinit();

            const canon_bytes = encodeCanonical(gpa, parsed.value) catch |err| switch (err) {
                error.DuplicateMapKey => return,
                else => return err,
            };
            defer gpa.free(canon_bytes);

            var reparsed = try decodeExact(gpa, canon_bytes, .{
                .max_depth = 32,
                .max_elements = 1024,
                .reject_duplicate_keys = true,
            });
            defer reparsed.deinit();

            const reencoded = try encodeCanonical(gpa, reparsed.value);
            defer gpa.free(reencoded);
            try std.testing.expectEqualSlices(u8, canon_bytes, reencoded);
        }
    }.testOne, .{});
}

pub const serde = @import("serde.zig");

test {
    std.testing.refAllDecls(serde);
}
