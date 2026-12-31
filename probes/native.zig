//! Independent Zig caller. A probe-only command runs the real built-ins
//! against a mutable memory file supplied by the acceptance driver.
const std = @import("std");
const api = @import("octoii_core");
const Session = api.embedding.Session;
const Text = []const u8;

// Keep the probe hermetic while exercising the built-in Shell result encoder.
fn fixtureShell(_: *anyopaque, _: std.Io, _: std.mem.Allocator, cmd: api.Command, options: api.ExecOptions, _: ?api.ShellProgress) !api.ExecResult {
    if (cmd != .shell or !std.mem.eql(u8, cmd.shell, "printf fixture") or !std.mem.eql(u8, options.cwd, "/project")) return error.UnexpectedCommand;
    return .{ .termination = .exited, .exit_code = 0, .output = "fixture", .duration_ms = 1, .total_bytes = 7, .total_lines = 1 };
}

fn tool(io: std.Io, a: std.mem.Allocator, s: *Session, line: Text) !Text {
    const data = try std.json.parseFromSliceLeaky(struct { file: Text, call: api.Invocation }, a, line, .{});
    var e = s.thread.caps.env.?;
    if (e.shell) |*shell| shell.exec_fn = fixtureShell;
    const path = "/project/config";
    try e.fs.write.?(e.fs.context, io, path, data.file);
    const result = try api.executeTool(e, io, a, data.call, 0);
    return std.json.Stringify.valueAlloc(a, .{
        .file = try e.fs.readAll(io, a, path, 65536),
        .status = result.status,
        .output = result.output[0].text.text,
        .structuredOutput = result.structured_output,
        .details = result.details,
        .diagnostics = result.diagnostics,
    }, .{ .emit_null_optional_fields = false });
}

pub fn main(init: std.process.Init) !void {
    const io = init.io;
    const buffer = try init.gpa.alloc(u8, 4 * 1024 * 1024);
    defer init.gpa.free(buffer);
    var input = std.Io.File.stdin().readerStreaming(io, buffer);
    var session: ?*Session = null;
    defer if (session) |s| s.destroy();
    while (try input.interface.takeDelimiter('\n')) |line| {
        var arena = std.heap.ArenaAllocator.init(init.gpa);
        defer arena.deinit();
        var reply: Text = "null";
        if (line.len == 0) {
            if (session) |s| s.destroy();
            session = null;
        } else if (session) |s| {
            if (line[0] == '@') {
                reply = try tool(io, arena.allocator(), s, line[1..]);
            } else {
                try s.step(line);
                reply = s.bytes;
            }
        } else session = try Session.create(init.gpa, line);
        try std.Io.File.stdout().writeStreamingAll(io, reply);
        try std.Io.File.stdout().writeStreamingAll(io, "\n");
    }
}
