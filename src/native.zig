//! Workspace tools anchored to an explicit directory. All result data lives
//! in the caller's per-invocation arena.
const std = @import("std");
const Io = std.Io;
const Allocator = std.mem.Allocator;
const core = @import("thread.zig");
const memory = @import("memory.zig");
const search = @import("search.zig");
const File = @import("workspace.zig").File;
const FileVersion = @import("ids.zig").FileVersion;
const mem = std.mem;
const max_bytes = @import("image.zig").Image.max_source_bytes;

fn check(path: []const u8) !void {
    if (path.len == 0 or path.len > 4096 or mem.findScalar(u8, path, 0) != null or
        !std.unicode.utf8ValidateSlice(path)) return error.InvalidPath;
}

fn version(bytes: []const u8) FileVersion {
    return FileVersion.fromContent(bytes);
}

pub const Workspace = struct {
    root: Io.Dir,
    io: Io,
    arena: Allocator,

    // The root is a working directory for relative paths. The host decides
    // which operations to dispatch before passing them to this adapter.
    fn open(self: Workspace, path: []const u8, iterate: bool) !Io.Dir {
        try check(path);
        return self.root.openDir(self.io, path, .{ .iterate = iterate });
    }

    fn snapshot(self: Workspace, file: Io.File) !File {
        const before = try file.stat(self.io);
        if (before.kind != .file) return error.NotRegularFile;
        if (before.size > max_bytes) return error.FileTooLarge;
        const bytes = try self.arena.alloc(u8, @intCast(before.size));
        if (try file.readPositionalAll(self.io, bytes, 0) != bytes.len) return error.FileChanged;
        const after = try file.stat(self.io);
        if (before.size != after.size or before.mtime.nanoseconds != after.mtime.nanoseconds) return error.FileChanged;
        return .{ .text = bytes, .version = version(bytes) };
    }

    fn openFile(self: Workspace, path: []const u8) !Io.File {
        try check(path);
        if (path[path.len - 1] == '/') return error.InvalidPath;
        const dir = try self.open(std.fs.path.dirnamePosix(path) orelse ".", false);
        defer dir.close(self.io);
        const leaf = std.fs.path.basenamePosix(path);
        if ((try dir.statFile(self.io, leaf, .{ .follow_symlinks = true })).kind != .file) return error.NotRegularFile;
        return dir.openFile(self.io, leaf, .{ .follow_symlinks = true, .allow_directory = false, .lock = .shared, .lock_nonblocking = true });
    }

    pub fn read(self: Workspace, path: []const u8) !File {
        const file = try self.openFile(path);
        defer file.close(self.io);
        return self.snapshot(file);
    }

    fn largeFile(self: Workspace, file: Io.File, action: core.Action) !core.Result {
        const before = try file.stat(self.io);
        if (before.size > @import("shell_output.zig").default_file_limit) return error.FileTooLarge;
        const buffer = try self.arena.alloc(u8, 1024 * 1024 + 1);
        var reader = file.reader(self.io, buffer);
        const r = &reader.interface;
        const result: core.Result = switch (action) {
            .grep => |args| .{ .outcome = .ok, .text = try search.streamFile(self.arena, r, args) },
            .read => |args| blk: {
                if (args.offset == 0 or args.limit == 0 or args.limit > 2000) return error.InvalidRange;
                for (1..args.offset) |_| _ = r.discardDelimiterInclusive('\n') catch |err| switch (err) {
                    error.EndOfStream => return error.InvalidRange,
                    else => return err,
                };
                var text: std.ArrayList(u8) = .empty;
                var lines: usize = 0;
                while (lines < args.limit) : (lines += 1) {
                    const line = r.peekDelimiterInclusive('\n') catch |err| switch (err) {
                        error.EndOfStream => r.buffered(),
                        error.StreamTooLong => return error.LineTooLong,
                        else => return err,
                    };
                    if (line.len == 0 or text.items.len + line.len > 65536) break;
                    try text.appendSlice(self.arena, line);
                    r.toss(line.len);
                }
                const more = reader.logicalPos() < before.size;
                if (lines == 0) return if (more) error.LineTooLong else error.InvalidRange;
                if (!std.unicode.utf8ValidateSlice(text.items) or mem.findScalar(u8, text.items, 0) != null) return error.UnsupportedBinary;
                break :blk .{ .outcome = .ok, .text = text.items, .next_offset = if (more) args.offset + lines else null };
            },
            else => unreachable,
        };
        const after = try file.stat(self.io);
        if (before.size != after.size or before.mtime.nanoseconds != after.mtime.nanoseconds) return error.FileChanged;
        return result;
    }

    fn walk(self: Workspace, dir: Io.Dir, prefix: []const u8, hidden: bool, index: *memory.Workspace, remaining: *usize, depth: usize) !void {
        if (depth > 48) return error.SearchBudgetExceeded;
        var iter = dir.iterate();
        while (try iter.next(self.io)) |entry| {
            if (remaining.* == 0) return error.SearchBudgetExceeded;
            remaining.* -= 1;
            if (!hidden and entry.name[0] == '.') continue;
            if (entry.kind != .directory and entry.kind != .file) continue;
            if (prefix.len + entry.name.len + 1 > 4096) return error.InvalidPath;
            const path = try mem.concat(self.arena, u8, &.{ prefix, if (prefix.len == 0) "" else "/", entry.name });
            if (entry.kind == .directory) {
                const child = try dir.openDir(self.io, entry.name, .{ .follow_symlinks = false, .iterate = true });
                defer child.close(self.io);
                try self.walk(child, path, hidden, index, remaining, depth + 1);
            } else try index.put(self.arena, path, "");
        }
    }

    fn editBytes(self: Workspace, edit: core.Edit, current: File) ![]const u8 {
        var staging: memory.Workspace = .{};
        try staging.files.put(self.arena, edit.path, current);
        try staging.edit(self.arena, edit.path, edit.version, edit.old, edit.new);
        return (try staging.read(edit.path)).text;
    }

    fn digest(bytes: []const u8) [32]u8 {
        var hash: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(bytes, &hash, .{});
        return hash;
    }

    pub fn expected(self: Workspace, action: core.Action) ![32]u8 {
        return switch (action) {
            .write => |w| digest(w.content),
            .edit => |e| digest(try self.editBytes(e, try self.read(e.path))),
            else => error.UnsupportedTool,
        };
    }

    /// Observe the target without inferring who wrote it or issuing a retry.
    pub fn reconcile(self: Workspace, action: core.Action, wanted: [32]u8) !core.Result {
        const path = switch (action) {
            .write => |w| w.path,
            .edit => |e| e.path,
            else => return error.UnsupportedTool,
        };
        const observed = try self.read(path);
        if (!mem.eql(u8, &digest(observed.text), &wanted)) return error.ReconciliationRequired;
        return .{ .outcome = .ok, .version = observed.version, .text = "The target contains the expected content. Writer unknown." };
    }

    // Readers and writers coordinate on the same open file description.
    // A failed write or sync requires reconciliation, never automatic retry.
    fn mutate(self: Workspace, action: core.Action) !core.Result {
        const path = if (action == .edit) action.edit.path else action.write.path;
        try check(path);
        if (path[path.len - 1] == '/') return error.InvalidPath;
        const dir = try self.open(std.fs.path.dirnamePosix(path) orelse ".", false);
        defer dir.close(self.io);
        const leaf = std.fs.path.basenamePosix(path);
        const create = action == .write and action.write.condition == .missing;
        const unconditional = action == .write and action.write.condition == .any;
        if (action == .write and action.write.content.len > max_bytes) return error.FileTooLarge;
        const file = if (create)
            dir.createFile(self.io, leaf, .{ .exclusive = true, .lock = .exclusive, .lock_nonblocking = true }) catch |err| switch (err) {
                error.PathAlreadyExists => return error.VersionConflict,
                else => return err,
            }
        else if (unconditional)
            dir.createFile(self.io, leaf, .{ .truncate = false, .read = true, .lock = .exclusive, .lock_nonblocking = true }) catch |err| return err
        else blk: {
            const stat = try dir.statFile(self.io, leaf, .{ .follow_symlinks = true });
            if (stat.kind != .file) return error.UnsafeTarget;
            break :blk try dir.openFile(self.io, leaf, .{ .mode = .read_write, .follow_symlinks = true, .lock = .exclusive, .lock_nonblocking = true, .allow_directory = false });
        };
        defer file.close(self.io);
        const bytes = if (create or unconditional) action.write.content else blk: {
            const current = try self.snapshot(file);
            const baseline = if (action == .write) (action.write.version orelse return error.InvalidVersion) else action.edit.version;
            if (!current.version.eql(baseline)) return error.VersionConflict;
            const opened = try file.stat(self.io);
            const named = try dir.statFile(self.io, leaf, .{ .follow_symlinks = true });
            if (named.inode != opened.inode or named.kind != .file) return error.VersionConflict;
            if (action == .write) break :blk action.write.content;
            break :blk try self.editBytes(action.edit, current);
        };
        if (bytes.len > max_bytes) return error.FileTooLarge;
        file.writePositionalAll(self.io, bytes, 0) catch return error.OutcomeUnknown;
        file.setLength(self.io, bytes.len) catch return error.OutcomeUnknown;
        file.sync(self.io) catch return error.OutcomeUnknown;
        return .{ .outcome = .ok, .version = version(bytes) };
    }

    fn apply(self: Workspace, action: core.Action) !core.Result {
        var index: memory.Workspace = .{};
        switch (action) {
            .read => |args| {
                const handle = try self.openFile(args.path);
                defer handle.close(self.io);
                if ((try handle.stat(self.io)).size > max_bytes) return self.largeFile(handle, action);
                const file = try self.snapshot(handle);
                try index.files.put(self.arena, args.path, file);
                return memory.execute(self.arena, &index, action);
            },
            inline .grep, .glob => |args, tag| {
                const root = mem.trimEnd(u8, args.path, "/");
                var budget: usize = 32768;
                if (self.open(root, true)) |dir| {
                    defer dir.close(self.io);
                    try self.walk(dir, if (mem.eql(u8, root, ".")) "" else root, args.hidden, &index, &budget, 0);
                } else |err| switch (err) {
                    error.NotDir => {
                        const handle = try self.openFile(root);
                        defer handle.close(self.io);
                        if (tag == .grep and (try handle.stat(self.io)).size > 8 * 1024 * 1024) return self.largeFile(handle, action);
                        try index.put(self.arena, root, "");
                    },
                    else => return err,
                }
                const page = try search.queryWithReader(self.arena, &index, @unionInit(search.Query, @tagName(tag), args), self);
                return .{ .outcome = .ok, .text = page };
            },
            .write, .edit => return self.mutate(action),
            else => return error.UnsupportedTool,
        }
    }

    pub fn execute(self: Workspace, action: core.Action) !core.Result {
        return self.apply(action) catch |err| switch (err) {
            error.OutOfMemory, error.OutcomeUnknown => return err,
            else => .{ .outcome = .failed, .text = @errorName(err) },
        };
    }
};

