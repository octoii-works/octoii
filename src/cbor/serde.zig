//! Deterministic comptime CBOR reflection codec layered over `src/cbor/cbor.zig`.
//!
//! Uses Zig 0.17.1 `@typeInfo` (`field_names`, `field_types`, `field_attrs`) and
//! `inline for` to eliminate manual per-type boilerplate:
//! - `Bytes` -> CBOR Major Type 2 (binary bytes), `[]const u8` -> Major Type 3 (validated UTF-8 text)
//! - `[N]u8` and single-`bytes: [N]u8` ID structs (`NodeId`, `ActorId`, `SessionId`, ...) -> Major Type 2
//! - `enum` -> lowercase `@tagName` text string
//! - `packed struct` (`Caps`, `VtModeBits`, ...) -> underlying integer (`@bitCast`)
//! - `union(enum)` -> deterministic 1-entry CBOR map `{ "<tag>": <payload> }` (`null` for `void` variants)
//! - `struct` -> RFC 8949 §4.2.1 comptime-sorted CBOR map (unknown fields skipped, duplicates rejected,
//!   missing fields filled from Zig field defaults or rejected with `error.MissingRequiredField`)
//! - `decodeExact` allocates into a dedicated `std.heap.ArenaAllocator` returned inside `Parsed(T)`
//!   for single-call lifetime management and zero leaks on any error path.

const std = @import("std");
const cbor = @import("cbor.zig");

/// Explicit wrapper distinguishing CBOR Major Type 2 binary bytes from UTF-8 text `[]const u8`.
pub const Bytes = struct {
    data: []const u8,

    pub const empty: Bytes = .{ .data = &.{} };

    pub fn init(data: []const u8) Bytes {
        return .{ .data = data };
    }

    pub fn eql(a: Bytes, b: Bytes) bool {
        return std.mem.eql(u8, a.data, b.data);
    }
};

/// Owned decoded value paired with the arena backing all decoded slices.
pub fn Parsed(comptime T: type) type {
    return struct {
        arena: std.heap.ArenaAllocator,
        value: T,

        pub fn deinit(self: *@This()) void {
            self.arena.deinit();
            self.* = undefined;
        }
    };
}

pub const EncodeError = cbor.EncodeError || error{InvalidUtf8};

pub const Error = cbor.Error || std.mem.Allocator.Error || error{
    MissingRequiredField,
    DuplicateMapKey,
    UnknownUnionTag,
    InvalidUnionPayload,
    InvalidLength,
    InvalidEnumVariant,
};

