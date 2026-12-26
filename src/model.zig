//! One fixed-response stream per attempt. The adapter supplies a complete
//! name with each call and maps truncation or EOF without success to interrupted.
const std = @import("std");
const Allocator = std.mem.Allocator;

pub const Image = @import("image.zig").Image;

pub const Call = struct { name: []const u8, arguments: []const u8 };
pub const Response = struct { text: []const u8 = "", calls: []const Call = &.{} };
pub const Event = union(enum) {
    text: []const u8,
    call: Call,
    arguments: []const u8,
    completed,
    interrupted,
};

pub const Builder = struct {
    pub const max_bytes = 1024 * 1024;
    pub const max_arguments = 256 * 1024;
    pub const max_name = 256;
    pub const max_calls = 64;
    const Pending = struct {
        name: []const u8,
        arguments: std.ArrayList(u8) = .empty,
    };

    text: std.ArrayList(u8) = .empty,
    pending: std.ArrayList(Pending) = .empty,
    calls: []Call = &.{},
    remaining: usize = max_bytes,
    closed: bool = false,

    pub fn deinit(self: *Builder, gpa: Allocator) void {
        gpa.free(self.calls);
        for (self.pending.items) |*item| {
            gpa.free(item.name);
            item.arguments.deinit(gpa);
        }
        self.pending.deinit(gpa);
        self.text.deinit(gpa);
        self.* = undefined;
    }

    /// Input is borrowed only during push. A successful response borrows
    /// the builder until deinit. Any error permanently closes this attempt.
    pub fn push(self: *Builder, gpa: Allocator, event: Event) !?Response {
        if (self.closed) return error.StreamClosed;
        errdefer self.closed = true;
        switch (event) {
            .interrupted => return error.Interrupted,
            .completed => {
                self.closed = true;
                if (!std.unicode.utf8ValidateSlice(self.text.items)) return error.InvalidText;
                self.calls = try gpa.alloc(Call, self.pending.items.len);
                for (self.pending.items, self.calls) |item, *call| {
                    const args = item.arguments.items;
                    if (!try std.json.validate(gpa, args)) return error.InvalidArguments;
                    call.* = .{ .name = item.name, .arguments = args };
                }
                return .{ .text = self.text.items, .calls = self.calls };
            },
            .text => |bytes| {
                if (bytes.len > self.remaining) return error.ResponseTooLarge;
                try self.text.appendSlice(gpa, bytes);
                self.remaining -= bytes.len;
            },
            .call => |call| {
                if (self.pending.items.len >= max_calls) return error.TooManyCalls;
                if (call.name.len == 0 or call.name.len > max_name or
                    !std.unicode.utf8ValidateSlice(call.name)) return error.InvalidName;
                if (call.name.len > self.remaining or call.arguments.len > self.remaining - call.name.len or
                    call.arguments.len > max_arguments) return error.ResponseTooLarge;
                try self.pending.ensureUnusedCapacity(gpa, 1);
                self.pending.appendAssumeCapacity(.{ .name = try gpa.dupe(u8, call.name) });
                self.remaining -= call.name.len;
                try self.appendArguments(gpa, call.arguments);
            },
            .arguments => |bytes| try self.appendArguments(gpa, bytes),
        }
        return null;
    }

    fn appendArguments(self: *Builder, gpa: Allocator, bytes: []const u8) !void {
        const items = self.pending.items;
        if (items.len == 0) return error.UnexpectedArguments;
        const args = &items[items.len - 1].arguments;
        if (bytes.len > self.remaining or bytes.len > max_arguments - args.items.len)
            return error.ResponseTooLarge;
        try args.appendSlice(gpa, bytes);
        self.remaining -= bytes.len;
    }
};

const testing = std.testing;