test "directory reads and search share versions and honor hidden file selection" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var dir = t.tmpDir(.{});
    defer dir.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const ws: Workspace = .{ .root = dir.dir, .io = t.io, .arena = arena.allocator() };
    try dir.dir.writeFile(t.io, .{ .sub_path = "demo.txt", .data = "one\ntwo\n" });
    try dir.dir.writeFile(t.io, .{ .sub_path = ".env", .data = "two" });
    const result = try ws.execute(.{ .read = .{ .path = "demo.txt", .offset = 2 } });
    try t.expectEqualStrings("two\n", result.text);
    try t.expect(version("one\ntwo\n").eql(result.version.?));
    const hits = try ws.execute(.{ .grep = .{ .pattern = "two", .hidden = true } });
    try t.expect(mem.indexOf(u8, hits.text, "demo.txt") != null);
    try t.expect(mem.indexOf(u8, hits.text, ".env") != null);
    const visible = try ws.execute(.{ .grep = .{ .pattern = "two" } });
    try t.expect(mem.indexOf(u8, visible.text, ".env") == null);
    for ([_][]const u8{ "", "bad\x00name", "demo.txt/" }) |bad| try t.expectError(error.InvalidPath, ws.read(bad));
}

test "conditional mutations reject stale content" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var dir = t.tmpDir(.{});
    defer dir.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const ws: Workspace = .{ .root = dir.dir, .io = t.io, .arena = arena.allocator() };
    const create: core.Action = .{ .write = .{ .path = "note", .condition = .missing, .content = "before" } };
    const initial = try ws.mutate(create);
    try t.expectError(error.VersionConflict, ws.mutate(create));
    const edit: core.Action = .{ .edit = .{ .path = "note", .version = initial.version.?, .old = "before", .new = "now" } };
    const changed = try ws.mutate(edit);
    try t.expect(changed.version.?.eql((try ws.read("note")).version));
    try t.expectError(error.VersionConflict, ws.mutate(edit));
    try t.expectEqualStrings("now", (try ws.read("note")).text);
    const overwrite = try ws.mutate(.{ .write = .{ .path = "note", .condition = .any, .content = "replaced" } });
    try t.expect(overwrite.version.?.eql((try ws.read("note")).version));
    try t.expectEqualStrings("replaced", (try ws.read("note")).text);
}

