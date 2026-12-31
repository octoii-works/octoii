//! RFC-0002 uses flat role/type discriminators and camelCase payload keys.
//! Keep the codec private until the embedding and storage formats are frozen.
const std = @import("std");
const json = std.json;
const Json = json.Value;
const Allocator = std.mem.Allocator;
const ModelRef = @import("../model.zig").ModelRef;
const CallId = @import("../ids.zig").CallId;

const max_bytes = 1024 * 1024;
const max_depth = 32;
const max_tokens = 16384;

// Check structural budgets before allocating a JSON tree. The scanner also
// validates UTF-8 and escapes, without interpreting provider-specific fields.
fn checkBounds(gpa: Allocator, bytes: []const u8) !void {
    return checkJsonBounds(gpa, bytes, max_bytes, max_tokens);
}

pub fn checkJsonBounds(gpa: Allocator, bytes: []const u8, byte_limit: usize, token_limit: usize) !void {
    if (bytes.len > byte_limit) return error.MessageTooLarge;
    var scanner = json.Scanner.initCompleteInput(gpa, bytes);
    defer scanner.deinit();
    var count: usize = 0;
    while (true) {
        switch (try scanner.next()) {
            .end_of_document => return,
            .partial_string, .partial_string_escaped_1, .partial_string_escaped_2, .partial_string_escaped_3, .partial_string_escaped_4, .partial_number => continue,
            else => count += 1,
        }
        if (scanner.stackHeight() > max_depth or count > token_limit) return error.MessageTooLarge;
    }
}

pub fn decode(comptime T: type, gpa: Allocator, bytes: []const u8) !json.Parsed(T) {
    try checkBounds(gpa, bytes);
    // Keep the exact number spelling for tool arguments and opaque provider data.
    const tree = try json.parseFromSlice(Json, gpa, bytes, .{ .parse_numbers = false, .allocate = .alloc_always });
    errdefer tree.deinit();
    const value = try tagged(T, tree.arena.allocator(), tree.value, "role");
    return .{ .arena = tree.arena, .value = value };
}

pub fn key(comptime name: []const u8) []const u8 {
    if (std.mem.findScalar(u8, name, '_')) |i|
        return name[0..i] ++ [_]u8{std.ascii.toUpper(name[i + 1])} ++ key(name[i + 2 ..]);
    return name;
}

const DecodeError = Allocator.Error || error{ InvalidMessage, MissingField, UnknownField, InvalidId, InvalidModelRef };

fn string(value: Json) DecodeError![]const u8 {
    if (value != .string) return error.InvalidMessage;
    return value.string;
}

pub fn tagged(comptime T: type, arena: Allocator, value: Json, discriminator: []const u8) DecodeError!T {
    if (value != .object) return error.InvalidMessage;
    const tag = try string(value.object.get(discriminator) orelse return error.MissingField);
    const info = @typeInfo(T).@"union";
    inline for (info.field_names, info.field_types) |name, Payload| {
        if (std.mem.eql(u8, name, tag)) {
            if (Payload == void) {
                if (value.object.count() != 1) return error.UnknownField;
                return @unionInit(T, name, {});
            }
            if (@typeInfo(Payload) == .@"struct")
                return @unionInit(T, name, try fields(Payload, arena, value, 1));
            if (Payload == ?Json and value.object.count() == 1)
                return @unionInit(T, name, null);
            const body = value.object.get("value") orelse return error.MissingField;
            if (value.object.count() != 2) return error.UnknownField;
            if (Payload == ?Json and body == .null) return @unionInit(T, name, null);
            return @unionInit(T, name, try read(Payload, arena, body));
        }
    }
    return error.InvalidMessage;
}

