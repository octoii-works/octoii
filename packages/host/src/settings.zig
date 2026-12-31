//! JSON settings use strict scalar types. Only static schema paths enter
//! diagnostics, never user-controlled keys, values or private headers.
const std = @import("std");
const Text = []const u8;
const Value = std.json.Value;

pub fn stripSchema(v: *Value) !void {
    if (v.object.get("$schema")) |hint| {
        if (hint != .string or hint.string.len == 0) return error.InvalidSchemaHint;
        _ = v.object.orderedRemove("$schema");
    }
}

pub fn typed(comptime T: type, a: std.mem.Allocator, v: Value, comptime prefix: Text, path: *Text) !T {
    try check(T, v, prefix, path);
    path.* = prefix;
    return std.json.parseFromValueLeaky(T, a, v, .{});
}

// std.json also accepts numeric strings, byte arrays for strings and enum
// ordinals. The schemas distinguish those values from genuine JSON strings.
fn check(comptime T: type, v: Value, comptime prefix: Text, path: *Text) error{ UnexpectedToken, InvalidEnumTag, MissingField }!void {
    path.* = prefix;
    if (T == Value) return;
    if (T == Text) {
        if (v != .string) return error.UnexpectedToken;
        return;
    }
    switch (@typeInfo(T)) {
        .optional => |opt| if (v != .null) try check(opt.child, v, prefix, path),
        .@"struct" => |info| {
            if (v != .object) return error.UnexpectedToken;
            inline for (info.field_names, info.field_types, info.field_attrs) |name, Field, attrs| {
                const key = comptime if (prefix.len == 0) name else prefix ++ "." ++ name;
                if (v.object.get(name)) |item| {
                    try check(Field, item, key, path);
                } else if (comptime attrs.defaultValue(Field) == null) {
                    path.* = key;
                    return error.MissingField;
                }
            }
        },
        .pointer => |ptr| {
            if (v != .array) return error.UnexpectedToken;
            for (v.array.items) |item| try check(ptr.child, item, prefix, path);
        },
        .@"enum" => if (v != .string or std.meta.stringToEnum(T, v.string) == null) return error.InvalidEnumTag,
        .int, .float => if (v != .integer and v != .float and v != .number_string) return error.UnexpectedToken,
        .bool => if (v != .bool) return error.UnexpectedToken,
        else => @compileError("Unsupported setting type: " ++ @typeName(T)),
    }
}
