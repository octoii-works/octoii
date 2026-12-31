//! Use real temporary files. Interrupt one operation in the publication sequence
//! without filling the machine's disk or changing the process-wide I/O table.
const std = @import("std");
const t = std.testing;
const Io = std.Io;
const core = @import("octoii_core");
const Disk = @import("../store.zig").DiskStore;
const fixtures = @import("storage_native.zig");
const storage = core.storage;

const Failure = enum { history_write, history_sync, history_dir, state_write, state_sync, rename, state_dir };

const FaultIo = struct {
    threaded: Io.Threaded,
    vtable: Io.VTable = undefined,
    failure: Failure,
    writes: usize = 0,
    syncs: usize = 0,
    hit: bool = false,

    fn interface(self: *FaultIo) Io {
        const base = self.threaded.io();
        self.vtable = base.vtable.*;
        self.vtable.fileWritePositional = write;
        self.vtable.fileSync = sync;
        self.vtable.dirRename = rename;
        return .{ .userdata = base.userdata, .vtable = &self.vtable };
    }

    fn owner(ctx: ?*anyopaque) *FaultIo {
        const threaded: *Io.Threaded = @ptrCast(@alignCast(ctx.?));
        return @fieldParentPtr("threaded", threaded);
    }

    fn write(ctx: ?*anyopaque, file: Io.File, header: []const u8, buffers: []const []const u8, splat: usize, offset: u64) Io.File.WritePositionalError!usize {
        const self = owner(ctx);
        self.writes += 1;
        if ((self.failure == .history_write and self.writes == 1) or (self.failure == .state_write and self.writes == 2)) {
            const bytes = buffers[0];
            try file.writePositionalAll(self.threaded.io(), bytes[0 .. bytes.len / 2], offset);
            self.hit = true;
            return error.NoSpaceLeft;
        }
        return self.threaded.io().vtable.fileWritePositional(ctx, file, header, buffers, splat, offset);
    }

    fn sync(ctx: ?*anyopaque, file: Io.File) Io.File.SyncError!void {
        const self = owner(ctx);
        const order = [_]Failure{ .history_sync, .history_dir, .state_sync, .state_dir };
        const index = self.syncs;
        self.syncs += 1;
        if (index < order.len and order[index] == self.failure) {
            self.hit = true;
            return error.NoSpaceLeft;
        }
        return file.sync(self.threaded.io());
    }

    fn rename(ctx: ?*anyopaque, from: Io.Dir, src: []const u8, to: Io.Dir, dst: []const u8) Io.Dir.RenameError!void {
        const self = owner(ctx);
        if (self.failure == .rename and std.mem.eql(u8, dst, "state.json")) {
            self.hit = true;
            return error.NoSpaceLeft;
        }
        return from.rename(src, to, dst, self.threaded.io());
    }
};

test "short appends, sync failures and rename failures restore only a complete published generation" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    for (std.enums.values(Failure)) |point| {
        var tmp = t.tmpDir(.{});
        defer tmp.cleanup();
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        var saved: storage.Snapshot = undefined;
        const published = point == .state_dir;
        {
            var fault = FaultIo{ .threaded = Io.Threaded.init(t.allocator, .{}), .failure = point };
            defer fault.threaded.deinit();
            var disk = try Disk.open(t.io, tmp.dir, fixtures.id);
            defer disk.deinit();
            var th = try fixtures.init();
            defer th.deinit();
            const req = (try fixtures.ack(&disk, &th, (try fixtures.prompt(&th, "original", "keep"))[0].effect.commit))[4].effect.model;
            const candidate = try fixtures.answer(&th, req.ticket, "finish");
            const previous = (try disk.load(a, .{ .id = fixtures.id, .ticket = candidate.ticket })).result.snapshot;
            saved = if (published) .{
                .state = try a.dupe(u8, candidate.state),
                .segments = try a.dupe([]const u8, &.{try std.mem.concat(a, u8, &.{ previous.segments[0], candidate.history })}),
            } else previous;
            disk.io = fault.interface();
            try t.expectError(if (published) error.OutcomeUnknown else error.NoSpaceLeft, disk.commit(a, candidate));
            try t.expect(fault.hit);
            try t.expectEqual(.waiting, th.status());
            try t.expectEqual(2, th.history().len);
        }
        var fresh = try Disk.open(t.io, tmp.dir, fixtures.id);
        defer fresh.deinit();
        var recovered = try fixtures.init();
        defer recovered.deinit();
        const snapshot = (try fresh.load(a, .{ .id = fixtures.id, .ticket = .{ .id = @fromBackingInt(9) } })).result.snapshot;
        try t.expectEqualStrings(saved.state, snapshot.state);
        try t.expectEqualStrings(saved.segments[0], snapshot.segments[0]);
        const restart = try fixtures.restore(&fresh, &recovered);
        if (published) {
            try t.expectEqual(0, restart.len);
        } else {
            const resumed = try fixtures.ack(&fresh, &recovered, restart[0].effect.commit);
            const req = resumed[resumed.len - 1].effect.model;
            try t.expectEqualStrings("keep", req.items[0].user.content[0].text.text);
            _ = try fixtures.ack(&fresh, &recovered, try fixtures.answer(&recovered, req.ticket, "finish"));
        }
        const bytes = try fresh.history.readFileAlloc(t.io, "000001.jsonl", a, .limited(32768));
        try t.expectEqual(recovered.store.position.offset, bytes.len);
        try t.expectEqual(1, std.mem.count(u8, bytes, "finish"));
        try t.expectEqual(1, std.mem.count(u8, bytes, "turn_end"));
    }
}