test "native paths use process access for absolute, parent and symlink targets" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    try tmp.dir.createDirPath(t.io, "project");
    try tmp.dir.createDirPath(t.io, ".octoii/skills/test");
    const project = try tmp.dir.openDir(t.io, "project", .{});
    defer project.close(t.io);
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const ws: Workspace = .{ .root = project, .io = t.io, .arena = a };
    const dir = try tmp.dir.realPathFileAlloc(t.io, ".octoii/skills/test", a);
    const absolute = try std.fs.path.join(a, &.{ dir, "SKILL.md" });
    const created = try ws.mutate(.{ .write = .{ .path = absolute, .condition = .missing, .content = "initial" } });
    const relative = "../.octoii/skills/test/SKILL.md";
    try t.expectEqualStrings("initial", (try ws.read(relative)).text);
    try project.symLink(t.io, relative, "link", .{});
    const edited = try ws.mutate(.{ .edit = .{ .path = "link", .version = created.version.?, .old = "initial", .new = "edited" } });
    try t.expect(edited.version.?.eql((try ws.read(absolute)).version));
    try t.expectEqualStrings("edited", (try ws.read("link")).text);
    const hits = try ws.execute(.{ .grep = .{ .path = dir, .pattern = "edited" } });
    try t.expect(mem.indexOf(u8, hits.text, absolute) != null);
    const glob = try ws.execute(.{ .glob = .{ .path = "../.octoii/skills/test", .pattern = "*.md" } });
    try t.expect(mem.indexOf(u8, glob.text, relative) != null);
}

