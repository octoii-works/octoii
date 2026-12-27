//! RFC-0005 discovery over separately authorized in-memory roots. Discovery
//! results are snapshots owned by the caller's arena, independent of writes.
const std = @import("std");
const mem = std.mem;
const Workspace = @import("workspace.zig").Workspace;
const FileVersion = @import("ids.zig").FileVersion;

pub const Roots = struct {
    project: *const Workspace,
    user: ?*const Workspace = null,

    fn workspace(self: Roots, root: Root) !*const Workspace {
        return switch (root) {
            .project => self.project,
            .user => self.user orelse error.UserRootUnavailable,
        };
    }
};

pub const Root = enum { user, project };
pub const Source = struct {
    root: Root,
    path: []const u8,
    version: FileVersion,

    pub fn seen(self: Source, previous: []const Instruction) bool {
        for (previous) |item| {
            const old = item.source;
            if (old.root == self.root and old.version.eql(self.version) and mem.eql(u8, old.path, self.path)) return true;
        }
        return false;
    }
};

pub const Instruction = struct {
    source: Source,
    /// Empty for the user and project defaults, otherwise a project directory.
    scope: []const u8,
    text: []const u8,

    /// Expects a canonical project-relative path.
    pub fn applies(self: Instruction, path: []const u8) bool {
        return self.scope.len == 0 or (mem.startsWith(u8, path, self.scope) and
            (path.len == self.scope.len or path[self.scope.len] == '/'));
    }
};

const max_path = 4096;

fn validatePath(path: []const u8) !void {
    if (path.len > max_path or mem.startsWith(u8, path, "/") or
        mem.findAny(u8, path, "\x00\\:") != null or !std.unicode.utf8ValidateSlice(path)) return error.InvalidPath;
    var parts = mem.splitScalar(u8, path, '/');
    while (parts.next()) |part| if (mem.eql(u8, part, "..")) return error.InvalidPath;
}

/// Pass directories, not file names. An empty list loads just the defaults.
/// Filter by applies() for each target. Later matching instructions take priority.
pub fn discover(arena: mem.Allocator, roots: Roots, directories: []const []const u8) ![]const Instruction {
    return discoverFrom(arena, roots, directories);
}

fn discoverFrom(arena: mem.Allocator, roots: anytype, directories: []const []const u8) ![]const Instruction {
    if (directories.len > 64) return error.TooManyDirectories;
    var list: std.ArrayList(Instruction) = .empty;
    var remaining: usize = 256 * 1024;
    if (roots.user) |user| try appendInstruction(arena, &list, &remaining, user, .user, ".octoii/AGENTS.md", "");
    try appendInstruction(arena, &list, &remaining, roots.project, .project, "AGENTS.md", "");
    for (directories) |dir| {
        try validatePath(dir);
        var buf: [max_path]u8 = undefined;
        var len: usize = 0;
        var depth: usize = 0;
        var parts = mem.tokenizeScalar(u8, dir, '/');
        while (parts.next()) |part| {
            if (mem.eql(u8, part, ".")) continue;
            depth += 1;
            if (depth > 32) return error.DirectoryTooDeep;
            const suffix = "/AGENTS.md";
            if (len + 1 + part.len + suffix.len > buf.len) return error.InvalidPath;
            if (len != 0) {
                buf[len] = '/';
                len += 1;
            }
            @memcpy(buf[len..][0..part.len], part);
            len += part.len;
            @memcpy(buf[len..][0..suffix.len], suffix);
            try appendInstruction(arena, &list, &remaining, roots.project, .project, buf[0 .. len + suffix.len], buf[0..len]);
        }
    }
    return list.items;
}

fn appendInstruction(arena: mem.Allocator, list: *std.ArrayList(Instruction), remaining: *usize, ws: anytype, root: Root, path: []const u8, scope: []const u8) !void {
    for (list.items) |existing| if (existing.source.root == root and mem.eql(u8, existing.source.path, path)) return;
    const file = ws.read(path) catch |err| switch (err) {
        error.FileNotFound => return,
        else => return err,
    };
    if (list.items.len >= 128 or file.text.len > 64 * 1024 or path.len + file.text.len > remaining.*) return error.InstructionsTooLarge;
    if (!std.unicode.utf8ValidateSlice(file.text)) return error.InvalidInstruction;
    remaining.* -= path.len + file.text.len;
    const key = try arena.dupe(u8, path);
    try list.append(arena, .{
        .source = .{ .root = root, .path = key, .version = file.version },
        .scope = key[0..scope.len],
        .text = try arena.dupe(u8, file.text),
    });
}

