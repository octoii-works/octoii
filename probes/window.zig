//! Run "seed" and "restore" in separate processes so peak RSS excludes setup.
const std = @import("std");
const oct = @import("octoii_core");
const host = @import("octoii_host");
const Io = std.Io;
const Allocator = std.mem.Allocator;

fn publish(gpa: Allocator, th: *oct.Thread, disk: *host.DiskStore, out: []const oct.Output) ![]const oct.Output {
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    return th.step(.{ .committed = try disk.commit(arena.allocator(), out[0].effect.commit) });
}

pub fn main(init: std.process.Init) !void {
    const io = init.io;
    const gpa = init.gpa;
    const path = init.environ_map.get("OCTOII_WINDOW_DIR") orelse return error.MissingFixtureDirectory;
    const mode = init.environ_map.get("OCTOII_WINDOW_MODE") orelse "restore";
    var parent = try Io.Dir.openDirAbsolute(io, path, .{});
    defer parent.close(io);
    const id = oct.ThreadId.init(555, 777);
    const start = Io.Clock.Timestamp.now(io, .awake);
    var disk = try host.DiskStore.open(io, parent, id);
    defer disk.deinit();
    var th = try oct.Thread.init(gpa, .{ .id = id, .model = try oct.ModelRef.parse("probe/fixture"), .durable = true });
    defer th.deinit();
    if (std.mem.eql(u8, mode, "seed")) {
        const body = try gpa.alloc(u8, 256 * 1024);
        defer gpa.free(body);
        @memset(body, 'x');
        var total: usize = 0;
        for (1..321) |i| {
            const first = try th.step(.{ .prompt = .{ .timestamp = i, .content = &.{.{ .text = .{ .text = body } }} } });
            total += first[0].effect.commit.history.len;
            const req = (try publish(gpa, &th, &disk, first))[4].effect.model;
            const reply = try th.step(.{ .model_event = .{ .ticket = req.ticket, .timestamp = i, .data = .{ .finished = .{ .content = &.{.{ .text = .{ .text = "OK" } }} } } } });
            total += reply[0].effect.commit.history.len;
            _ = try publish(gpa, &th, &disk, reply);
            if (i % 16 == 0) {
                const summary = (try publish(gpa, &th, &disk, try th.step(.{ .compact = .{ .timestamp = i, .keep_recent_tokens = 1 } })))[2].effect.model;
                const done = try th.step(.{ .model_event = .{ .ticket = summary.ticket, .timestamp = i, .data = .{ .finished = .{ .content = &.{.{ .text = .{ .text = "Fixture summary" } }} } } } });
                total += done[0].effect.commit.history.len;
                _ = try publish(gpa, &th, &disk, done);
            }
        }
        std.debug.print("{d} history bytes in {d} segments\n", .{ total, th.store.position.segment });
    } else if (std.mem.eql(u8, mode, "restore")) {
        var arena = std.heap.ArenaAllocator.init(gpa);
        defer arena.deinit();
        const request = (try th.restore(321))[0].effect.load;
        _ = try th.step(.{ .loaded = try disk.load(arena.allocator(), request) });
        const micros = start.durationTo(Io.Clock.Timestamp.now(io, .awake)).raw.toMicroseconds();
        if (th.store.context.items.len != 3 or th.store.history_bytes > 300000 or th.store.position.segment < 10 or th.status() != .idle) return error.InvalidWindow;
        std.debug.print("restore {d} us, {d} active history bytes, {d} rows\n", .{ micros, th.store.history_bytes, th.history().len });
    } else return error.UnknownCase;
}