pub fn Codec(comptime Rules: type) type {
    return struct {
        const Self = @This();

        pub fn encodeAlloc(gpa: std.mem.Allocator, value: anytype) EncodeError![]u8 {
            var aw: std.Io.Writer.Allocating = .init(gpa);
            errdefer aw.deinit();
            try Self.writeValue(@TypeOf(value), &aw.writer, value);
            return try aw.toOwnedSlice();
        }

        pub fn writeValue(
            comptime T: type,
            w: *std.Io.Writer,
            value: T,
        ) EncodeError!void {
            var enc = cbor.Encoder.init(w);
            try Self.encodeWithEncoder(T, &enc, value);
        }

        pub fn decodeExact(
            comptime T: type,
            gpa: std.mem.Allocator,
            bytes: []const u8,
            opts: cbor.DecodeOptions,
        ) Error!Parsed(T) {
            var arena_state = std.heap.ArenaAllocator.init(gpa);
            errdefer arena_state.deinit();

            var dec = try cbor.Decoder.init(bytes, opts);
            const value = try Self.decodeAtDepth(T, &dec, arena_state.allocator(), 0);
            try dec.expectEnd();

            return .{
                .arena = arena_state,
                .value = value,
            };
        }

        pub fn encodeWithEncoder(
            comptime T: type,
            enc: *cbor.Encoder,
            value: T,
        ) EncodeError!void {
            if (T == Bytes) {
                try enc.writeBytes(value.data);
                return;
            }
            if (comptime fixedByteArrayLen(T)) |len| {
                const bytes: *const [len]u8 = &value;
                try enc.writeBytes(bytes);
                return;
            }
            if (comptime fixedByteIdLen(T)) |_| {
                try enc.writeBytes(&value.bytes);
                return;
            }

            const info = @typeInfo(T);
            switch (info) {
                .void => try enc.writeNull(),
                .bool => try enc.writeBool(value),
                .int => |ii| {
                    if (ii.signedness == .unsigned) {
                        if (ii.bits > 64) @compileError("CBOR serde supports unsigned ints up to 64 bits");
                        try enc.writeUint(@intCast(value));
                    } else {
                        if (ii.bits > 64) @compileError("CBOR serde supports signed ints up to 64 bits");
                        try enc.writeInt(@intCast(value));
                    }
                },
                .float => try enc.writeFloat(@floatCast(value)),
                .@"enum" => try enc.writeText(@tagName(value)),
                .optional => |opt| {
                    if (value) |inner| {
                        try Self.encodeWithEncoder(opt.child, enc, inner);
                    } else {
                        try enc.writeNull();
                    }
                },
                .array => |arr| {
                    try enc.writeArrayHeader(arr.len);
                    for (value) |item| {
                        try Self.encodeWithEncoder(arr.child, enc, item);
                    }
                },
                .pointer => |ptr| {
                    if (ptr.size != .slice) {
                        @compileError("CBOR serde only supports slice pointers, not " ++ @typeName(T));
                    }
                    if (ptr.child == u8) {
                        if (!std.unicode.utf8ValidateSlice(value)) return error.InvalidUtf8;
                        try enc.writeText(value);
                        return;
                    }
                    try enc.writeArrayHeader(value.len);
                    for (value) |item| {
                        try Self.encodeWithEncoder(ptr.child, enc, item);
                    }
                },
                .@"union" => |uni| {
                    if (uni.tag_type == null) {
                        @compileError("CBOR serde requires tagged union(enum): " ++ @typeName(T));
                    }
                    try enc.writeMapHeader(1);
                    switch (value) {
                        inline else => |payload, tag| {
                            try enc.writeText(@tagName(tag));
                            try Self.encodeWithEncoder(@TypeOf(payload), enc, payload);
                        },
                    }
                },
                .@"struct" => |st| {
                    if (st.layout == .@"packed") {
                        const Backing = st.backing_integer orelse @compileError("packed struct requires backing integer");
                        try Self.encodeWithEncoder(Backing, enc, @as(Backing, @bitCast(value)));
                        return;
                    }
                    const n = st.field_names.len;
                    const order = comptime canonicalFieldOrder(st.field_names);
                    try enc.writeMapHeader(n);
                    inline for (order) |idx| {
                        const fname = st.field_names[idx];
                        const FType = st.field_types[idx];
                        try enc.writeText(fname);
                        if (comptime hasBinaryFieldRule(Rules, T, fname)) {
                            try Self.encodeBinaryField(FType, enc, @field(value, fname));
                        } else {
                            try Self.encodeWithEncoder(FType, enc, @field(value, fname));
                        }
                    }
                },
                else => @compileError("CBOR serde unsupported type: " ++ @typeName(T)),
            }
        }

        pub fn decodeAtDepth(
            comptime T: type,
            dec: *cbor.Decoder,
            arena: std.mem.Allocator,
            depth: usize,
        ) Error!T {
            if (dec.elements_used >= dec.opts.max_elements) return error.TooManyElements;
            dec.elements_used += 1;

            if (T == Bytes) {
                const raw = try dec.readBytes();
                return .{ .data = try arena.dupe(u8, raw) };
            }
            if (comptime fixedByteArrayLen(T)) |len| {
                const raw = try dec.readBytes();
                if (raw.len != len) return error.InvalidLength;
                return raw[0..len].*;
            }
            if (comptime fixedByteIdLen(T)) |len| {
                const raw = try dec.readBytes();
                if (raw.len != len) return error.InvalidLength;
                return T.fromBytes(raw[0..len].*);
            }

            const info = @typeInfo(T);
            switch (info) {
                .void => {
                    try dec.readNull();
                    return {};
                },
                .bool => return try dec.readBool(),
                .int => |ii| {
                    if (ii.signedness == .unsigned) {
                        if (ii.bits > 64) @compileError("CBOR serde supports unsigned ints up to 64 bits");
                        const raw = try dec.readUint();
                        return std.math.cast(T, raw) orelse return error.IntegerOverflow;
                    } else {
                        if (ii.bits > 64) @compileError("CBOR serde supports signed ints up to 64 bits");
                        const raw = try dec.readInt();
                        return std.math.cast(T, raw) orelse return error.IntegerOverflow;
                    }
                },
                .float => {
                    const hdr = try dec.readHeader();
                    return switch (hdr) {
                        .float => |f| @floatCast(f),
                        else => error.TypeMismatch,
                    };
                },
                .@"enum" => |ei| {
                    const text = try dec.readText();
                    inline for (ei.field_names) |ename| {
                        if (std.mem.eql(u8, text, ename)) {
                            return @field(T, ename);
                        }
                    }
                    return error.InvalidEnumVariant;
                },
                .optional => |opt| {
                    if (try dec.peekIsNull()) {
                        try dec.readNull();
                        return null;
                    }
                    dec.elements_used -= 1;
                    return try Self.decodeAtDepth(opt.child, dec, arena, depth);
                },
                .array => |arr| {
                    if (depth >= dec.opts.max_depth) return error.MaxDepthExceeded;
                    const len = try dec.readArrayLen();
                    if (len != arr.len) return error.InvalidLength;
                    var out: [arr.len]arr.child = undefined;
                    for (&out) |*slot| {
                        slot.* = try Self.decodeAtDepth(arr.child, dec, arena, depth + 1);
                    }
                    return out;
                },
                .pointer => |ptr| {
                    if (ptr.size != .slice) {
                        @compileError("CBOR serde only supports slice pointers, not " ++ @typeName(T));
                    }
                    if (ptr.child == u8) {
                        const text = try dec.readText();
                        return try arena.dupe(u8, text);
                    }
                    if (depth >= dec.opts.max_depth) return error.MaxDepthExceeded;
                    const len = try dec.readArrayLen();
                    const remaining_budget = dec.opts.max_elements -| dec.elements_used;
                    if (len > remaining_budget) return error.TooManyElements;
                    const out = try arena.alloc(ptr.child, len);
                    for (out) |*slot| {
                        slot.* = try Self.decodeAtDepth(ptr.child, dec, arena, depth + 1);
                    }
                    return out;
                },
                .@"union" => |uni| {
                    if (uni.tag_type == null) {
                        @compileError("CBOR serde requires tagged union(enum): " ++ @typeName(T));
                    }
                    if (depth >= dec.opts.max_depth) return error.MaxDepthExceeded;
                    const map_len = try dec.readMapLen();
                    if (map_len != 1) return error.InvalidUnionPayload;
                    const tag = try dec.readText();
                    inline for (uni.field_names, uni.field_types) |ufname, UFType| {
                        if (std.mem.eql(u8, tag, ufname)) {
                            const payload = try Self.decodeAtDepth(UFType, dec, arena, depth + 1);
                            return @unionInit(T, ufname, payload);
                        }
                    }
                    return error.UnknownUnionTag;
                },
                .@"struct" => |st| {
                    if (st.layout == .@"packed") {
                        const Backing = st.backing_integer orelse @compileError("packed struct requires backing integer");
                        dec.elements_used -= 1;
                        const raw = try Self.decodeAtDepth(Backing, dec, arena, depth);
                        return @as(T, @bitCast(raw));
                    }
                    if (depth >= dec.opts.max_depth) return error.MaxDepthExceeded;
                    const map_len = try dec.readMapLen();
                    const n = st.field_names.len;
                    if (n == 0) {
                        for (0..map_len) |_| {
                            if (dec.elements_used >= dec.opts.max_elements) return error.TooManyElements;
                            dec.elements_used += 1;
                            _ = try dec.readText();
                            try dec.skipValue(depth + 1);
                        }
                        return .{};
                    }

                    var out: T = undefined;
                    var seen: [n]bool = @splat(false);
                    for (0..map_len) |_| {
                        if (dec.elements_used >= dec.opts.max_elements) return error.TooManyElements;
                        dec.elements_used += 1;
                        const key = try dec.readText();
                        var matched = false;
                        inline for (st.field_names, st.field_types, 0..) |fname, FType, idx| {
                            if (!matched and std.mem.eql(u8, key, fname)) {
                                if (seen[idx]) return error.DuplicateMapKey;
                                seen[idx] = true;
                                matched = true;
                                if (comptime hasBinaryFieldRule(Rules, T, fname)) {
                                    @field(out, fname) = try Self.decodeBinaryField(FType, dec, arena, depth + 1);
                                } else {
                                    @field(out, fname) = try Self.decodeAtDepth(FType, dec, arena, depth + 1);
                                }
                            }
                        }
                        if (!matched) {
                            try dec.skipValue(depth + 1);
                        }
                    }

                    inline for (st.field_names, st.field_types, st.field_attrs, 0..) |fname, FType, attr, idx| {
                        if (!seen[idx]) {
                            if (comptime attr.defaultValue(FType)) |default_val| {
                                @field(out, fname) = default_val;
                            } else {
                                return error.MissingRequiredField;
                            }
                        }
                    }
                    return out;
                },
                else => @compileError("CBOR serde unsupported type: " ++ @typeName(T)),
            }
        }

        fn encodeBinaryField(
            comptime FType: type,
            enc: *cbor.Encoder,
            value: FType,
        ) EncodeError!void {
            if (FType == []const u8 or FType == []u8) {
                try enc.writeBytes(value);
                return;
            }
            if (FType == ?[]const u8 or FType == ?[]u8) {
                if (value) |inner| {
                    try enc.writeBytes(inner);
                } else {
                    try enc.writeNull();
                }
                return;
            }
            @compileError("Binary field rule requires []const u8, []u8, ?[]const u8, or ?[]u8, found " ++ @typeName(FType));
        }

        fn decodeBinaryField(
            comptime FType: type,
            dec: *cbor.Decoder,
            arena: std.mem.Allocator,
            depth: usize,
        ) Error!FType {
            _ = depth;
            if (dec.elements_used >= dec.opts.max_elements) return error.TooManyElements;
            dec.elements_used += 1;
            if (FType == []const u8 or FType == []u8) {
                const raw = try dec.readBytes();
                return try arena.dupe(u8, raw);
            }
            if (FType == ?[]const u8 or FType == ?[]u8) {
                if (try dec.peekIsNull()) {
                    try dec.readNull();
                    return null;
                }
                const raw = try dec.readBytes();
                return try arena.dupe(u8, raw);
            }
            @compileError("Binary field rule requires []const u8, []u8, ?[]const u8, or ?[]u8, found " ++ @typeName(FType));
        }
    };
}

