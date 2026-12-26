const std = @import("std");
const Allocator = std.mem.Allocator;

pub const File = struct {
    text: []const u8,
    version: u64,
};

/// In-memory host with exact, case-sensitive path keys.
pub const Workspace = struct {
    files: std.StringHashMapUnmanaged(File) = .empty,
    image_preview: []const u8 = "",
    search_page: []const u8 = "",

    pub fn deinit(self: *Workspace, gpa: Allocator) void {
        var it = self.files.iterator();
        while (it.next()) |entry| {
            gpa.free(entry.key_ptr.*);
            gpa.free(entry.value_ptr.text);
        }
        self.files.deinit(gpa);
        gpa.free(self.search_page);
        gpa.free(self.image_preview);
        self.* = .{};
    }

    pub fn put(self: *Workspace, gpa: Allocator, path: []const u8, text: []const u8) !void {
        if (path.len == 0) return error.InvalidPath;
        if (self.files.getPtr(path)) |file| {
            const version = try std.math.add(u64, file.version, 1);
            const copy = try gpa.dupe(u8, text);
            gpa.free(file.text);
            file.* = .{ .text = copy, .version = version };
            return;
        }
        const key = try gpa.dupe(u8, path);
        errdefer gpa.free(key);
        const copy = try gpa.dupe(u8, text);
        errdefer gpa.free(copy);
        try self.files.putNoClobber(gpa, key, .{ .text = copy, .version = 1 });
    }

    /// Text is borrowed until the next successful write to this path or deinit.
    pub fn read(self: *const Workspace, path: []const u8) !File {
        if (path.len == 0) return error.InvalidPath;
        return self.files.get(path) orelse error.FileNotFound;
    }

    /// Compare and write in one host operation. No version is valid for
    /// both creation and replacement.
    pub fn write(self: *Workspace, gpa: Allocator, path: []const u8, version: u64, content: []const u8) !void {
        const current = if (self.files.get(path)) |file| file.version else 0;
        if (current != version) return error.VersionConflict;
        try self.put(gpa, path, content);
    }

    pub fn edit(self: *Workspace, gpa: Allocator, path: []const u8, version: u64, old: []const u8, new: []const u8) !void {
        if (path.len == 0) return error.InvalidPath;
        const file = self.files.getPtr(path) orelse return error.FileNotFound;
        if (file.version != version) return error.VersionConflict;
        if (old.len == 0) return error.EmptyMatch;
        const start = std.mem.find(u8, file.text, old) orelse return error.NoMatch;
        // Advance one byte so overlapping occurrences also count.
        if (std.mem.find(u8, file.text[start + 1 ..], old) != null) return error.AmbiguousMatch;

        const next = try std.math.add(u64, version, 1);
        const len = try std.math.add(usize, file.text.len - old.len, new.len);
        const result = try gpa.alloc(u8, len);
        @memcpy(result[0..start], file.text[0..start]);
        @memcpy(result[start..][0..new.len], new);
        @memcpy(result[start + new.len ..], file.text[start + old.len ..]);
        gpa.free(file.text);
        file.* = .{ .text = result, .version = next };
    }
};

const testing = std.testing;

fn expectFile(ws: *const Workspace, path: []const u8, version: u64, text: []const u8) !void {
    const file = try ws.read(path);
    try testing.expectEqual(version, file.version);
    try testing.expectEqualStrings(text, file.text);
}

test "owned inputs, borrowed replacement, deletion and independent versions" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    var path = "one".*;
    var text = "abc".*;
    try ws.put(gpa, &path, &text);
    path[0] = 'X';
    text[0] = 'X';
    try ws.put(gpa, "two", "second");
    try expectFile(&ws, "one", 1, "abc");
    const original = try ws.read("one");
    try ws.edit(gpa, "one", original.version, "b", original.text);
    try expectFile(&ws, "one", 2, "aabcc");
    try ws.edit(gpa, "one", 2, "aabcc", "");
    try expectFile(&ws, "one", 3, "");
    try ws.put(gpa, "one", "fresh");
    try expectFile(&ws, "one", 4, "fresh");
    try expectFile(&ws, "two", 1, "second");
}

test "failed conditions preserve contents and version" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try testing.expectError(error.FileNotFound, ws.read("missing"));
    try testing.expectError(error.FileNotFound, ws.edit(gpa, "missing", 1, "a", "b"));
    try ws.put(gpa, "p", "aaa");
    try ws.put(gpa, "p", "aaa");
    try testing.expectError(error.VersionConflict, ws.edit(gpa, "p", 1, "aaa", "b"));
    try testing.expectError(error.EmptyMatch, ws.edit(gpa, "p", 2, "", "b"));
    try testing.expectError(error.NoMatch, ws.edit(gpa, "p", 2, "x", "b"));
    try testing.expectError(error.AmbiguousMatch, ws.edit(gpa, "p", 2, "aa", "b"));
    try expectFile(&ws, "p", 2, "aaa");
    const max = std.math.maxInt(u64);
    ws.files.getPtr("p").?.version = max;
    try testing.expectError(error.Overflow, ws.edit(gpa, "p", max, "aaa", "b"));
    try testing.expectError(error.Overflow, ws.put(gpa, "p", "b"));
    try expectFile(&ws, "p", max, "aaa");
}

fn exerciseFailures(gpa: Allocator) !void {
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "p", "original");
    ws.put(gpa, "p", "updated") catch |err| {
        try expectFile(&ws, "p", 1, "original");
        return err;
    };
    ws.edit(gpa, "p", 2, "date", "grade") catch |err| {
        try expectFile(&ws, "p", 2, "updated");
        return err;
    };
    try expectFile(&ws, "p", 3, "upgraded");
}

test "allocation failures are atomic and leak free" {
    try testing.checkAllAllocationFailures(testing.allocator, exerciseFailures, .{});
}

test "conditional writes distinguish create, replace and stale versions" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try testing.expectError(error.VersionConflict, ws.write(gpa, "p", 1, "missing"));
    try ws.write(gpa, "p", 0, "first");
    try testing.expectError(error.VersionConflict, ws.write(gpa, "p", 0, "duplicate"));
    try ws.write(gpa, "p", 1, "second");
    try testing.expectError(error.VersionConflict, ws.write(gpa, "p", 1, "stale"));
    try expectFile(&ws, "p", 2, "second");
}
