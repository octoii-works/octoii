//! Octoii CLI entrypoint (Zig 0.17.1).

const std = @import("std");
const octoii = @import("octoii");

pub fn main(init: std.process.Init) !void {
    var stdout_buf: [1024]u8 = undefined;
    var stdout_writer = std.Io.File.stdout().writer(init.io, &stdout_buf);
    const out = &stdout_writer.interface;
    try out.print("octoii {s} (zig 0.17.1)\n", .{octoii.version});
    try out.flush();
}

test "main module compiles" {
    try std.testing.expectEqualStrings("0.1.0", octoii.version);
}