pub const Skill = struct {
    source: Source,
    name: []const u8,
    description: []const u8,
    shadowed: bool,

    /// Empty relative path reads SKILL.md. Resource paths stay below its
    /// directory. The returned bytes borrow the workspace until replacement.
    pub fn read(self: Skill, roots: Roots, relative: []const u8) ![]const u8 {
        const ws = try roots.workspace(self.source.root);
        const file = try ws.read(self.source.path);
        if (!file.version.eql(self.source.version)) return error.StaleSkill;
        if (relative.len == 0) return file.text;
        try validatePath(relative);
        var parts = mem.splitScalar(u8, relative, '/');
        while (parts.next()) |part| if (part.len == 0 or mem.eql(u8, part, ".")) return error.InvalidPath;
        var buf: [max_path]u8 = undefined;
        const dir = self.source.path[0 .. self.source.path.len - "SKILL.md".len];
        const path = std.fmt.bufPrint(&buf, "{s}{s}", .{ dir, relative }) catch return error.InvalidPath;
        return (try ws.read(path)).text;
    }
};

pub const Index = struct {
    /// Priority order, including shadowed entries for conflict reporting.
    entries: []const Skill,
    incomplete: std.EnumSet(Root) = .empty,

    pub fn find(self: Index, name: []const u8) ?Skill {
        for (self.entries) |skill| if (mem.eql(u8, skill.name, name)) return skill;
        return null;
    }
};

const Metadata = struct { name: []const u8, description: []const u8 };

/// Accept single-line front matter scalars. Never scan the body for metadata.
fn metadata(text: []const u8) !Metadata {
    var lines = mem.splitScalar(u8, text[0..@min(text.len, 8192)], '\n');
    if (!mem.eql(u8, mem.trimEnd(u8, lines.first(), "\r"), "---")) return error.InvalidSkill;
    var name: ?[]const u8 = null;
    var description: ?[]const u8 = null;
    while (lines.next()) |raw| {
        const line = mem.trimEnd(u8, raw, "\r");
        if (mem.eql(u8, line, "---")) {
            if (lines.index == null and text.len > 8192) return error.InvalidSkill;
            return .{ .name = name orelse return error.InvalidSkill, .description = description orelse return error.InvalidSkill };
        }
        const colon = mem.findScalar(u8, line, ':') orelse continue;
        const key = line[0..colon];
        const is_name = mem.eql(u8, key, "name");
        if (!is_name and !mem.eql(u8, key, "description")) continue;
        const slot = if (is_name) &name else &description;
        var value = mem.trim(u8, line[colon + 1 ..], " \t");
        if (value.len >= 2 and (value[0] == '"' or value[0] == '\'') and value[value.len - 1] == value[0])
            value = value[1 .. value.len - 1];
        if (slot.* != null or value.len == 0 or value.len > (if (is_name) @as(usize, 128) else 1024) or
            !std.unicode.utf8ValidateSlice(value)) return error.InvalidSkill;
        slot.* = value;
    }
    return error.InvalidSkill;
}

fn less(_: void, a: []const u8, b: []const u8) bool {
    return mem.lessThan(u8, a, b);
}

