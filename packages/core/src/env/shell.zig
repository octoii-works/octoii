const std = @import("std");
pub const Command = union(enum) { shell: []const u8, argv: []const []const u8 };
pub const EnvEntry = struct { name: []const u8, value: ?[]const u8 };
pub const ExecOptions = struct {
    cwd: []const u8,
    env: []const EnvEntry = &.{},
    inherit_env: bool = true,
    timeout_ms: ?u64 = null,
    max_output_bytes: usize = 50 * 1024,
    max_output_lines: usize = 2000,
    max_file_bytes: u64 = 64 * 1024 * 1024,
};
pub const ExecResult = struct {
    termination: enum { exited, signaled, timed_out, cancelled },
    exit_code: ?u32 = null,
    signal: ?[]const u8 = null,
    output: []const u8,
    truncated: bool = false,
    saved: ?struct { id: [16]u8, digest: [32]u8 } = null,
    full_output_path: ?[]const u8 = null,
    output_error: ?[]const u8 = null,
    total_bytes: u64,
    total_lines: u64,
    duration_ms: u64,
};
/// Native sinks run on a worker and may miss updates. Copy borrowed
/// bytes before returning. Any waits must cooperate with std.Io cancellation.
pub const Progress = struct {
    context: *anyopaque,
    emit: *const fn (*anyopaque, []const u8) void,
};
pub const Shell = struct {
    context: *anyopaque,
    name: []const u8,
    binding: []const u8,
    exec_fn: *const fn (*anyopaque, std.Io, std.mem.Allocator, Command, ExecOptions, ?Progress) anyerror!ExecResult,
    pub fn exec(self: Shell, io: std.Io, arena: std.mem.Allocator, command: Command, options: ExecOptions, progress: ?Progress) !ExecResult {
        return self.exec_fn(self.context, io, arena, command, options, progress);
    }
};