test "large explicit log paths support bounded reads and grep beyond directory budgets" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var dir = t.tmpDir(.{});
    defer dir.cleanup();
    var scratch = std.heap.ArenaAllocator.init(t.allocator);
    defer scratch.deinit();
    const ws: Workspace = .{ .root = dir.dir, .io = t.io, .arena = scratch.allocator() };
    const file = try dir.dir.createFile(t.io, "shell.out", .{});
    defer file.close(t.io);
    try file.writeStreamingAll(t.io, "needle one\nneedle two\n");
    const block = try t.allocator.alloc(u8, 65536);
    defer t.allocator.free(block);
    @memset(block, 'a');
    block[block.len - 1] = '\n';
    for (0..321) |_| try file.writeStreamingAll(t.io, block);
    try file.writeStreamingAll(t.io, "tail");
    const matches = try ws.execute(.{ .grep = .{ .path = "shell.out", .pattern = "needle", .limit = 1 } });
    try t.expect(std.mem.indexOf(u8, matches.text, "needle one") != null);
    try t.expect(std.mem.indexOf(u8, matches.text, "\"nextOffset\":1") != null);
    const penultimate = try ws.execute(.{ .read = .{ .path = "shell.out", .offset = 323 } });
    try t.expectEqual(65536, penultimate.text.len);
    try t.expectEqual(324, penultimate.next_offset.?);
    const last = try ws.execute(.{ .read = .{ .path = "shell.out", .offset = 324 } });
    try t.expectEqualStrings("tail", last.text);
    try t.expect(last.next_offset == null);
}