/// The flat workspace has no directory iterator. Skip oversized roots instead
/// of depending on hash iteration order for a partial index.
pub fn indexSkills(arena: mem.Allocator, roots: Roots) !Index {
    var result: Index = .{ .entries = &.{} };
    var entries: std.ArrayList(Skill) = .empty;
    var remaining: usize = 128 * 1024;
    for ([_]Root{ .project, .user }) |root| {
        const ws = roots.workspace(root) catch continue;
        if (ws.files.count() > 16384) {
            result.incomplete.insert(root);
            continue;
        }
        scan: for ([_][]const u8{ ".octoii/skills/", ".agents/skills/" }) |prefix| {
            var paths: [256][]const u8 = undefined;
            var count: usize = 0;
            var keys = ws.files.keyIterator();
            while (keys.next()) |key| {
                const path = key.*;
                if (!mem.startsWith(u8, path, prefix) or !mem.endsWith(u8, path, "/SKILL.md")) continue;
                validatePath(path) catch {
                    result.incomplete.insert(root);
                    continue;
                };
                const tail = path[prefix.len..];
                const depth = mem.countScalar(u8, tail, '/');
                if (depth == 0 or depth > 8 or tail[0] == '/' or mem.find(u8, tail, "//") != null or
                    mem.find(u8, path, "/./") != null)
                {
                    result.incomplete.insert(root);
                    continue;
                }
                if (count == paths.len) {
                    result.incomplete.insert(root);
                    continue :scan;
                }
                paths[count] = path;
                count += 1;
            }
            mem.sort([]const u8, paths[0..count], {}, less);
            for (paths[0..count]) |path| {
                const file = try ws.read(path);
                const meta = metadata(file.text) catch {
                    result.incomplete.insert(root);
                    continue;
                };
                const size = path.len + meta.name.len + meta.description.len;
                if (entries.items.len == 256 or size > remaining) {
                    result.incomplete.insert(root);
                    continue;
                }
                remaining -= size;
                const shadowed = result.find(meta.name) != null;
                try entries.append(arena, .{
                    .source = .{ .root = root, .path = try arena.dupe(u8, path), .version = file.version },
                    .name = try arena.dupe(u8, meta.name),
                    .description = try arena.dupe(u8, meta.description),
                    .shadowed = shadowed,
                });
                result.entries = entries.items;
            }
        }
    }
    return result;
}

const testing = std.testing;
const fixture = "---\nname: check\ndescription: 'Check files'\n---\nOnly read on demand.";

fn snapshots(gpa: mem.Allocator) !void {
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    var project: Workspace = .{};
    defer project.deinit(gpa);
    var user: Workspace = .{};
    defer user.deinit(gpa);
    const roots: Roots = .{ .project = &project, .user = &user };
    try user.put(gpa, ".octoii/AGENTS.md", "user");
    try user.put(gpa, "AGENTS.md", "ignored");
    try project.put(gpa, "AGENTS.md", "project");
    try project.put(gpa, "src/AGENTS.md", "parent");
    try project.put(gpa, "src/lib/AGENTS.md", "child");
    try project.put(gpa, "docs/AGENTS.md", "sibling");
    const snapshot = try discover(arena.allocator(), roots, &.{ "src/./lib/", "docs", "src//lib" });
    try testing.expectEqual(5, snapshot.len);
    for (snapshot, [_][]const u8{ "user", "project", "parent", "child", "sibling" }) |item, expected|
        try testing.expectEqualStrings(expected, item.text);
    try testing.expect(snapshot[3].applies("src/lib/a"));
    try testing.expect(!snapshot[3].applies("src/library/a"));
    try testing.expect(!snapshot[4].applies("src/lib/a"));
    try project.put(gpa, "src/AGENTS.md", "changed");
    const current = try discover(arena.allocator(), .{ .project = &project }, &.{"src"});
    try testing.expectEqual(2, current.len);
    try testing.expect(current[0].source.seen(snapshot));
    try testing.expect(!current[1].source.seen(snapshot));
    try testing.expectEqualStrings("parent", snapshot[2].text);
    try project.put(gpa, ".agents/skills/check/SKILL.md", fixture);
    const index = try indexSkills(arena.allocator(), roots);
    try testing.expectEqualStrings("Check files", index.find("check").?.description);
}

test "directory snapshots, changed versions and allocation failures" {
    try testing.checkAllAllocationFailures(testing.allocator, snapshots, .{});
}