fn fields(comptime T: type, arena: Allocator, value: Json, tag_count: usize) DecodeError!T {
    if (value != .object) return error.InvalidMessage;
    const info = @typeInfo(T).@"struct";
    var result: T = undefined;
    var seen = tag_count;
    inline for (info.field_names, info.field_types, info.field_attrs) |name, Field, attrs| {
        if (value.object.get(comptime key(name))) |child| {
            @field(result, name) = try read(Field, arena, child);
            seen += 1;
        } else {
            @field(result, name) = attrs.defaultValue(Field) orelse return error.MissingField;
        }
    }
    if (seen != value.object.count()) return error.UnknownField;
    return result;
}

fn decimal(value: Json, name: []const u8) DecodeError!u64 {
    const raw = try string(value.object.get(name) orelse return error.MissingField);
    if (raw.len == 0 or raw.len > 20 or (raw.len > 1 and raw[0] == '0')) return error.InvalidMessage;
    for (raw) |c| if (!std.ascii.isDigit(c)) return error.InvalidMessage;
    return std.fmt.parseInt(u64, raw, 10) catch error.InvalidMessage;
}

pub fn read(comptime T: type, arena: Allocator, value: Json) DecodeError!T {
    if (T == Json or T == ?Json) return value;
    if (T == []const u8) return string(value);
    if (T == ModelRef) return ModelRef.parse(try string(value));
    const ids = @import("../ids.zig");
    const storage = @import("../storage.zig");
    if (T == CallId or T == ids.EntryId) return T.parse(try string(value));
    if (T == ids.ThreadId) return ids.ThreadId.parse(try string(value)) catch error.InvalidId;
    if (T == storage.Position or T == storage.Location) {
        if (value != .object or value.object.count() != (if (T == storage.Position) @as(usize, 3) else 2)) return error.InvalidMessage;
        var loc = T{
            .segment = try read(u32, arena, value.object.get("segment") orelse return error.MissingField),
            .offset = try decimal(value, "offset"),
        };
        if (loc.segment == 0 or loc.offset > storage.codec.max_segment) return error.InvalidMessage;
        if (T == storage.Position) loc.revision = try decimal(value, "revision");
        return loc;
    }
    switch (@typeInfo(T)) {
        .optional => |opt| return if (value == .null) null else try read(opt.child, arena, value),
        .@"union" => return tagged(T, arena, value, "type"),
        .@"struct" => return fields(T, arena, value, 0),
        .@"enum" => return std.meta.stringToEnum(T, try string(value)) orelse error.InvalidMessage,
        .bool => return if (value == .bool) value.bool else error.InvalidMessage,
        .int => {
            if (value == .integer) return std.math.cast(T, value.integer) orelse error.InvalidMessage;
            if (value != .number_string) return error.InvalidMessage;
            return std.fmt.parseInt(T, value.number_string, 10) catch error.InvalidMessage;
        },
        .float => {
            if (value != .number_string) return error.InvalidMessage;
            const n = std.fmt.parseFloat(T, value.number_string) catch return error.InvalidMessage;
            if (!std.math.isFinite(n) or n < 0) return error.InvalidMessage;
            return n;
        },
        .pointer => |ptr| {
            if (value != .array) return error.InvalidMessage;
            const slice = try arena.alloc(ptr.child, value.array.items.len);
            for (slice, value.array.items) |*item, child| item.* = try read(ptr.child, arena, child);
            return slice;
        },
        else => @compileError("Unsupported field: " ++ @typeName(T)),
    }
}

pub fn encodedSize(message: anytype) !usize {
    // Measure before allocating. A host can construct a message with many
    // references to the same large slice, even when the input was tiny.
    var scratch: [512]u8 = undefined;
    var count = std.Io.Writer.Discarding.init(&scratch);
    var measure: json.Stringify = .{ .writer = &count.writer };
    try writeTagged(&measure, message, "role");
    if (count.fullCount() > max_bytes) return error.MessageTooLarge;

    return @intCast(count.fullCount());
}

pub fn encode(gpa: Allocator, message: anytype) ![]u8 {
    const bytes = try gpa.alloc(u8, try encodedSize(message));
    errdefer gpa.free(bytes);
    var writer = std.Io.Writer.fixed(bytes);
    var out: json.Stringify = .{ .writer = &writer };
    try writeTagged(&out, message, "role");
    try checkBounds(gpa, bytes);
    return bytes;
}