fn fragmented(gpa: Allocator) !void {
    var b: Builder = .{};
    defer b.deinit(gpa);
    var name = "read".*;
    var initial = "{".*;
    try testing.expect(try b.push(gpa, .{ .call = .{ .name = &name, .arguments = &initial } }) == null);
    name[0] = 'x';
    initial[0] = 'x';
    for ("你好") |byte| {
        var tmp = [1]u8{byte};
        try testing.expect(try b.push(gpa, .{ .text = &tmp }) == null);
        tmp[0] = 0;
    }
    for ("\"path\":\"中文\"}") |byte| {
        var tmp = [1]u8{byte};
        try testing.expect(try b.push(gpa, .{ .arguments = &tmp }) == null);
        tmp[0] = 0;
    }
    try testing.expect(try b.push(gpa, .{ .call = .{ .name = "read", .arguments = "{}" } }) == null);
    const result = (try b.push(gpa, .completed)).?;
    try testing.expectError(error.StreamClosed, b.push(gpa, .completed));
    try testing.expectError(error.StreamClosed, b.push(gpa, .{ .text = "late" }));
    try testing.expectEqualStrings("你好", result.text);
    try testing.expectEqual(2, result.calls.len);
    try testing.expectEqualStrings("read", result.calls[0].name);
    try testing.expectEqualStrings("{\"path\":\"中文\"}", result.calls[0].arguments);
    try testing.expectEqualStrings("{}", result.calls[1].arguments);
}

test "fragmented input is owned and published once, with cleanup at every allocation failure" {
    try testing.checkAllAllocationFailures(testing.allocator, fragmented, .{});
}

test "interruption discards even syntactically complete calls" {
    const gpa = testing.allocator;
    var b: Builder = .{};
    defer b.deinit(gpa);
    try testing.expect(try b.push(gpa, .{ .call = .{ .name = "read", .arguments = "{}" } }) == null);
    try testing.expectError(error.Interrupted, b.push(gpa, .interrupted));
    try testing.expectError(error.StreamClosed, b.push(gpa, .completed));
}

test "a truncated last argument invalidates the batch" {
    const gpa = testing.allocator;
    var b: Builder = .{};
    defer b.deinit(gpa);
    for ([_][]const u8{ "{}", "{" }) |args|
        try testing.expect(try b.push(gpa, .{ .call = .{ .name = "read", .arguments = args } }) == null);
    try testing.expectError(error.InvalidArguments, b.push(gpa, .completed));
    try testing.expectError(error.StreamClosed, b.push(gpa, .completed));
}

test "unexpected delta and cumulative size overflow close the stream" {
    const gpa = testing.allocator;
    var orphan: Builder = .{};
    defer orphan.deinit(gpa);
    try testing.expectError(error.UnexpectedArguments, orphan.push(gpa, .{ .arguments = "{}" }));
    try testing.expectError(error.StreamClosed, orphan.push(gpa, .completed));

    var b: Builder = .{};
    defer b.deinit(gpa);
    const chunk: [4096]u8 = @splat(97);
    for (0..Builder.max_bytes / chunk.len) |_|
        try testing.expect(try b.push(gpa, .{ .text = &chunk }) == null);
    try testing.expectError(error.ResponseTooLarge, b.push(gpa, .{ .text = "x" }));
    try testing.expectError(error.StreamClosed, b.push(gpa, .completed));
}

test "call count and argument limits apply across events" {
    const gpa = testing.allocator;
    const call: Event = .{ .call = .{ .name = "read", .arguments = "{}" } };
    var many: Builder = .{};
    defer many.deinit(gpa);
    for (0..Builder.max_calls) |_|
        try testing.expect(try many.push(gpa, call) == null);
    try testing.expectError(error.TooManyCalls, many.push(gpa, call));

    var large: Builder = .{};
    defer large.deinit(gpa);
    try testing.expect(try large.push(gpa, call) == null);
    const spaces: [4096]u8 = @splat(' ');
    for (0..Builder.max_arguments / spaces.len - 1) |_|
        try testing.expect(try large.push(gpa, .{ .arguments = &spaces }) == null);
    try testing.expect(try large.push(gpa, .{ .arguments = spaces[2..] }) == null);
    try testing.expectError(error.ResponseTooLarge, large.push(gpa, .{ .arguments = " " }));
}

test "text-only response requires complete UTF-8" {
    const gpa = testing.allocator;
    var b: Builder = .{};
    defer b.deinit(gpa);
    try testing.expect(try b.push(gpa, .{ .text = "hello" }) == null);
    const response = (try b.push(gpa, .completed)).?;
    try testing.expectEqualStrings("hello", response.text);
    try testing.expectEqual(0, response.calls.len);

    var truncated: Builder = .{};
    defer truncated.deinit(gpa);
    try testing.expect(try truncated.push(gpa, .{ .text = "你"[0..1] }) == null);
    try testing.expectError(error.InvalidText, truncated.push(gpa, .completed));
}
