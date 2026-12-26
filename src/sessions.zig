//! Native Thread selection. Never fall back from an explicit ID to a different Thread.
const std = @import("std");
const core = @import("octoii");
const Io = std.Io;
const Dir = Io.Dir;
const Allocator = std.mem.Allocator;
const Journal = core.journal.Journal;

fn child(dir: Dir, io: Io, name: []const u8, iterate: bool) !Dir {
    dir.createDir(io, name, .fromMode(0o700)) catch |err| switch (err) {
        error.PathAlreadyExists => {},
        else => return err,
    };
    return dir.openDir(io, name, .{ .follow_symlinks = false, .iterate = iterate });
}

pub fn directory(io: Io, arena: Allocator, home: []const u8) !Dir {
    const user = try Dir.openDirAbsolute(io, home, .{});
    defer user.close(io);
    const config = try child(user, io, ".octoii", false);
    defer config.close(io);
    const threads = try child(config, io, "threads", false);
    defer threads.close(io);
    const path = try Dir.cwd().realPathFileAlloc(io, ".", arena);
    const hash = try core.blobs.digest(path);
    return child(threads, io, &std.fmt.bytesToHex(hash, .lower), true);
}

pub fn parseId(name: []const u8) !u64 {
    if (name.len != 18 or !std.mem.startsWith(u8, name, "th")) return error.InvalidThreadId;
    for (name[2..]) |c| if (!(std.ascii.isDigit(c) or (c >= 'a' and c <= 'f'))) return error.InvalidThreadId;
    return std.fmt.parseInt(u64, name[2..], 16);
}

pub const Entry = struct {
    name: []const u8,
    time: i96,
    fn newer(_: void, a: Entry, b: Entry) bool {
        if (a.time == b.time) return std.mem.order(u8, a.name, b.name) == .lt;
        return a.time > b.time;
    }
};

