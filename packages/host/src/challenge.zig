//! Bounded WWW-Authenticate parsing for MCP public-client discovery.
const std = @import("std");
const A = std.mem.Allocator;
const Text = []const u8;
const same = std.ascii.eqlIgnoreCase;
const invalid = error.InvalidOAuthChallenge;

pub const Challenge = struct {
    metadata: ?Text = null,
    scope: ?Text = null,
    bearer: bool = false,
    remaining: usize = 16384,

    pub fn add(self: *Challenge, a: A, header: Text) !void {
        if (header.len > self.remaining) return invalid;
        self.remaining -= header.len;
        var input = header;
        var current = false;
        while (true) {
            input = std.mem.trimStart(u8, input, " \t,");
            if (input.len == 0) break;
            const key = token(&input);
            if (key.len == 0) return invalid;
            const tail = std.mem.trimStart(u8, input, " \t");
            if (tail.len == 0 or tail[0] != '=') {
                if (tail.len != 0 and tail[0] != ',' and tail.len == input.len) return invalid;
                current = same(key, "Bearer");
                if (current) {
                    if (self.bearer) return invalid;
                    self.bearer = true;
                }
                input = tail;
                // Other schemes can have opaque token68 credentials.
                if (!current and tail.len != 0 and tail[0] != ',') {
                    const end = std.mem.findScalar(u8, tail, ',') orelse tail.len;
                    const item = std.mem.trimEnd(u8, tail[0..end], " \t");
                    if (std.mem.findScalar(u8, std.mem.trimEnd(u8, item, "="), '=') == null) input = tail[end..];
                }
                continue;
            }
            input = std.mem.trimStart(u8, tail[1..], " \t");
            const value = try parameter(a, &input);
            input = std.mem.trimStart(u8, input, " \t");
            if (input.len != 0 and input[0] != ',') return invalid;
            if (!current) continue;
            const slot = if (same(key, "resource_metadata")) &self.metadata else if (same(key, "scope")) &self.scope else continue;
            if (slot.* != null or value.len == 0) return invalid;
            slot.* = value;
        }
    }
};

fn token(input: *Text) Text {
    const original = input.*;
    var n: usize = 0;
    for (original) |c| {
        if (!std.ascii.isAlphanumeric(c) and std.mem.findScalar(u8, "!#$%&'*+-.^_`|~", c) == null) break;
        n += 1;
    }
    input.* = original[n..];
    return original[0..n];
}

fn parameter(a: A, input: *Text) !Text {
    if (input.len == 0) return invalid;
    if (input.*[0] != '"') {
        const value = token(input);
        if (value.len == 0) return invalid;
        return a.dupe(u8, value);
    }
    var out: std.ArrayList(u8) = .empty;
    var escaped = false;
    for (input.*[1..], 2..) |ch, end| {
        if (ch < 32 or ch == 127) return invalid;
        if (!escaped and ch == '"') {
            input.* = input.*[end..];
            return out.toOwnedSlice(a);
        }
        if (!escaped and ch == '\\') {
            escaped = true;
            continue;
        }
        try out.append(a, ch);
        escaped = false;
    }
    return invalid;
}

test "only Bearer parameters survive quoted commas and multiple header fields" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fields: Challenge = .{};
    try fields.add(a,
        \\Basic realm="a, b", resource_metadata="ignored"
    );
    try fields.add(a,
        \\Negotiate abc==, bEaReR realm="say \"hello\", now", Scope = "repo read", resource_metadata="https://m.test/info?a=one,two", Basic realm="x", scope=ignored
    );
    try t.expectEqualStrings("https://m.test/info?a=one,two", fields.metadata.?);
    try t.expectEqualStrings("repo read", fields.scope.?);
    try t.expectError(invalid, fields.add(a, "Bearer scope=other"));
    for ([_]Text{
        \\Bearer scope="read", SCOPE=read
        ,
        \\Bearer resource_metadata="unfinished
        ,
        \\Bearer scope="read"suffix
        ,
        \\Bearer resource_metadata=""
        ,
    }) |bad| {
        var parsed: Challenge = .{};
        try t.expectError(invalid, parsed.add(a, bad));
    }
}