pub const DefaultCodec = Codec(void);

pub fn encodeAlloc(gpa: std.mem.Allocator, value: anytype) EncodeError![]u8 {
    return try DefaultCodec.encodeAlloc(gpa, value);
}

pub fn writeValue(comptime T: type, w: *std.Io.Writer, value: T) EncodeError!void {
    try DefaultCodec.writeValue(T, w, value);
}

pub fn decodeExact(
    comptime T: type,
    gpa: std.mem.Allocator,
    bytes: []const u8,
    opts: cbor.DecodeOptions,
) Error!Parsed(T) {
    return try DefaultCodec.decodeExact(T, gpa, bytes, opts);
}

fn hasBinaryFieldRule(
    comptime Rules: type,
    comptime Container: type,
    comptime field_name: []const u8,
) bool {
    if (Rules == void) return false;
    if (@hasDecl(Rules, "isBinaryField")) {
        return Rules.isBinaryField(Container, field_name);
    }
    return false;
}

fn fixedByteArrayLen(comptime T: type) ?usize {
    const info = @typeInfo(T);
    if (info == .array) {
        const arr = info.array;
        if (arr.child == u8 and T == [arr.len]u8) return arr.len;
    }
    return null;
}

fn fixedByteIdLen(comptime T: type) ?usize {
    const info = @typeInfo(T);
    if (info != .@"struct") return null;
    const st = info.@"struct";
    if (st.layout == .@"packed" or st.field_names.len != 1) return null;
    if (!std.mem.eql(u8, st.field_names[0], "bytes")) return null;
    if (!@hasDecl(T, "fromBytes")) return null;
    return fixedByteArrayLen(st.field_types[0]);
}

