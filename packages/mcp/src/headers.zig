//! Modern Streamable HTTP routing headers. Schema annotations are checked
//! at discovery and projected from the original arguments on every round.
const std = @import("std");
const A = std.mem.Allocator;
const Text = []const u8;
const V = std.json.Value;
const Header = std.http.Header;
const Headers = std.ArrayList(Header);
const eq = std.mem.eql;
const Error = A.Error || error{InvalidMcpHeader};

fn encode(a: A, text: Text) Error!Text {
    if (text.len > 16384) return error.InvalidMcpHeader;
    const start = "=?base64?";
    var plain = !(std.mem.startsWith(u8, text, start) and std.mem.endsWith(u8, text, "?="));
    if (std.mem.trim(u8, text, " \t").len != text.len) plain = false;
    for (text) |byte| if (byte < 32 or byte > 126) {
        plain = false;
        break;
    };
    if (plain) return text;
    const codec = std.base64.standard.Encoder;
    const size = codec.calcSize(text.len);
    const bytes = try a.alloc(u8, start.len + size + 2);
    @memcpy(bytes[0..start.len], start);
    _ = codec.encode(bytes[start.len..][0..size], text);
    @memcpy(bytes[start.len + size ..], "?=");
    return bytes;
}

const Kind = enum { string, integer, boolean };
fn primitive(a: A, kind: Kind, value: V) Error!Text {
    switch (kind) {
        .string => if (value == .string) return encode(a, value.string),
        .boolean => if (value == .bool) return if (value.bool) "true" else "false",
        .integer => {
            const n = switch (value) {
                .integer => value.integer,
                .number_string => std.fmt.parseInt(i64, value.number_string, 10) catch return error.InvalidMcpHeader,
                else => return error.InvalidMcpHeader,
            };
            if (@abs(n) <= 9007199254740991) return std.fmt.allocPrint(a, "{d}", .{n});
        },
    }
    return error.InvalidMcpHeader;
}

const Walker = struct {
    seen: [64]Text = undefined,
    count: usize = 0,
    a: A,
    headers: ?*Headers = null,
    budget: usize = 32768,

    fn walk(self: *Walker, schema: V, args: ?V, depth: usize, path: bool) Error!void {
        if (depth > 32) return error.InvalidMcpHeader;
        if (schema == .array) {
            for (schema.array.items) |item| try self.walk(item, null, depth + 1, false);
            return;
        }
        if (schema != .object) return;
        if (schema.object.get("x-mcp-header")) |h| {
            if (!path or depth == 0 or h != .string or h.string.len == 0 or h.string.len > 128 or self.count == self.seen.len) return error.InvalidMcpHeader;
            for (h.string) |c| if (!std.ascii.isAlphanumeric(c) and std.mem.findScalar(u8, "!#$%&'*+-.^_`|~", c) == null) return error.InvalidMcpHeader;
            for (self.seen[0..self.count]) |name| if (std.ascii.eqlIgnoreCase(name, h.string)) return error.InvalidMcpHeader;
            self.seen[self.count] = h.string;
            self.count += 1;
            const t = schema.object.get("type") orelse return error.InvalidMcpHeader;
            if (t != .string) return error.InvalidMcpHeader;
            const kind = std.meta.stringToEnum(Kind, t.string) orelse return error.InvalidMcpHeader;
            if (args) |v| if (v != .null) {
                const data = try primitive(self.a, kind, v);
                const size = h.string.len + data.len + 16;
                if (size > self.budget) return error.InvalidMcpHeader;
                self.budget -= size;
                try self.headers.?.append(self.a, .{ .name = try std.mem.concat(self.a, u8, &.{ "Mcp-Param-", h.string }), .value = data });
            };
        }
        for (schema.object.keys(), schema.object.values()) |key, child| {
            if (eq(u8, key, "properties") and child == .object) {
                for (child.object.keys(), child.object.values()) |name, prop| {
                    const arg = if (args != null and args.? == .object) args.?.object.get(name) else null;
                    try self.walk(prop, arg, depth + 1, path);
                }
            } else if (!eq(u8, key, "examples") and !eq(u8, key, "default") and !eq(u8, key, "const") and !eq(u8, key, "enum")) {
                try self.walk(child, null, depth + 1, false);
            }
        }
    }
};

pub fn valid(a: A, schema: V) bool {
    var walker: Walker = .{ .a = a };
    walker.walk(schema, null, 0, true) catch return false;
    return true;
}

pub fn route(a: A, method: Text, name: ?Text, schema: ?V, args: ?V) Error![]const Header {
    var headers: Headers = .empty;
    try headers.append(a, .{ .name = "Mcp-Method", .value = method });
    if (name) |n| try headers.append(a, .{ .name = "Mcp-Name", .value = try encode(a, n) });
    if (schema) |spec| {
        var walker: Walker = .{ .a = a, .headers = &headers };
        try walker.walk(spec, args, 0, true);
    }
    return headers.items;
}

test "MCP headers use exact nested paths, omit null, and encode unsafe or ambiguous values" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const schema = try std.json.parseFromSliceLeaky(V, a,
        \\{"properties":{"a":{"properties":{"n":{"type":"integer","x-mcp-header":"Count"},"s":{"type":"string","x-mcp-header":"Label"}}},"opt":{"type":"boolean","x-mcp-header":"Flag"}}}
    , .{});
    const args = try std.json.parseFromSliceLeaky(V, a,
        \\{"a":{"n":17,"s":" a "},"opt":null,"n":1}
    , .{ .parse_numbers = false });
    const headers = try route(a, "tools/call", "name", schema, args);
    try t.expectEqual(4, headers.len);
    try t.expectEqualStrings("Mcp-Param-Count", headers[2].name);
    try t.expectEqualStrings("17", headers[2].value);
    try t.expectEqualStrings("=?base64?IGEg?=", headers[3].value);
    try t.expectEqualStrings("=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?=", try encode(a, "=?base64?literal?="));
    try t.expectError(error.InvalidMcpHeader, primitive(a, .integer, .{ .integer = 9007199254740992 }));
}

test "invalid mirror annotations exclude the tool" {
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    for ([_]Text{
        \\{"properties":{"bad":{"type":"number","x-mcp-header":"X"}}}
        ,
        \\{"properties":{"bad":{"type":"string","x-mcp-header":"bad\\r\\n"}}}
        ,
        \\{"properties":{"a":{"type":"string","x-mcp-header":"Tag"},"b":{"type":"boolean","x-mcp-header":"tag"}}}
        ,
        \\{"items":{"properties":{"a":{"type":"string","x-mcp-header":"bad"}}}}
        ,
    }) |raw| try std.testing.expect(!valid(a, try std.json.parseFromSliceLeaky(V, a, raw, .{})));
}
