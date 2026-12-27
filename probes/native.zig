//! Native reference driver for the shared cross-host acceptance fixture (RFC-0001..0006).
const std = @import("std");
const api = @import("octoii");
const Io = std.Io;

const thread_id = api.thread.ThreadId.fromU128(7);

pub fn main(init: std.process.Init) !void {
    const gpa = init.gpa;
    const io = init.io;
    var simulate_shell = false;
    var args = try init.minimal.args.iterateAllocator(gpa);
    defer args.deinit();
    _ = args.next();
    while (args.next()) |arg| {
        if (std.mem.eql(u8, arg, "--simulate-shell")) simulate_shell = true;
    }

    const options: api.thread.Options = .{
        .durable = true,
        .seed = 43,
        .before_tool_call = .mutations,
        .after_tool_call = if (init.environ_map.contains("OCTOII_TEST_AFTER")) .all else .none,
        .workspace = .{ .shell = simulate_shell },
        .tools = .{ .shell = simulate_shell },
    };

    const cwd = Io.Dir.cwd();
    try cwd.createDir(io, "journal", .fromMode(0o700));
    const dir = try cwd.openDir(io, "journal", .{ .follow_symlinks = false });
    defer dir.close(io);

    var buffer: [65536]u8 = undefined;
    var input = Io.File.stdin().readerStreaming(io, &buffer);
    var done = false;
    while (!done) {
        var journal = try api.journal.Journal.open(gpa, io, dir, thread_id);
        defer journal.deinit(gpa);
        var restoring = journal.headSeq() != 0;
        var t = if (restoring)
            try journal.restore(gpa, options)
        else
            try api.thread.Thread.initWithOptions(gpa, thread_id, options);
        defer t.deinit();

        while (true) {
            var scratch = std.heap.ArenaAllocator.init(gpa);
            defer scratch.deinit();
            const arena = scratch.allocator();

            const effects: []const api.thread.Effect = if (restoring) blk: {
                restoring = false;
                break :blk try journal.resumePending(&t, t.now_ms);
            } else blk: {
                const line = try input.interface.takeDelimiter('\n') orelse {
                    if (t.status() != .idle) return error.UnfinishedTurn;
                    done = true;
                    break;
                };
                if (line.len == 0) break;
                const payload = try std.json.parseFromSliceLeaky(api.embedding.StepInput, arena, line, .{
                    .allocate = .alloc_always,
                });
                if (payload.v != api.embedding.wire_version) return error.Incompatible;
                break :blk try journal.step(&t, payload.delivery, .none);
            };

            const batch: api.embedding.BatchOutput = .{
                .status = t.status(),
                .turn = .{ .value = t.turn },
                .seq = .{ .value = t.committed_seq },
                .effects = try api.embedding.projectEffects(arena, effects),
                .reconcile = if (t.phase == .uncertain or t.phase == .resolving_mutation) t.pending() else null,
            };

            const ws: api.native.Workspace = .{ .arena = arena, .io = io, .root = cwd };
            var results: [api.thread.max_effects]api.thread.Result = undefined;
            var count: usize = 0;
            for (effects) |effect| if (effect == .tool and !effect.tool.reconcile) {
                switch (effect.tool.action) {
                    inline .read, .edit => |a| if (!std.mem.eql(u8, a.path, "config")) return error.UnexpectedPath,
                    inline .grep, .glob => |a| if (!std.mem.eql(u8, a.path, "config")) return error.UnexpectedPath,
                    else => return error.UnexpectedTool,
                }
                results[count] = try ws.execute(effect.tool.action);
                count += 1;
            };

            const out = try std.json.Stringify.valueAlloc(arena, .{
                .batch = batch,
                .observed = if (count == 1) results[0] else null,
                .results = results[0..count],
            }, .{ .emit_null_optional_fields = false });
            try Io.File.stdout().writeStreamingAll(io, try std.mem.concat(arena, u8, &.{ out, "\n" }));
        }
    }
}
