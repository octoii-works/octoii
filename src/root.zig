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

pub const ids = @import("ids.zig");
pub const events = @import("events.zig");
pub const native = @import("native.zig");
pub const stream = @import("stream.zig");
pub const provider = @import("provider.zig");
pub const config = @import("config.zig");
pub const embedding = @import("embedding.zig");
pub const journal = @import("journal.zig");
pub const instructions = @import("instructions.zig");
pub const blobs = @import("blobs.zig");
pub const preparation = @import("preparation.zig");
pub const compaction = @import("compaction.zig");
pub const history = @import("history.zig");
pub const registry = @import("registry.zig");
pub const context = @import("context.zig");
pub const storage = @import("storage.zig");
pub const disk = @import("disk.zig");
pub const codemode = @import("codemode.zig");
pub const model = @import("model.zig");
pub const thread = @import("thread.zig");
pub const api = @import("api.zig");
pub const Thread = api.Thread;
pub const shell = @import("shell.zig");
pub const memory = @import("memory.zig");
pub const workspace = @import("workspace.zig");

test {
    _ = ids;
    _ = events;
    _ = api;
    _ = model;
    _ = codemode;
    _ = preparation;
    _ = compaction;
    _ = history;
    _ = registry;
    _ = context;
    _ = native;
    _ = stream;
    _ = provider;
    _ = config;
    _ = embedding;
    _ = journal;
    _ = disk;
    _ = @import("recovery.zig");
    _ = instructions;
    _ = blobs;
    _ = storage;
    _ = thread;
    _ = memory;
    _ = shell;
    _ = workspace;
}
