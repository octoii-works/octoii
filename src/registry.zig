//! Deliberately bounded object-schema subset for host and MCP registrations.
const std = @import("std");
const Value = std.json.Value;
const Allocator = std.mem.Allocator;

pub const Binding = struct {
    name: []const u8,
    version: u32,
    description: []const u8 = "",
    input_schema: []const u8 = "{\"type\":\"object\"}",
    output_schema: ?[]const u8 = null,
    read_only: bool = false,
    parallel: bool = false,

    pub fn validate(self: Binding, arena: Allocator, args: ?[]const u8) !void {
        if (self.version == 0 or self.description.len > 2048 or self.input_schema.len > 16384) return error.InvalidBinding;
        if (self.output_schema) |out_schema| {
            if (out_schema.len > 16384) return error.InvalidBinding;
            const parsed_out = try parse(arena, out_schema);
            try check(parsed_out, null, 0);
        }
        const schema = try parse(arena, self.input_schema);
        if (schema != .object or schema.object.get("type") == null or !stringIs(schema.object.get("type").?, "object")) return error.InvalidSchema;
        try check(schema, if (args) |data| try parse(arena, data) else null, 0);
    }
};

fn parse(arena: Allocator, bytes: []const u8) !Value {
    if (bytes.len > 65536) return error.SchemaLimit;
    var scanner = std.json.Scanner.initCompleteInput(arena, bytes);
    defer scanner.deinit();
    while (try scanner.next() != .end_of_document) {
        if (scanner.stackHeight() > 24) return error.SchemaLimit;
    }
    return std.json.parseFromSliceLeaky(Value, arena, bytes, .{});
}

fn stringIs(v: Value, s: []const u8) bool {
    return v == .string and std.mem.eql(u8, v.string, s);
}

fn check(schema: Value, actual: ?Value, depth: usize) anyerror!void {
    if (depth > 12 or schema != .object) return error.InvalidSchema;
    const map = schema.object;
    for (map.keys()) |key| {
        for ([_][]const u8{ "type", "description", "properties", "required", "additionalProperties", "items", "enum" }) |allowed| {
            if (std.mem.eql(u8, key, allowed)) break;
        } else return error.UnsupportedSchema;
    }
    const kind = map.get("type") orelse return error.InvalidSchema;
    if (kind != .string) return error.InvalidSchema;
    const Tag = enum { object, array, string, boolean, integer, number, null };
    const tag = std.meta.stringToEnum(Tag, kind.string) orelse return error.UnsupportedSchema;
    if (actual) |v| {
        const matches = switch (tag) {
            .object => v == .object,
            .array => v == .array,
            .string => v == .string,
            .boolean => v == .bool,
            .integer => v == .integer,
            .number => v == .integer or v == .float,
            .null => v == .null,
        };
        if (!matches) return error.InvalidArguments;
    }
    if (map.get("enum")) |values| {
        if (tag != .string or values != .array or values.array.items.len == 0) return error.UnsupportedSchema;
        var found = false;
        for (values.array.items) |val| {
            if (val != .string) return error.InvalidSchema;
            if (actual) |v| if (stringIs(v, val.string)) {
                found = true;
            };
        }
        if (actual != null and !found) return error.InvalidArguments;
    }
    if (tag != .array and map.contains("items")) return error.InvalidSchema;
    if (tag != .object and (map.contains("properties") or map.contains("required") or map.contains("additionalProperties"))) return error.InvalidSchema;
    if (map.get("items")) |item| {
        try check(item, null, depth + 1);
        if (actual) |v| for (v.array.items) |element| try check(item, element, depth + 1);
    }
    if (tag != .object) return;
    const props = map.get("properties");
    if (props) |p| {
        if (p != .object) return error.InvalidSchema;
        var it = p.object.iterator();
        while (it.next()) |kv| try check(kv.value_ptr.*, if (actual) |v| v.object.get(kv.key_ptr.*) else null, depth + 1);
    }
    if (map.get("required")) |required| {
        if (required != .array) return error.InvalidSchema;
        for (required.array.items) |field| {
            if (field != .string) return error.InvalidSchema;
            if (actual) |v| if (!v.object.contains(field.string)) return error.InvalidArguments;
        }
    }
    if (map.get("additionalProperties")) |extra| {
        if (extra != .bool) return error.UnsupportedSchema;
        if (!extra.bool) if (actual) |v| {
            for (v.object.keys()) |key| if (props == null or !props.?.object.contains(key)) return error.InvalidArguments;
        };
    }
}

test "closed schemas check nested array elements and reject unsupported constraints" {
    var a = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer a.deinit();
    var b = Binding{ .name = "list", .version = 1, .input_schema =
        \\{"type":"object","required":["ids"],"properties":{"ids":{"type":"array","items":{"type":"integer"}}},"additionalProperties":false}
    };
    try b.validate(a.allocator(), "{\"ids\":[1,2]}");
    for ([_][]const u8{ "{}", "{\"ids\":[false]}", "{\"ids\":[],\"other\":0}" }) |bad| try std.testing.expectError(error.InvalidArguments, b.validate(a.allocator(), bad));
    b.input_schema = "{\"type\":\"object\",\"anyOf\":[]}";
    try std.testing.expectError(error.UnsupportedSchema, b.validate(a.allocator(), null));
}

test "fuzz bounded external schemas and arguments" {
    try std.testing.fuzz({}, struct {
        fn run(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            var buf: [2048]u8 = undefined;
            const input = buf[0..smith.slice(&buf)];
            var binding: Binding = .{ .name = "host.query", .version = 1 };
            binding.validate(arena.allocator(), input) catch {};
            binding.input_schema = input;
            binding.validate(arena.allocator(), "{}") catch {};
        }
    }.run, .{});
}
