//! Replay unframed Responses events through a registered native provider.
//! The host loads the fixture. The core only receives a typed Request.
const std = @import("std");
const core = @import("octoii");
const cli = @import("octoii_cli");

const Fixture = struct {
    frames: []const []const u8,
    fn generate(ctx: ?*anyopaque, _: std.mem.Allocator, request: core.provider.Request) ![]const []const u8 {
        const self: *const Fixture = @ptrCast(@alignCast(ctx.?));
        if (request.messages.len == 0 or request.instructions.len == 0) return error.InvalidRequest;
        if (std.mem.eql(u8, request.model, "summary") != (request.tools == null)) return error.InvalidPurpose;
        if (std.mem.eql(u8, request.model, "cancel")) return error.UserCancelled;
        return self.frames;
    }
};

pub fn main(init: std.process.Init) !u8 {
    const arena = init.arena.allocator();
    const data = try std.Io.Dir.cwd().readFileAlloc(init.io, "frames.json", arena, .limited(8 * 1024 * 1024));
    var fixture = Fixture{ .frames = try std.json.parseFromSliceLeaky([]const []const u8, arena, data, .{}) };
    const version = try std.fmt.parseInt(u32, init.environ_map.get("FIXTURE_VERSION") orelse "1", 10);
    return cli.runWithProviders(init, &.{.{
        .binding = .{ .name = "fixture", .version = version, .context = &fixture, .events = .{ .protocol = .responses, .generate = Fixture.generate } },
        .context_window = 1048576,
    }});
}
