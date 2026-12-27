//! Official in-memory Workspace implementation (RFC-0003).
//! Tracks 16-byte opaque FileVersions and enforces conditional writes and edits.
const std = @import("std");
const ids = @import("ids.zig");
const Allocator = std.mem.Allocator;

pub const FileVersion = ids.FileVersion;
pub const WriteCondition = ids.WriteCondition;

pub const File = struct {
    text: []const u8,
    version: FileVersion,
};

/// In-memory workspace with exact, case-sensitive path keys.
pub const Workspace = struct {
    files: std.StringHashMapUnmanaged(File) = .empty,
    next_version: u128 = 0,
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

    fn allocVersion(self: *Workspace) !FileVersion {
        const next = try std.math.add(u128, self.next_version, 1);
        self.next_version = next;
        return FileVersion.fromU128(next);
    }

    pub fn put(self: *Workspace, gpa: Allocator, path: []const u8, text: []const u8) !void {
        if (path.len == 0) return error.InvalidPath;
        if (self.files.getPtr(path)) |file| {
            const next = try std.math.add(u128, self.next_version, 1);
            const copy = try gpa.dupe(u8, text);
            gpa.free(file.text);
            self.next_version = next;
            file.* = .{ .text = copy, .version = FileVersion.fromU128(next) };
            return;
        }
        const next = try std.math.add(u128, self.next_version, 1);
        const key = try gpa.dupe(u8, path);
        errdefer gpa.free(key);
        const copy = try gpa.dupe(u8, text);
        errdefer gpa.free(copy);
        try self.files.putNoClobber(gpa, key, .{ .text = copy, .version = FileVersion.fromU128(next) });
        self.next_version = next;
    }

    /// Text is borrowed until the next successful write to this path or deinit.
    pub fn read(self: *const Workspace, path: []const u8) !File {
        if (path.len == 0) return error.InvalidPath;
        return self.files.get(path) orelse error.FileNotFound;
    }

    /// Compare and write in one atomic operation. Explicitly distinguishes
    /// `missing` (create), `any` (unconditional replace/create), and `version`.
    pub fn write(self: *Workspace, gpa: Allocator, path: []const u8, condition: WriteCondition, expected: ?FileVersion, content: []const u8) !void {
        if (path.len == 0) return error.InvalidPath;
        switch (condition) {
            .missing => {
                if (expected != null) return error.InvalidVersion;
                if (self.files.contains(path)) return error.VersionConflict;
            },
            .any => {
                if (expected != null) return error.InvalidVersion;
            },
            .version => {
                const want = expected orelse return error.InvalidVersion;
                const current = self.files.get(path) orelse return error.VersionConflict;
                if (!current.version.eql(want)) return error.VersionConflict;
            },
        }
        try self.put(gpa, path, content);
    }

    pub fn edit(self: *Workspace, gpa: Allocator, path: []const u8, version: FileVersion, old: []const u8, new: []const u8) !void {
        if (path.len == 0) return error.InvalidPath;
        const file = self.files.getPtr(path) orelse return error.FileNotFound;
        if (!file.version.eql(version)) return error.VersionConflict;
        if (old.len == 0) return error.EmptyMatch;
        const start = std.mem.find(u8, file.text, old) orelse return error.NoMatch;
        // Advance one byte so overlapping occurrences also count.
        if (std.mem.find(u8, file.text[start + 1 ..], old) != null) return error.AmbiguousMatch;

        const next = try std.math.add(u128, self.next_version, 1);
        const len = try std.math.add(usize, file.text.len - old.len, new.len);
        const result = try gpa.alloc(u8, len);
        @memcpy(result[0..start], file.text[0..start]);
        @memcpy(result[start..][0..new.len], new);
        @memcpy(result[start + new.len ..], file.text[start + old.len ..]);
        gpa.free(file.text);
        self.next_version = next;
        file.* = .{ .text = result, .version = FileVersion.fromU128(next) };
    }
};

const testing = std.testing;

fn expectFile(ws: *const Workspace, path: []const u8, version: FileVersion, text: []const u8) !void {
    const file = try ws.read(path);
    try testing.expect(version.eql(file.version));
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
    try expectFile(&ws, "one", FileVersion.fromU128(1), "abc");
    const original = try ws.read("one");
    try ws.edit(gpa, "one", original.version, "b", original.text);
    try expectFile(&ws, "one", FileVersion.fromU128(3), "aabcc");
    try ws.edit(gpa, "one", FileVersion.fromU128(3), "aabcc", "");
    try expectFile(&ws, "one", FileVersion.fromU128(4), "");
    try ws.put(gpa, "one", "fresh");
    try expectFile(&ws, "one", FileVersion.fromU128(5), "fresh");
    try expectFile(&ws, "two", FileVersion.fromU128(2), "second");
}

test "failed conditions preserve contents and version" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try testing.expectError(error.FileNotFound, ws.read("missing"));
    try testing.expectError(error.FileNotFound, ws.edit(gpa, "missing", FileVersion.fromU128(1), "a", "b"));
    try ws.put(gpa, "p", "aaa");
    const v1 = (try ws.read("p")).version;
    try ws.put(gpa, "p", "aaa");
    const v2 = (try ws.read("p")).version;
    try testing.expectError(error.VersionConflict, ws.edit(gpa, "p", v1, "aaa", "b"));
    try testing.expectError(error.EmptyMatch, ws.edit(gpa, "p", v2, "", "b"));
    try testing.expectError(error.NoMatch, ws.edit(gpa, "p", v2, "x", "b"));
    try testing.expectError(error.AmbiguousMatch, ws.edit(gpa, "p", v2, "aa", "b"));
    try expectFile(&ws, "p", v2, "aaa");
    const max = std.math.maxInt(u128);
    ws.next_version = max;
    try testing.expectError(error.Overflow, ws.edit(gpa, "p", v2, "aaa", "b"));
    try testing.expectError(error.Overflow, ws.put(gpa, "p", "b"));
    try expectFile(&ws, "p", v2, "aaa");
}

fn exerciseFailures(gpa: Allocator) !void {
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "p", "original");
    ws.put(gpa, "p", "updated") catch |err| {
        try expectFile(&ws, "p", FileVersion.fromU128(1), "original");
        return err;
    };
    ws.edit(gpa, "p", FileVersion.fromU128(2), "date", "grade") catch |err| {
        try expectFile(&ws, "p", FileVersion.fromU128(2), "updated");
        return err;
    };
    try expectFile(&ws, "p", FileVersion.fromU128(3), "upgraded");
}

test "allocation failures are atomic and leak free" {
    try testing.checkAllAllocationFailures(testing.allocator, exerciseFailures, .{});
}

test "conditional writes distinguish missing, any, version and stale versions" {
    const gpa = testing.allocator;
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try testing.expectError(error.VersionConflict, ws.write(gpa, "p", .version, FileVersion.fromU128(1), "missing"));
    try testing.expectError(error.InvalidVersion, ws.write(gpa, "p", .version, null, "missing"));
    try testing.expectError(error.InvalidVersion, ws.write(gpa, "p", .missing, FileVersion.fromU128(1), "bad"));
    try ws.write(gpa, "p", .missing, null, "first");
    const v1 = (try ws.read("p")).version;
    try testing.expectError(error.VersionConflict, ws.write(gpa, "p", .missing, null, "duplicate"));
    try ws.write(gpa, "p", .version, v1, "second");
    try testing.expectError(error.VersionConflict, ws.write(gpa, "p", .version, v1, "stale"));
    try ws.write(gpa, "p", .any, null, "third");
    try testing.expectEqualStrings("third", (try ws.read("p")).text);
}