test "project precedes user, octoii precedes agents and conflicts remain visible" {
    const gpa = testing.allocator;
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    var project: Workspace = .{};
    defer project.deinit(gpa);
    var user: Workspace = .{};
    defer user.deinit(gpa);
    const roots: Roots = .{ .project = &project, .user = &user };
    const path = ".octoii/skills/a/SKILL.md";
    try user.put(gpa, path, fixture);
    try project.put(gpa, ".agents/skills/a/SKILL.md", fixture);
    try project.put(gpa, ".octoii/skills/z/SKILL.md", fixture);
    try project.put(gpa, path, fixture);
    try project.put(gpa, "skills/ignored/SKILL.md", fixture);
    try project.put(gpa, ".octoii/skills/a/ref/file", "resource");
    const index = try indexSkills(arena.allocator(), roots);
    try testing.expectEqual(4, index.entries.len);
    try testing.expect(!index.incomplete.contains(.project));
    const winner = index.find("check").?;
    try testing.expectEqualStrings(path, winner.source.path);
    try testing.expect(!winner.shadowed);
    for (index.entries[1..]) |skill| try testing.expect(skill.shadowed);
    try testing.expectEqual(Root.project, index.entries[2].source.root);
    try testing.expectEqual(Root.user, index.entries[3].source.root);
    try testing.expectEqualStrings(fixture, try winner.read(roots, ""));
    try testing.expectEqualStrings("resource", try winner.read(roots, "ref/file"));
    try testing.expectError(error.InvalidPath, winner.read(roots, "../other"));
    try project.put(gpa, path, "replacement");
    try testing.expectError(error.StaleSkill, winner.read(roots, ""));
    try testing.expectEqualStrings("Check files", winner.description);
}

test "reject invalid scopes, unreadable requirements and incomplete skill metadata" {
    const gpa = testing.allocator;
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    var project: Workspace = .{};
    defer project.deinit(gpa);
    const roots: Roots = .{ .project = &project };
    for ([_][]const u8{ "/abs", "src/../other", "C:/tmp", "a\\b", "a\x00b" }) |path|
        try testing.expectError(error.InvalidPath, discover(arena.allocator(), roots, &.{path}));
    try project.put(gpa, "AGENTS.md", "\xff");
    try testing.expectError(error.InvalidInstruction, discover(arena.allocator(), roots, &.{}));
    const oversized: [65537]u8 = @splat('x');
    try project.put(gpa, "AGENTS.md", &oversized);
    try testing.expectError(error.InstructionsTooLarge, discover(arena.allocator(), roots, &.{}));
    try project.put(gpa, ".agents/skills/a/SKILL.md", "---\nname: a\n---\ndescription: body");
    try project.put(gpa, ".agents/skills/a/b/c/d/e/f/g/h/i/SKILL.md", fixture);
    try project.put(gpa, ".agents/skills/../SKILL.md", fixture);
    const index = try indexSkills(arena.allocator(), roots);
    try testing.expect(index.incomplete.contains(.project));
    try testing.expect(!index.incomplete.contains(.user));
    try testing.expectEqual(0, index.entries.len);
}

test "fuzz bounded skill metadata" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var buf: [1024]u8 = undefined;
            _ = metadata(buf[0..smith.slice(&buf)]) catch return;
        }
    }.check, .{});
}

test "scan overflow skips the entire prefix and large bodies remain lazy" {
    const gpa = testing.allocator;
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    var project: Workspace = .{};
    defer project.deinit(gpa);
    const roots: Roots = .{ .project = &project };
    for (0..257) |i| {
        var buf: [64]u8 = undefined;
        const path = try std.fmt.bufPrint(&buf, ".agents/skills/{d}/SKILL.md", .{i});
        try project.put(gpa, path, fixture);
    }
    const body: [9000]u8 = @splat('x');
    try project.put(gpa, ".octoii/skills/check/SKILL.md", fixture ++ body);
    const index = try indexSkills(arena.allocator(), roots);
    try testing.expect(index.incomplete.contains(.project));
    try testing.expectEqual(1, index.entries.len);
    try testing.expectEqual(fixture.len + body.len, (try index.entries[0].read(roots, "")).len);
}

const Io = std.Io;
const File = @import("workspace.zig").File;

/// Open each component through its parent handle. Never allow an intermediate
/// symlink to redirect a read beyond an authorized directory.
fn openDirectory(io: Io, root: Io.Dir, path: []const u8, iterate: bool) !Io.Dir {
    try validatePath(path);
    var dir = try root.openDir(io, ".", .{ .iterate = iterate });
    errdefer dir.close(io);
    var parts = mem.tokenizeScalar(u8, path, '/');
    while (parts.next()) |part| {
        const next = try dir.openDir(io, part, .{ .iterate = iterate, .follow_symlinks = false });
        dir.close(io);
        dir = next;
    }
    return dir;
}