/// Computes field indices sorted strictly in RFC 8949 §4.2.1 canonical map key order:
/// encoded key byte length first, then lexicographical byte order.
fn canonicalFieldOrder(comptime field_names: []const []const u8) [field_names.len]usize {
    @setEvalBranchQuota(50_000);
    var order: [field_names.len]usize = undefined;
    for (&order, 0..) |*slot, i| slot.* = i;

    var i: usize = 0;
    while (i < field_names.len) : (i += 1) {
        var j: usize = i + 1;
        while (j < field_names.len) : (j += 1) {
            if (canonicalTextLessThan(field_names[order[j]], field_names[order[i]])) {
                const tmp = order[i];
                order[i] = order[j];
                order[j] = tmp;
            }
        }
    }
    return order;
}

fn encodedTextHeaderLen(len: usize) usize {
    if (len <= 23) return 1 + len;
    if (len <= 0xff) return 2 + len;
    if (len <= 0xffff) return 3 + len;
    return 5 + len;
}

fn canonicalTextLessThan(a: []const u8, b: []const u8) bool {
    const ea = encodedTextHeaderLen(a.len);
    const eb = encodedTextHeaderLen(b.len);
    if (ea != eb) return ea < eb;
    return std.mem.order(u8, a, b) == .lt;
}

