//! Native Thread selection (RFC-0004 & RFC-0006).
//! Thread directories are named by 32-char lowercase hex u128 ThreadId.
const std = @import("std");
const core = @import("octoii");
const Io = std.Io;
const Dir = Io.Dir;
const Allocator = std.mem.Allocator;
const Journal = core.journal.Journal;
const ThreadId = core.thread.ThreadId;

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

pub fn parseId(name: []const u8) !ThreadId {
    return ThreadId.parseHex(name);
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
        _ = parseId(item.name) catch continue;
        const sub = try dir.openDir(io, item.name, .{ .follow_symlinks = false });
        defer sub.close(io);
        const jdir = sub.openDir(io, "journal", .{ .iterate = true, .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound => continue,
            else => return err,
        };
        defer jdir.close(io);
        var latest_time: i96 = 0;
        var has_segment = false;
        var segs = jdir.iterate();
        while (try segs.next(io)) |seg| {
            if (seg.kind != .file or !std.mem.endsWith(u8, seg.name, ".jsonl")) continue;
            const st = try jdir.statFile(io, seg.name, .{ .follow_symlinks = false });
            if (st.size == 0) continue;
            has_segment = true;
            if (st.mtime.nanoseconds > latest_time) latest_time = st.mtime.nanoseconds;
        }
        if (!has_segment) continue;
        if (entries.items.len >= 65536) return error.TooManyThreads;
        try entries.append(arena, .{ .name = try arena.dupe(u8, item.name), .time = latest_time });
    }
    std.mem.sort(Entry, entries.items, {}, Entry.newer);
    return entries.items;
}

pub const Session = struct {
    journal: Journal,
    thread: core.thread.Thread,
    name: []const u8,

    pub fn open(gpa: Allocator, arena: Allocator, io: Io, parent: Dir, selected: ?[]const u8, options: core.thread.Options) !Session {
        var id: ThreadId = undefined;
        const name = if (selected) |name| blk: {
            id = try parseId(name);
            break :blk name;
        } else blk: {
            var raw: u128 = 0;
            while (raw == 0) io.random(std.mem.asBytes(&raw));
            id = ThreadId.fromU128(raw);
            const hex = id.formatHex();
            const dup = try arena.dupe(u8, &hex);
            try parent.createDir(io, dup, .fromMode(0o700));
            break :blk dup;
        };
        const dir = try parent.openDir(io, name, .{ .follow_symlinks = false });
        defer dir.close(io);
        var journal = try Journal.open(gpa, io, dir, id);
        errdefer journal.deinit(gpa);
        var opts = options;
        opts.durable = true;
        const thread = if (selected != null)
            try journal.restoreWindow(gpa, opts)
        else
            try core.thread.Thread.initWithOptions(gpa, id, opts);
        return .{ .name = name, .journal = journal, .thread = thread };
    }

    pub fn fork(self: *Session, arena: Allocator, io: Io, parent: Dir, options: core.thread.Options) !Session {
        const gpa = self.thread.gpa;
        try self.journal.checkIdle(&self.thread);
        var raw: u128 = 0;
        while (raw == 0) io.random(std.mem.asBytes(&raw));
        const id = ThreadId.fromU128(raw);
        const hex = id.formatHex();
        const name = try arena.dupe(u8, &hex);
        const staging = try std.mem.concat(arena, u8, &.{ ".fork-", name });
        try parent.createDir(io, staging, .fromMode(0o700));
        errdefer parent.deleteTree(io, staging) catch {};
        const dir = try parent.openDir(io, staging, .{ .follow_symlinks = false });
        defer dir.close(io);
        var journal = try Journal.open(gpa, io, dir, id);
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
        _ = try self.journal.maintainOutputs(&self.thread, now_ms);
    }

    pub fn deinit(self: *Session) void {
        const gpa = self.thread.gpa;
        self.thread.deinit();
        self.journal.deinit(gpa);
    }

    pub fn step(self: *Session, delivery: core.thread.Delivery) ![]const core.thread.Effect {
        return self.journal.step(&self.thread, delivery, .none);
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
    const ticket = (try source.step(.{ .now_ms = 1, .data = .{ .command = .{ .prompt = .{ .id = core.thread.InputId.fromU64(1), .text = "source" } } } }))[1].model.ticket;
    _ = try source.step(.{ .now_ms = 2, .data = .{ .result = .{ .model_response = .{ .ticket = ticket, .value = .{ .text = "answer" } } } } });
    const summary = "{\"Rules\":[],\"Facts\":[{\"text\":\"retained\",\"sources\":[2]}],\"Decisions\":[],\"Progress\":[],\"Pending\":[]}";
    try source.journal.commitCompaction(&source.thread, 3, 2, &.{}, summary, .{}, 1);
    var branch = try source.fork(a, t.io, root.dir, .{});
    const name = branch.name;
    branch.deinit();
    const entries = try list(a, t.io, root.dir);
    try t.expectEqual(2, entries.len);
    try t.expectEqualStrings(name, entries[0].name);
    for (entries) |entry| try t.expect(!std.mem.eql(u8, entry.name, empty.name));
    var reopened = try Session.open(t.allocator, a, t.io, root.dir, name, .{});
    defer reopened.deinit();
    try t.expectEqual(0, reopened.thread.history.items.len);
    try t.expectEqualStrings(summary, reopened.thread.context_state.summary);
    _ = try reopened.step(.{ .now_ms = 4, .data = .{ .command = .{ .prompt = .{ .id = core.thread.InputId.fromU64(1), .text = "new task" } } } });
    try t.expectEqual(3, reopened.thread.history_ids.id(1));
}