const NativeReader = struct {
    io: Io,
    arena: mem.Allocator,
    root: Io.Dir,

    fn read(self: NativeReader, path: []const u8) !File {
        return self.load(path, 65536, false);
    }

    fn load(self: NativeReader, path: []const u8, limit: usize, header: bool) !File {
        try validatePath(path);
        const dir = try openDirectory(self.io, self.root, std.fs.path.dirnamePosix(path) orelse "", false);
        defer dir.close(self.io);
        const name = std.fs.path.basenamePosix(path);
        if ((try dir.statFile(self.io, name, .{ .follow_symlinks = false })).kind != .file) return error.NotRegularFile;
        const file = try dir.openFile(self.io, name, .{ .follow_symlinks = false, .allow_directory = false });
        defer file.close(self.io);
        const stat = try file.stat(self.io);
        if (stat.kind != .file) return error.NotRegularFile;
        if (!header and stat.size > limit) return error.FileTooLarge;
        const bytes = try self.arena.alloc(u8, @intCast(@min(limit, stat.size)));
        if (try file.readPositionalAll(self.io, bytes, 0) != bytes.len) return error.FileChanged;
        const after = try file.stat(self.io);
        if (after.size != stat.size or after.mtime.nanoseconds != stat.mtime.nanoseconds) return error.FileChanged;
        var h = std.crypto.hash.Blake3.init(.{});
        var meta: [24]u8 = undefined;
        mem.writeInt(u64, meta[0..8], stat.size, .big);
        mem.writeInt(i128, meta[8..24], stat.mtime.nanoseconds, .big);
        h.update(&meta);
        h.update(bytes[0..@min(bytes.len, 8193)]);
        var out: [32]u8 = undefined;
        h.final(&out);
        return .{ .text = bytes, .version = .{ .bytes = out[0..16].* } };
    }
};

pub const NativeRoots = struct {
    project: Io.Dir,
    user: ?Io.Dir = null,

    pub fn rules(self: NativeRoots, arena: mem.Allocator, io: Io, directories: []const []const u8) ![]const Instruction {
        const project = NativeReader{ .io = io, .arena = arena, .root = self.project };
        const user: ?NativeReader = if (self.user) |dir| .{ .io = io, .arena = arena, .root = dir } else null;
        return discoverFrom(arena, .{ .project = project, .user = user }, directories);
    }

    pub fn skills(self: NativeRoots, arena: mem.Allocator, io: Io) !Index {
        var project: Workspace = .{};
        var user: Workspace = .{};
        var incomplete: std.EnumSet(Root) = .empty;
        for ([_]Root{ .project, .user }) |root| {
            const dir = if (root == .project) self.project else self.user orelse continue;
            const reader: NativeReader = .{ .io = io, .arena = arena, .root = dir };
            const ws = if (root == .project) &project else &user;
            for ([_][]const u8{ ".octoii/skills", ".agents/skills" }) |prefix| {
                const base = openDirectory(io, dir, prefix, true) catch |err| switch (err) {
                    error.FileNotFound => continue,
                    error.Canceled => return err,
                    else => {
                        incomplete.insert(root);
                        continue;
                    },
                };
                defer base.close(io);
                var scan = Scan{ .reader = reader };
                scan.walk(base, prefix, 0) catch |err| switch (err) {
                    error.OutOfMemory, error.Canceled => return err,
                    else => {
                        incomplete.insert(root);
                        continue;
                    },
                };
                for (scan.paths.items) |path| {
                    const info = reader.load(path, 8193, true) catch |err| switch (err) {
                        error.OutOfMemory, error.Canceled => return err,
                        else => {
                            incomplete.insert(root);
                            continue;
                        },
                    };
                    try ws.files.put(arena, path, info);
                }
            }
        }
        var result = try indexSkills(arena, .{ .project = &project, .user = &user });
        result.incomplete.setUnion(incomplete);
        return result;
    }

    pub fn readSkill(self: NativeRoots, arena: mem.Allocator, io: Io, skill: Skill, relative: []const u8) ![]const u8 {
        const dir = if (skill.source.root == .project) self.project else self.user orelse return error.UserRootUnavailable;
        const reader: NativeReader = .{ .io = io, .arena = arena, .root = dir };
        const path = skill.source.path;
        if (!(mem.startsWith(u8, path, ".octoii/skills/") or mem.startsWith(u8, path, ".agents/skills/")) or
            !mem.endsWith(u8, path, "/SKILL.md")) return error.InvalidPath;
        const current = try reader.load(path, if (relative.len == 0) 1024 * 1024 else 8193, relative.len != 0);
        if (!current.version.eql(skill.source.version)) return error.StaleSkill;
        if (relative.len == 0) return current.text;
        try validatePath(relative);
        const prefix = path[0 .. path.len - "SKILL.md".len];
        if (prefix.len + relative.len > max_path) return error.InvalidPath;
        return (try reader.load(try mem.concat(arena, u8, &.{ prefix, relative }), 1024 * 1024, false)).text;
    }
};