test "serde roundtrips structs in canonical RFC 8949 key order, packed structs, enums, unions, and Bytes" {
    const gpa = std.testing.allocator;

    const Flags = packed struct(u8) {
        read: bool = false,
        write: bool = false,
        admin: bool = false,
        _pad: u5 = 0,
    };
    const Role = enum(u8) { owner, guest };
    const FakeId = struct {
        bytes: [16]u8,
        pub fn fromBytes(b: [16]u8) @This() {
            return .{ .bytes = b };
        }
    };
    const Payload = union(enum) {
        ping,
        blob: struct { id: FakeId, data: Bytes },
    };
    const Sample = struct {
        zeta: i64,
        a: bool,
        role: Role,
        flags: Flags,
        opt_default: ?u32 = 42,
        payload: Payload,
    };

    const orig: Sample = .{
        .zeta = -77,
        .a = true,
        .role = .owner,
        .flags = .{ .read = true, .admin = true },
        .payload = .{ .blob = .{
            .id = FakeId.fromBytes(@splat(0xab)),
            .data = Bytes.init(&.{ 0x00, 0xff, 0x80, 0x01 }),
        } },
    };

    const bytes = try encodeAlloc(gpa, orig);
    defer gpa.free(bytes);

    // Canonical order of Sample keys: "a" (1B), "role" (4B), "zeta" (4B), "flags" (5B), "payload" (7B), "opt_default" (11B).
    var dom = try cbor.decodeExact(gpa, bytes, .{});
    defer dom.deinit();
    const canon_dom = try cbor.encodeCanonical(gpa, dom.value);
    defer gpa.free(canon_dom);
    try std.testing.expectEqualSlices(u8, canon_dom, bytes);

    var parsed = try decodeExact(Sample, gpa, bytes, .{});
    defer parsed.deinit();

    try std.testing.expectEqual(orig.zeta, parsed.value.zeta);
    try std.testing.expectEqual(orig.a, parsed.value.a);
    try std.testing.expectEqual(orig.role, parsed.value.role);
    try std.testing.expectEqual(@as(u8, @bitCast(orig.flags)), @as(u8, @bitCast(parsed.value.flags)));
    try std.testing.expectEqual(@as(?u32, 42), parsed.value.opt_default);
    try std.testing.expectEqualSlices(u8, &orig.payload.blob.id.bytes, &parsed.value.payload.blob.id.bytes);
    try std.testing.expect(Bytes.eql(orig.payload.blob.data, parsed.value.payload.blob.data));
}

test "serde skips unknown fields, fills defaults, rejects missing required fields, duplicate keys, and trailing bytes" {
    const gpa = std.testing.allocator;

    const Target = struct {
        id: u64,
        label: []const u8 = "default",
    };

    // Map with fields out of canonical order + extra unknown nested field + omitted defaulted field
    var aw: std.Io.Writer.Allocating = .init(gpa);
    defer aw.deinit();
    var enc = cbor.Encoder.init(&aw.writer);
    try enc.writeMapHeader(2);
    try enc.writeText("unknown_nested");
    try enc.writeArrayHeader(2);
    try enc.writeText("skip");
    try enc.writeBool(false);
    try enc.writeText("id");
    try enc.writeUint(99);

    var parsed = try decodeExact(Target, gpa, aw.written(), .{});
    defer parsed.deinit();
    try std.testing.expectEqual(@as(u64, 99), parsed.value.id);
    try std.testing.expectEqualStrings("default", parsed.value.label);

    // Missing required field (`id`)
    var missing_aw: std.Io.Writer.Allocating = .init(gpa);
    defer missing_aw.deinit();
    var menc = cbor.Encoder.init(&missing_aw.writer);
    try menc.writeMapHeader(1);
    try menc.writeText("label");
    try menc.writeText("only-label");
    try std.testing.expectError(error.MissingRequiredField, decodeExact(Target, gpa, missing_aw.written(), .{}));

    // Duplicate key rejected
    var dup_aw: std.Io.Writer.Allocating = .init(gpa);
    defer dup_aw.deinit();
    var denc = cbor.Encoder.init(&dup_aw.writer);
    try denc.writeMapHeader(2);
    try denc.writeText("id");
    try denc.writeUint(1);
    try denc.writeText("id");
    try denc.writeUint(2);
    try std.testing.expectError(error.DuplicateMapKey, decodeExact(Target, gpa, dup_aw.written(), .{}));

    // Trailing byte rejected
    const good = try encodeAlloc(gpa, Target{ .id = 7, .label = "ok" });
    defer gpa.free(good);
    const with_tail = try std.mem.concat(gpa, u8, &.{ good, &[_]u8{0x00} });
    defer gpa.free(with_tail);
    try std.testing.expectError(error.TrailingBytes, decodeExact(Target, gpa, with_tail, .{}));
}
