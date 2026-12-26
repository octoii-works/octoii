//! Native reference driver for the shared cross-host acceptance fixture.
const std = @import("std");
const api = @import("octoii");
const Io = std.Io;
const id: api.thread.ThreadId = @fromBackingInt(7);

pub fn main(init: std.process.Init) !void {
    var options: api.thread.Options = .{
        .seed = 43,
        .before_tool_call = .mutations,
        .after_tool_call = if (init.environ_map.contains("OCTOII_TEST_AFTER")) .all else .none,
    };
    const io = init.io;
    const gpa = init.gpa;
    const cwd = Io.Dir.cwd();
    try cwd.createDir(io, "journal", .fromMode(0o700));
    const dir = try cwd.openDir(io, "journal", .{ .follow_symlinks = false });
    defer dir.close(io);
    var buffer: [32768]u8 = undefined;
    var input = Io.File.stdin().readerStreaming(io, &buffer);
    var done = false;
    while (!done) {
        var journal = try api.journal.Journal.open(gpa, io, dir, id);
        defer journal.deinit(gpa);
        var restoring = journal.revision() != 0;
        var t = if (restoring) try journal.restoreWindow(gpa, options) else api.Thread.initWithOptions(gpa, id, options);
        defer t.deinit();
        while (true) {
            var scratch = std.heap.ArenaAllocator.init(gpa);
            defer scratch.deinit();
            const arena = scratch.allocator();
            const event: api.thread.Event = if (restoring) blk: {
                restoring = false;
                break :blk .{ .now_ms = t.now_ms, .data = .resume_pending };
            } else blk: {
                const line = try input.interface.takeDelimiter('\n') orelse {
                    if (t.status() != .idle) return error.UnfinishedTurn;
                    done = true;
                    break;
                };
                if (line.len == 0) break;
                const payload = try std.json.parseFromSliceLeaky(api.embedding.Input, arena, line, .{});
                if (payload.v != api.embedding.wire_version) return error.Incompatible;
                break :blk payload.event;
            };
            const effects = try journal.step(&t, event, .none);
            options.provider_identity = t.options.provider_identity;
            options.image_input = t.options.image_input;
            const batch: api.embedding.Batch = .{ .status = t.status(), .turn = t.turn, .effects = try api.embedding.projectEffects(arena, effects), .reconcile = if (t.phase == .uncertain or t.phase == .resolving_mutation) t.pending() else null };
            const ws: api.native.Workspace = .{ .arena = arena, .io = io, .root = cwd };
            var results: [api.thread.max_effects]api.thread.Result = undefined;
            var count: usize = 0;
            for (effects) |effect| if (effect == .invoke_tool) {
                switch (effect.invoke_tool.action) {
                    inline .read, .edit => |args| if (!std.mem.eql(u8, args.path, "config")) return error.UnexpectedPath,
                    inline .grep, .glob => |args| if (!std.mem.eql(u8, args.path, "config")) return error.UnexpectedPath,
                    else => return error.UnexpectedTool,
                }
                results[count] = try ws.execute(effect.invoke_tool.action);
                count += 1;
            };
            const result = try std.json.Stringify.valueAlloc(arena, .{ .batch = batch, .observed = if (count == 1) results[0] else null, .results = results[0..count] }, .{ .emit_nonportable_numbers_as_strings = true });
            try Io.File.stdout().writeStreamingAll(io, try std.mem.concat(arena, u8, &.{ result, "\n" }));
        }
    }
}