const Scan = struct {
    reader: NativeReader,
    entries: usize = 0,
    paths: std.ArrayList([]const u8) = .empty,

    fn walk(self: *Scan, dir: Io.Dir, prefix: []const u8, depth: usize) !void {
        var it = dir.iterate();
        const io = self.reader.io;
        while (try it.next(io)) |entry| {
            self.entries += 1;
            if (self.entries > 4096) return error.ScanLimit;
            if (entry.kind == .sym_link) return error.UnsafeSkillPath;
            if (entry.kind != .directory and !(depth != 0 and entry.kind == .file and mem.eql(u8, entry.name, "SKILL.md"))) continue;
            if (prefix.len + entry.name.len + 1 > max_path) return error.ScanLimit;
            const path = try mem.concat(self.reader.arena, u8, &.{ prefix, "/", entry.name });
            if (entry.kind == .directory) {
                if (depth >= 8) return error.ScanLimit;
                const child = try dir.openDir(io, entry.name, .{ .iterate = true, .follow_symlinks = false });
                defer child.close(io);
                try self.walk(child, path, depth + 1);
            } else {
                if (self.paths.items.len == 256) return error.ScanLimit;
                try self.paths.append(self.reader.arena, path);
            }
        }
    }
};

test "native roots load scoped rules and skill headers, reject redirection and stale skill reads" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const io = testing.io;
    var project = testing.tmpDir(.{});
    defer project.cleanup();
    var home = testing.tmpDir(.{});
    defer home.cleanup();
    const roots: NativeRoots = .{ .project = project.dir, .user = home.dir };
    var scratch = std.heap.ArenaAllocator.init(testing.allocator);
    defer scratch.deinit();
    const a = scratch.allocator();
    try project.dir.createDirPath(io, "src/lib");
    try home.dir.createDirPath(io, ".octoii");
    try home.dir.writeFile(io, .{ .sub_path = ".octoii/AGENTS.md", .data = "personal" });
    try project.dir.writeFile(io, .{ .sub_path = "src/AGENTS.md", .data = "local" });
    const list = try roots.rules(a, io, &.{"src/lib"});
    try testing.expectEqual(2, list.len);
    try testing.expectEqualStrings("personal", list[0].text);
    try testing.expectEqualStrings("src", list[1].scope);
    try project.dir.createDirPath(io, ".octoii/skills/check");
    const path = ".octoii/skills/check/SKILL.md";
    try project.dir.writeFile(io, .{ .sub_path = path, .data = fixture });
    try project.dir.writeFile(io, .{ .sub_path = ".octoii/skills/check/ref", .data = "file" });
    const index = try roots.skills(a, io);
    const skill = index.find("check").?;
    try testing.expectEqualStrings(fixture, try roots.readSkill(a, io, skill, ""));
    try testing.expectEqualStrings("file", try roots.readSkill(a, io, skill, "ref"));
    try testing.expectError(error.InvalidPath, roots.readSkill(a, io, skill, "../secret"));
    if (@import("builtin").os.tag != .windows) {
        try project.dir.symLink(io, "ref", ".octoii/skills/check/link", .{});
        try testing.expectError(error.NotRegularFile, roots.readSkill(a, io, skill, "link"));
    }
    try project.dir.writeFile(io, .{ .sub_path = path, .data = "new" });
    try testing.expectError(error.StaleSkill, roots.readSkill(a, io, skill, ""));
}
