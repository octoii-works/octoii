//! Octoii CLI & daemon entrypoint (Zig 0.17.1).

const builtin = @import("builtin");
const std = @import("std");
const octoii = @import("octoii");

pub fn main(init: std.process.Init) !u8 {
    if (builtin.os.tag != .windows) {
        const sa_ign: std.posix.Sigaction = .{
            .handler = .{ .handler = std.posix.SIG.IGN },
            .mask = std.posix.sigemptyset(),
            .flags = 0,
        };
        std.posix.sigaction(std.posix.SIG.PIPE, &sa_ign, null);
    }

    const arena = init.arena.allocator();

    var arg_it = try init.minimal.args.iterateAllocator(arena);
    defer arg_it.deinit();

    // Skip argv[0]
    _ = arg_it.next();
    var argv: std.ArrayList([]const u8) = .empty;
    while (arg_it.next()) |arg| {
        try argv.append(arena, arg);
    }

    // Frozen v1 `terminal-holder` self-bootstrap entry must run before CLI parsing.
    if (argv.items.len >= 1 and std.mem.eql(u8, argv.items[0], octoii.daemon.holder.HOLDER_ENTRY)) {
        return octoii.daemon.holder.runHolderEntry(init.io, init.gpa, argv.items[1..]);
    }

    const stdin_file = std.Io.File.stdin();
    const stdout_file = std.Io.File.stdout();
    const stderr_file = std.Io.File.stderr();

    var in_buf: [8192]u8 = undefined;
    var out_buf: [8192]u8 = undefined;
    var err_buf: [4096]u8 = undefined;

    var in_reader = stdin_file.readerStreaming(init.io, &in_buf);
    var out_writer = stdout_file.writerStreaming(init.io, &out_buf);
    var err_writer = stderr_file.writerStreaming(init.io, &err_buf);

    const stdout_is_tty = stdout_file.isTty(init.io) catch false;
    const stderr_is_tty = stderr_file.isTty(init.io) catch false;

    const code = octoii.cli.run(.{
        .io = init.io,
        .gpa = init.gpa,
        .arena = arena,
        .args = argv.items,
        .env = init.environ_map,
        .stdin = &in_reader.interface,
        .stdout = &out_writer.interface,
        .stderr = &err_writer.interface,
        .stdout_is_tty = stdout_is_tty,
        .stderr_is_tty = stderr_is_tty,
    });

    out_writer.interface.flush() catch {};
    err_writer.interface.flush() catch {};
    return code;
}

test "main exports CLI entrypoint" {
    try std.testing.expectEqual(@as(u32, 1), octoii.cli.SCHEMA_VERSION);
    try std.testing.expectEqualStrings("0.1.0", octoii.version);
}
