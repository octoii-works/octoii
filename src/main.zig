const std = @import("std");
const version = @import("build_options").version;

const help =
    \\Octoii — portable coding agent (development build)
    \\
    \\Usage: octoii [--help | --version]
    \\
    \\This build provides the project scaffold. Agent execution is not yet available.
    \\
;

const Command = enum { usage, version_info, invalid };

fn parse(arg: ?[]const u8) Command {
    const value = arg orelse return .usage;
    if (std.mem.eql(u8, value, "--help")) return .usage;
    if (std.mem.eql(u8, value, "--version")) return .version_info;
    return .invalid;
}

pub fn main(init: std.process.Init) !u8 {
    var args = try init.minimal.args.iterateAllocator(init.arena.allocator());
    defer args.deinit();
    _ = args.next();
    const arg = args.next();
    const command = parse(arg);
    if (command == .invalid or (arg != null and args.next() != null)) {
        try std.Io.File.stderr().writeStreamingAll(init.io, "Unsupported arguments. See octoii --help.\n");
        return 2;
    }
    try std.Io.File.stdout().writeStreamingAll(init.io, switch (command) {
        .usage => help,
        .version_info => "octoii " ++ version ++ "\n",
        .invalid => unreachable,
    });
    return 0;
}

test "unsupported tasks cannot be reported as successful runs" {
    try std.testing.expectEqual(Command.invalid, parse("-p"));
    try std.testing.expectEqual(Command.usage, parse(null));
    try std.testing.expectEqual(Command.version_info, parse("--version"));
}
