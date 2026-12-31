//! First publication happens by renaming a private sibling directory. Only
//! directories carrying our exact creation marker are eligible for cleanup.
const std = @import("std");
const Io = std.Io;
const Dir = Io.Dir;
const ThreadId = @import("octoii_core").ThreadId;
const syncDir = @import("attachments.zig").syncDir;
const Text = []const u8;
const eq = std.mem.eql;
const prefix = ".pending-";
const magic = "octoii-creation-v1\n";

pub fn name(id: ThreadId) [prefix.len + 32]u8 {
    return prefix.* ++ id.hex();
}

fn marker(id: ThreadId) [magic.len + 32]u8 {
    return magic.* ++ id.hex();
}

pub fn mark(io: Io, lock: Io.File, id: ThreadId) !void {
    try lock.writePositionalAll(io, &marker(id), 0);
    try lock.sync(io);
}

fn sameDir(io: Io, parent: Dir, leaf: Text, dir: Dir) !void {
    const named = try parent.statFile(io, leaf, .{ .follow_symlinks = false });
    if (named.kind != .directory or named.inode != (try dir.stat(io)).inode) return error.StaleWriter;
}

pub const Pending = struct {
    parent: Dir,
    renamed: bool = false,

    pub fn publish(self: *Pending, io: Io, dir: Dir, id: ThreadId) !void {
        if (!self.renamed) {
            try sameDir(io, self.parent, &name(id), dir);
            try self.parent.renamePreserve(&name(id), self.parent, &id.hex(), io);
            self.renamed = true;
        }
        try sameDir(io, self.parent, &id.hex(), dir);
        try syncDir(self.parent, io);
    }
};

fn isHex(bytes: Text, len: usize) bool {
    if (bytes.len != len) return false;
    for (bytes) |ch| if (!std.ascii.isHex(ch) or std.ascii.isUpper(ch)) return false;
    return true;
}

const Folder = enum { root, history, images, outputs };

pub fn outputName(leaf: Text) bool {
    return isHex(leaf, 64) or (leaf.len == 42 and eq(u8, leaf[0..6], "shell-") and eq(u8, leaf[38..], ".out") and isHex(leaf[6..38], 32));
}

fn allowed(folder: Folder, leaf: Text) bool {
    if (folder == .history) {
        if (leaf.len != 12 or !eq(u8, leaf[6..], ".jsonl")) return false;
        for (leaf[0..6]) |ch| if (!std.ascii.isDigit(ch)) return false;
        return true;
    }
    if (isHex(leaf, 64)) return true;
    if (folder == .root) {
        for ([_]Text{ "workspace", "state.json", "state.tmp", "blob.tmp" }) |key| if (eq(u8, leaf, key)) return true;
        return false;
    }
    if (folder == .outputs and outputName(leaf)) return true;
    return leaf.len == 36 and eq(u8, leaf[32..], ".tmp") and isHex(leaf[0..32], 32);
}

pub fn regular(io: Io, dir: Dir, leaf: Text, file: Io.File) !void {
    const held = try file.stat(io);
    const named = try dir.statFile(io, leaf, .{ .follow_symlinks = false });
    if (held.kind != .file or held.nlink != 1 or named.kind != .file or named.nlink != 1 or named.inode != held.inode) return error.UnsafeEntry;
}

// Preflight the entire layout, then recheck each entry with a lock before removal.
// No recursion below the three known subdirectories and no following links.
fn walk(io: Io, dir: Dir, folder: Folder, remove: bool) anyerror!void {
    var it = dir.iterate();
    while (try it.next(io)) |entry| {
        const leaf = entry.name;
        if (folder == .root and eq(u8, leaf, "writer.lock")) continue;
        if (folder == .root and entry.kind == .directory) {
            const kind = std.meta.stringToEnum(Folder, leaf) orelse return error.UnsafeEntry;
            if (kind == .root) return error.UnsafeEntry;
            const sub = try dir.openDir(io, leaf, .{ .iterate = true, .follow_symlinks = false });
            defer sub.close(io);
            try walk(io, sub, kind, remove);
            if (remove) {
                try sameDir(io, dir, leaf, sub);
                try dir.deleteDir(io, leaf);
            }
        } else {
            if (entry.kind != .file or !allowed(folder, leaf)) return error.UnsafeEntry;
            const file = try dir.openFile(io, leaf, .{ .follow_symlinks = false, .lock = .exclusive, .lock_nonblocking = true });
            defer file.close(io);
            try regular(io, dir, leaf, file);
            if (remove) try dir.deleteFile(io, leaf);
        }
    }
}

pub fn discard(io: Io, parent: Dir, dir: Dir, lock: Io.File, id: ThreadId) !void {
    try sameDir(io, parent, &name(id), dir);
    try regular(io, dir, "writer.lock", lock);
    var buf: [magic.len + 33]u8 = undefined;
    const n = try lock.readPositionalAll(io, &buf, 0);
    if (!eq(u8, buf[0..n], &marker(id))) return error.UnsafeEntry;
    try walk(io, dir, .root, false);
    try sameDir(io, parent, &name(id), dir);
    try walk(io, dir, .root, true);
    try sameDir(io, parent, &name(id), dir);
    try regular(io, dir, "writer.lock", lock);
    try dir.deleteFile(io, "writer.lock");
    try parent.deleteDir(io, &name(id));
    try syncDir(parent, io);
}

fn reclaim(io: Io, parent: Dir, id: ThreadId, workspace: ?Text) !void {
    const dir = try parent.openDir(io, &name(id), .{ .iterate = true, .follow_symlinks = false });
    defer dir.close(io);
    const stat = try dir.statFile(io, "writer.lock", .{ .follow_symlinks = false });
    if (stat.kind != .file or stat.nlink != 1) return error.UnsafeEntry;
    const lock = try dir.openFile(io, "writer.lock", .{ .follow_symlinks = false, .lock = .exclusive, .lock_nonblocking = true });
    defer lock.close(io);
    if (workspace) |cwd| {
        const workspace_stat = try dir.statFile(io, "workspace", .{ .follow_symlinks = false });
        if (workspace_stat.kind != .file or workspace_stat.nlink != 1 or workspace_stat.size != cwd.len) return error.UnsafeEntry;
        const file = try dir.openFile(io, "workspace", .{ .follow_symlinks = false });
        defer file.close(io);
        var buf: [Dir.max_path_bytes]u8 = undefined;
        if (cwd.len > buf.len or !eq(u8, buf[0..try file.readPositionalAll(io, &buf, 0)], cwd)) return error.UnsafeEntry;
    }
    try discard(io, parent, dir, lock, id);
}

pub fn collect(io: Io, parent: Dir, workspace: ?Text) !usize {
    const scan = try parent.openDir(io, ".", .{ .iterate = true });
    defer scan.close(io);
    var it = scan.iterate();
    var count: usize = 0;
    while (try it.next(io)) |entry| {
        if (entry.kind != .directory or !std.mem.startsWith(u8, entry.name, prefix)) continue;
        const id = ThreadId.parse(entry.name[prefix.len..]) catch continue;
        reclaim(io, parent, id, workspace) catch |err| switch (err) {
            error.Canceled => return err,
            else => continue,
        };
        count += 1;
    }
    return count;
}