pub fn list(arena: Allocator, io: Io, dir: Dir) ![]Entry {
    var it = dir.iterate();
    var entries: std.ArrayList(Entry) = .empty;
    while (try it.next(io)) |item| {
        if (item.kind != .directory) continue;
        const id = parseId(item.name) catch continue;
        const sub = try dir.openDir(io, item.name, .{ .follow_symlinks = false });
        defer sub.close(io);
        const stat = sub.statFile(io, "state.cbor", .{ .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound => continue,
            else => return err,
        };
        if (stat.kind != .file) return error.Corrupt;
        // A fork may consist of a summary with no retained raw messages.
        const history = try sub.openDir(io, "history", .{ .iterate = true, .follow_symlinks = false });
        defer history.close(io);
        var segments = history.iterate();
        if (try segments.next(io) == null and !try Journal.hasSummary(arena, io, sub, @fromBackingInt(id))) continue;
        if (entries.items.len >= 65536) return error.TooManyThreads;
        try entries.append(arena, .{ .name = try arena.dupe(u8, item.name), .time = stat.mtime.nanoseconds });
    }
    std.mem.sort(Entry, entries.items, {}, Entry.newer);
    return entries.items;
}

pub const Session = struct {
    journal: Journal,
    thread: core.Thread,
    name: []const u8,

    pub fn open(gpa: Allocator, arena: Allocator, io: Io, parent: Dir, selected: ?[]const u8, options: core.thread.Options) !Session {
        var id: u64 = undefined;
        const name = if (selected) |name| blk: {
            id = try parseId(name);
            break :blk name;
        } else blk: {
            io.random(std.mem.asBytes(&id));
            const name = try std.fmt.allocPrint(arena, "th{x:0>16}", .{id});
            try parent.createDir(io, name, .fromMode(0o700));
            break :blk name;
        };
        const dir = try parent.openDir(io, name, .{ .follow_symlinks = false });
        defer dir.close(io);
        if (selected != null) {
            const stat = try dir.statFile(io, "state.cbor", .{ .follow_symlinks = false });
            if (stat.kind != .file) return error.Corrupt;
        }
        var journal = try Journal.open(gpa, io, dir, @fromBackingInt(id));
        errdefer journal.deinit(gpa);
        const thread = if (selected != null) try journal.restoreWindow(gpa, options) else core.Thread.initWithOptions(gpa, @fromBackingInt(id), options);
        return .{ .name = name, .journal = journal, .thread = thread };
    }

    pub fn fork(self: *Session, arena: Allocator, io: Io, parent: Dir, options: core.thread.Options) !Session {
        const gpa = self.thread.gpa;
        try self.journal.checkIdle(&self.thread);
        var id: u64 = undefined;
        io.random(std.mem.asBytes(&id));
        const name = try std.fmt.allocPrint(arena, "th{x:0>16}", .{id});
        const staging = try std.mem.concat(arena, u8, &.{ ".fork-", name });
        try parent.createDir(io, staging, .fromMode(0o700));
        errdefer parent.deleteTree(io, staging) catch {};
        const dir = try parent.openDir(io, staging, .{ .follow_symlinks = false });
        defer dir.close(io);
        var journal = try Journal.open(gpa, io, dir, @fromBackingInt(id));
        errdefer journal.deinit(gpa);
        const base = try parent.realPathFileAlloc(io, ".", arena);
        const target = try std.fs.path.join(arena, &.{ base, name });
        var thread = try self.journal.forkNamed(&self.thread, &journal, options, target);
        errdefer thread.deinit();
        try parent.renamePreserve(staging, parent, name, io);
        const parent_file: Io.File = .{ .handle = parent.handle, .flags = .{ .nonblocking = false } };
        try parent_file.sync(io);
        return .{ .journal = journal, .thread = thread, .name = name };
    }

    pub fn maintainOutputs(self: *Session, now_ms: u64) !void {
        if (self.thread.phase != .idle or self.journal.outputs.items.len == 0) return;
        self.journal.expireOutputs(&self.thread, now_ms, .none) catch |err| switch (err) {
            error.OutcomeUnknown => _ = try self.journal.publish(&self.thread, .none),
            else => return err,
        };
        _ = try self.journal.collectOutputs();
    }

    pub fn deinit(self: *Session) void {
        const gpa = self.thread.gpa;
        self.thread.deinit();
        self.journal.deinit(gpa);
    }

    pub fn step(self: *Session, event: core.thread.Event) ![]const core.thread.Effect {
        return self.journal.step(&self.thread, event, .none) catch |err| switch (err) {
            error.OutcomeUnknown => self.journal.publish(&self.thread, .none),
            else => return err,
        };
    }
};

test "summary-only forks remain selectable but new empty sessions do not" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const t = std.testing;
    var root = t.tmpDir(.{ .iterate = true });
    defer root.cleanup();
    var scratch = std.heap.ArenaAllocator.init(t.allocator);
    defer scratch.deinit();
    const a = scratch.allocator();
    var empty = try Session.open(t.allocator, a, t.io, root.dir, null, .{});
    defer empty.deinit();
    var source = try Session.open(t.allocator, a, t.io, root.dir, null, .{});
    defer source.deinit();
    const ticket = (try source.step(.{ .now_ms = 1, .data = .{ .input = .{ .id = @fromBackingInt(1), .text = "source" } } }))[1].request_model.ticket;
    _ = try source.step(.{ .now_ms = 2, .data = .{ .response = .{ .ticket = ticket, .value = .{ .text = "answer" } } } });
    source.thread.context_state = .{ .through_seq = 2, .summary = "retained" };
    try source.journal.saveIdle(&source.thread);
    var branch = try source.fork(a, t.io, root.dir, .{});
    const name = branch.name;
    branch.deinit();
    const entries = try list(a, t.io, root.dir);
    try t.expectEqual(2, entries.len);
    try t.expectEqualStrings(name, entries[0].name);
    try t.expect(entries[0].time > entries[1].time);
    for (entries) |entry| try t.expect(!std.mem.eql(u8, entry.name, empty.name));
    var reopened = try Session.open(t.allocator, a, t.io, root.dir, name, .{});
    defer reopened.deinit();
    try t.expectEqual(0, reopened.thread.history.items.len);
    try t.expectEqualStrings("retained", reopened.thread.context_state.summary);
    _ = try reopened.step(.{ .now_ms = 3, .data = .{ .input = .{ .id = @fromBackingInt(1), .text = "new task" } } });
    try t.expectEqual(3, reopened.thread.history_ids.id(1));
}