fn expectPreserved(disk: *Disk, a: std.mem.Allocator, state: []const u8, history: []const u8, expected: anyerror) !void {
    try disk.dir.writeFile(t.io, .{ .sub_path = "state.json", .data = state });
    try disk.history.writeFile(t.io, .{ .sub_path = "000001.jsonl", .data = history });
    var th = try fixtures.init();
    defer th.deinit();
    try t.expectError(expected, fixtures.restore(disk, &th));
    try t.expectEqual(0, th.history().len);
    try t.expectEqualStrings(state, try disk.dir.readFileAlloc(t.io, "state.json", a, .limited(16384)));
    try t.expectEqualStrings(history, try disk.history.readFileAlloc(t.io, "000001.jsonl", a, .limited(16384)));
}

test "every UTF-8 split is ignored beyond the cut and rejected within a committed line" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    for ([_][]const u8{ "é", "界", "🌊" }) |scalar| {
        for (1..scalar.len) |cut| {
            var tmp = t.tmpDir(.{});
            defer tmp.cleanup();
            var disk = try Disk.open(t.io, tmp.dir, fixtures.id);
            defer disk.deinit();
            var th = try fixtures.init();
            defer th.deinit();
            const c = (try fixtures.prompt(&th, null, scalar))[0].effect.commit;
            const index = std.mem.find(u8, c.history, scalar).?;
            const bad = try a.dupe(u8, c.history);
            @memset(bad[index + cut ..][0 .. scalar.len - cut], ' ');
            try expectPreserved(&disk, a, c.state, bad, error.SyntaxError);
            try expectPreserved(&disk, a, c.state, c.history[0 .. index + cut], error.Corrupt);
            // The same incomplete sequence is harmless after the published offset.
            const abandoned = try std.mem.concat(a, u8, &.{ c.history, c.history[0 .. index + cut] });
            try disk.history.writeFile(t.io, .{ .sub_path = "000001.jsonl", .data = abandoned });
            var restored = try fixtures.init();
            defer restored.deinit();
            const pending = try fixtures.restore(&disk, &restored);
            const next = try fixtures.ack(&disk, &restored, pending[0].effect.commit);
            const req = next[next.len - 1].effect.model;
            try t.expectEqualStrings(scalar, req.items[0].user.content[0].text.text);
            const raw = try disk.history.readFileAlloc(t.io, "000001.jsonl", a, .limited(16384));
            try t.expectEqual(restored.store.position.offset, raw.len);
            try t.expect(std.mem.startsWith(u8, raw, c.history));
            try t.expect(std.unicode.utf8ValidateSlice(raw));
        }
    }
}

test "invalid committed lines, unknown versions and oversized offsets preserve the original files" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var disk = try Disk.open(t.io, tmp.dir, fixtures.id);
    defer disk.deinit();
    var th = try fixtures.init();
    defer th.deinit();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const c = (try fixtures.prompt(&th, null, "preserve"))[0].effect.commit;
    const malformed = try a.dupe(u8, c.history);
    malformed[0] = '!';
    try expectPreserved(&disk, a, c.state, malformed, error.SyntaxError);
    const version = try a.dupe(u8, c.state);
    version[11] = '9';
    try expectPreserved(&disk, a, version, c.history, error.UnsupportedVersion);
    var invalid = try storage.codec.decodeState(a, c.state);
    invalid.position.offset = storage.codec.max_segment + 1;
    try expectPreserved(&disk, a, try storage.codec.stateBytes(a, invalid), c.history, error.Corrupt);
}
