//! Portable Octoii Coding Agent library.
const std = @import("std");

/// RFC-0003 names reserved for direct model calls.
pub const BuiltinTool = enum {
    read,
    write,
    edit,
    grep,
    glob,
    shell,
    execute,

    pub fn fromName(name: []const u8) ?BuiltinTool {
        return std.meta.stringToEnum(BuiltinTool, name);
    }
};

test "only the seven reserved names identify built-in tools" {
    const names = [_][]const u8{ "read", "write", "edit", "grep", "glob", "shell", "execute" };
    try std.testing.expectEqual(names.len, @typeInfo(BuiltinTool).@"enum".field_names.len);
    for (names) |name| {
        try std.testing.expectEqualStrings(name, @tagName(BuiltinTool.fromName(name).?));
    }
    try std.testing.expect(BuiltinTool.fromName("github.create_issue") == null);
    try std.testing.expect(BuiltinTool.fromName("Read") == null);
}

pub const model = @import("model.zig");
pub const thread = @import("thread.zig");
pub const Thread = thread.Thread;
pub const memory = @import("memory.zig");

test {
    _ = model;
    _ = thread;
    _ = memory;
}