const EncodeError = json.Stringify.Error || error{ InvalidMessage, MessageTooLarge };

fn checkText(text: []const u8) EncodeError!void {
    if (text.len > max_bytes) return error.MessageTooLarge;
    if (!std.unicode.utf8ValidateSlice(text)) return error.InvalidMessage;
}

// Host-supplied dynamic fields can bypass the decoder, including raw number tokens.
pub fn checkJson(value: Json, depth: usize, remaining: *usize) EncodeError!void {
    if (depth > max_depth or remaining.* == 0) return error.MessageTooLarge;
    remaining.* -= 1;
    switch (value) {
        .object => |obj| {
            for (obj.keys(), obj.values()) |name, v| {
                try checkText(name);
                try checkJson(v, depth + 1, remaining);
            }
        },
        .array => |arr| {
            for (arr.items) |v| try checkJson(v, depth + 1, remaining);
        },
        .string => |text| try checkText(text),
        .float => |n| if (!std.math.isFinite(n)) return error.InvalidMessage,
        .number_string => |s| {
            if (s.len > max_bytes) return error.MessageTooLarge;
            if (s.len == 0 or (s[0] != '-' and !std.ascii.isDigit(s[0]))) return error.InvalidMessage;
            var fixed = std.heap.FixedBufferAllocator.init(&.{});
            var scanner = json.Scanner.initCompleteInput(fixed.allocator(), s);
            defer scanner.deinit();
            const token = scanner.next() catch return error.InvalidMessage;
            if (token != .number or token.number.len != s.len) return error.InvalidMessage;
        },
        else => {},
    }
}

pub fn writeTagged(out: *json.Stringify, value: anytype, discriminator: []const u8) EncodeError!void {
    try out.beginObject();
    try out.objectField(discriminator);
    try out.write(@tagName(value));
    switch (value) {
        inline else => |payload| try writeFields(out, payload),
    }
    try out.endObject();
}

pub fn writeFields(out: *json.Stringify, value: anytype) EncodeError!void {
    const info = @typeInfo(@TypeOf(value)).@"struct";
    inline for (info.field_names, info.field_types, info.field_attrs) |name, T, attrs| {
        const field = @field(value, name);
        const omit = if (comptime attrs.defaultValue(T) == null) false else switch (@typeInfo(T)) {
            .optional => field == null,
            .pointer => field.len == 0,
            else => false,
        };
        if (!omit) {
            try out.objectField(comptime key(name));
            try write(out, field);
        }
    }
}

fn write(out: *json.Stringify, value: anytype) EncodeError!void {
    const T = @TypeOf(value);
    if (T == Json) {
        var remaining: usize = max_tokens;
        try checkJson(value, out.indent_level, &remaining);
        return out.write(value);
    }
    if (T == ModelRef) {
        try checkText(value.provider);
        try checkText(value.id);
        if (value.provider.len == 0 or value.id.len == 0 or std.mem.findScalar(u8, value.provider, '/') != null)
            return error.InvalidMessage;
        return out.write(value);
    }
    if (T == CallId) {
        if (@backingInt(value) == 0) return error.InvalidMessage;
        return out.write(value);
    }
    if (T == []const u8) {
        try checkText(value);
        return out.write(value);
    }
    switch (@typeInfo(T)) {
        .optional => if (value) |v| try write(out, v) else try out.write(null),
        .@"union" => try writeTagged(out, value, "type"),
        .@"struct" => {
            try out.beginObject();
            try writeFields(out, value);
            try out.endObject();
        },
        .pointer => {
            if (value.len > max_tokens) return error.MessageTooLarge;
            try out.beginArray();
            for (value) |item| try write(out, item);
            try out.endArray();
        },
        .float => {
            if (!std.math.isFinite(value) or value < 0) return error.InvalidMessage;
            try out.write(value);
        },
        else => try out.write(value),
    }
}
