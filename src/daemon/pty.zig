//! RFC-0000, RFC-0001 & RFC-0002: Native `libghostty-vt` PTY execution engine.
//!
//! Spawns a POSIX PTY child in its own session & process group (`openpty`/`fork`/`setsid`/
//! `setpgid`/`TIOCSCTTY`), drives `@import("ghostty-vt")` `Terminal` + `vtStream`, separates
//! `OscStreamFilter` events cleanly at byte-exact boundaries, verifies per-proc HMAC tokens
//! (`OSC7901_TOKEN` / `OSC7577_TOKEN`), batches output via `stream.FrameBatcher`, and
//! tracks `SizeOwner`, semantic boundaries (`OSC 133`, `OSC 7900`), checkpoints, and scrollback.

const std = @import("std");
const builtin = @import("builtin");
const vt = @import("ghostty-vt");
const core = @import("../core/root.zig");
const kernel_error = core.kernel_error;
const osc = @import("../osc/root.zig");
const stream = @import("../stream/root.zig");
const sandbox = @import("../sandbox/root.zig");
const grep = @import("grep.zig");

pub const MAX_SCROLLBACK_LINES: usize = 5_000;
pub const MAX_CAPTURE_BYTES: usize = 256 * 1024;
pub const MAX_SUBSCRIBER_BACKLOG: usize = 256;

const TIOCSCTTY_CMD: c_ulong = if (builtin.os.tag == .linux) 0x540E else 0x20007461;
const TIOCSWINSZ_CMD: c_ulong = if (builtin.os.tag == .linux) 0x5414 else 0x80087467;

const c_pty = struct {
    extern "c" fn openpty(
        amaster: *std.posix.fd_t,
        aslave: *std.posix.fd_t,
        name: ?[*:0]u8,
        termp: ?*const anyopaque,
        winp: ?*const std.posix.winsize,
    ) c_int;

    extern "c" fn ioctl(fd: std.posix.fd_t, request: c_ulong, ...) c_int;
};

pub const OutputFrame = struct {
    seq: u64,
    encoding: stream.WireEncoding,
    payload: []u8,

    pub fn deinit(self: *OutputFrame, gpa: std.mem.Allocator) void {
        gpa.free(self.payload);
        self.* = undefined;
    }
};

pub const PtyCallbacks = struct {
    ctx: ?*anyopaque = null,
    on_output: ?*const fn (ctx: ?*anyopaque, instance: core.ProcInstance, frame: OutputFrame) void = null,
    on_activity: ?*const fn (ctx: ?*anyopaque, instance: core.ProcInstance, session_id: core.SessionId, activity: core.ProcActivity) void = null,
    on_resume: ?*const fn (ctx: ?*anyopaque, instance: core.ProcInstance, session_id: core.SessionId, tool: []const u8, resume_id: []const u8) void = null,
    on_osc: ?*const fn (ctx: ?*anyopaque, instance: core.ProcInstance, session_id: core.SessionId, event: osc.StreamEvent) void = null,
    on_exit: ?*const fn (ctx: ?*anyopaque, instance: core.ProcInstance, session_id: core.SessionId, code: ?i32, reason: core.ExitReason) void = null,
};

pub const SpawnPtyOptions = struct {
    instance: core.ProcInstance,
    session_id: core.SessionId,
    program: []const u8,
    args: []const []const u8 = &.{},
    cwd: ?[]const u8 = null,
    pty_size: core.PtySize = .default,
    net_scope: core.NetScope = .full,
    host_env: []const sandbox.EnvPair = &.{},
    injected_secrets: []const sandbox.EnvPair = &.{},
    extra_env: []const sandbox.EnvPair = &.{},
    callbacks: PtyCallbacks = .{},
};

pub const PtyProc = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    instance: core.ProcInstance,
    session_id: core.SessionId,

    pid: std.c.pid_t,
    pgid: std.c.pid_t,
    master_fd: std.posix.fd_t,
    wake_pipe: [2]std.posix.fd_t,

    osc7901_token: [64]u8,
    osc7577_token: [64]u8,

    mutex: std.Io.Mutex = .init,
    exit_cond: std.Io.Condition = .init,
    shutdown_requested: std.atomic.Value(bool) = .init(false),
    reaped: bool = false,

    term: vt.Terminal,
    vt_stream: vt.TerminalStream = undefined,
    osc_filter: osc.OscStreamFilter = undefined,
    batcher: stream.FrameBatcher = .empty,
    output_seq: u64 = 0,

    // Semantic state tracked from OSC + VT + termios
    activity: core.ProcActivity = .idle,
    activity_owned_summary: ?[]u8 = null,
    echo_enabled: bool = true,
    paused: bool = false,
    stop_requested: bool = false,

    last_cwd: ?[]u8 = null,
    last_title: ?[]u8 = null,
    last_prompt_id: ?[]u8 = null,
    last_resume_tool: ?[]u8 = null,
    last_resume_id: ?[]u8 = null,

    cmd_capturing: bool = false,
    cmd_capture_buf: std.ArrayList(u8) = .empty,
    last_command_output: ?[]u8 = null,
    last_command_exit_code: ?i32 = null,

    region_capturing: bool = false,
    region_capture_buf: std.ArrayList(u8) = .empty,
    last_region_output: ?[]u8 = null,

    // Bounded plain scrollback ring for proc.read / proc.grep / fetchHistory
    scrollback_lines: std.ArrayList([]u8) = .empty,
    cur_line: std.ArrayList(u8) = .empty,
    in_csi_escape: bool = false,
    in_esc_seq: bool = false,
    last_was_cr: bool = false,

    // Lifecycle exit state
    exited: bool = false,
    exit_code: ?i32 = null,
    exit_reason: ?core.ExitReason = null,
    exited_ms: ?u64 = null,

    callbacks: PtyCallbacks = .{},
    reader_thread: ?std.Thread = null,

    pub fn spawn(
        io: std.Io,
        gpa: std.mem.Allocator,
        opts: SpawnPtyOptions,
    ) !*PtyProc {
        if (!opts.pty_size.isValid()) return error.Einternal;
        if (opts.program.len == 0 or std.mem.indexOfScalar(u8, opts.program, 0) != null) {
            return error.Eperm;
        }

        // Generate isolated per-Proc 256-bit HMAC tokens before fork().
        var raw_tok_7901: [32]u8 = undefined;
        var raw_tok_7577: [32]u8 = undefined;
        io.random(&raw_tok_7901);
        io.random(&raw_tok_7577);
        defer std.crypto.secureZero(u8, &raw_tok_7901);
        defer std.crypto.secureZero(u8, &raw_tok_7577);

        const hex_7901 = std.fmt.bytesToHex(raw_tok_7901, .lower);
        const hex_7577 = std.fmt.bytesToHex(raw_tok_7577, .lower);

        // Pre-resolve executable path, argv, cwd, and sanitized env BEFORE fork() so child stays 100% async-signal-safe.
        var launch_arena = std.heap.ArenaAllocator.init(gpa);
        defer launch_arena.deinit();
        const aa = launch_arena.allocator();

        const exe_z = try resolveExecutableZ(io, aa, opts.program, opts.host_env);
        const cwd_z: ?[*:0]const u8 = if (opts.cwd) |cwd| blk: {
            if (cwd.len == 0 or std.mem.indexOfScalar(u8, cwd, 0) != null) return error.Eperm;
            break :blk (try aa.dupeSentinel(u8, cwd, 0)).ptr;
        } else null;

        const argv_ptrs = try buildArgvZ(aa, opts.program, opts.args);
        const envp_ptrs = try buildChildEnvZ(aa, opts, &hex_7901, &hex_7577);

        // Open wake pipe for lock-free reader wakeup during shutdown.
        var wake_pipe: [2]std.posix.fd_t = undefined;
        if (std.c.pipe(&wake_pipe) != 0) return error.Einternal;
        errdefer {
            _ = std.posix.system.close(wake_pipe[0]);
            _ = std.posix.system.close(wake_pipe[1]);
        }
        setCloexec(wake_pipe[0]);
        setCloexec(wake_pipe[1]);
        setNonblocking(wake_pipe[0]);
        setNonblocking(wake_pipe[1]);

        // Open PTY pair with requested initial window size.
        var ws: std.posix.winsize = .{
            .row = opts.pty_size.rows,
            .col = opts.pty_size.cols,
            .xpixel = 0,
            .ypixel = 0,
        };
        var master_fd: std.posix.fd_t = undefined;
        var slave_fd: std.posix.fd_t = undefined;
        if (c_pty.openpty(&master_fd, &slave_fd, null, null, &ws) < 0) {
            return error.Einternal;
        }
        errdefer {
            _ = std.posix.system.close(master_fd);
        }
        setCloexec(master_fd);

        // Ensure UTF-8 input line discipline bit (important on macOS!).
        if (std.posix.tcgetattr(master_fd)) |attrs_init| {
            var attrs = attrs_init;
            attrs.iflag.IUTF8 = true;
            std.posix.tcsetattr(master_fd, .NOW, attrs) catch {};
        } else |_| {}

        const self = try gpa.create(PtyProc);
        errdefer gpa.destroy(self);

        var term = try vt.Terminal.init(io, gpa, .{
            .cols = opts.pty_size.cols,
            .rows = opts.pty_size.rows,
        });
        errdefer term.deinit(gpa);

        self.* = .{
            .io = io,
            .gpa = gpa,
            .instance = opts.instance,
            .session_id = opts.session_id,
            .pid = -1,
            .pgid = -1,
            .master_fd = master_fd,
            .wake_pipe = wake_pipe,
            .osc7901_token = hex_7901,
            .osc7577_token = hex_7577,
            .term = term,
            .callbacks = opts.callbacks,
        };
        self.vt_stream = self.term.vtStream();
        errdefer self.vt_stream.deinit();
        self.osc_filter = osc.OscStreamFilter.init(.{
            .osc7901_token = &self.osc7901_token,
            .osc7577_token = &self.osc7577_token,
            .require_7577_hmac = true,
            .passthrough_osc52_writes = true,
        });
        errdefer self.osc_filter.deinit(gpa);

        const fork_rc = std.c.fork();
        if (fork_rc < 0) {
            return error.Einternal;
        }
        if (fork_rc == 0) {
            // Child process: async-signal-safe setup ONLY!
            _ = std.posix.system.close(wake_pipe[0]);
            _ = std.posix.system.close(wake_pipe[1]);
            _ = std.posix.system.close(master_fd);

            _ = std.c.setsid();
            _ = std.c.setpgid(0, 0);
            _ = c_pty.ioctl(slave_fd, TIOCSCTTY_CMD, @as(c_ulong, 0));

            _ = std.c.dup2(slave_fd, std.posix.STDIN_FILENO);
            _ = std.c.dup2(slave_fd, std.posix.STDOUT_FILENO);
            _ = std.c.dup2(slave_fd, std.posix.STDERR_FILENO);
            if (slave_fd > 2) _ = std.posix.system.close(slave_fd);

            if (cwd_z) |dir_p| {
                if (std.c.chdir(dir_p) != 0) std.c._exit(126);
            }

            _ = std.c.execve(exe_z, argv_ptrs, envp_ptrs);
            std.c._exit(127);
        }

        // Parent closes slave fd; child holds its own duped TTY FDs.
        _ = std.posix.system.close(slave_fd);
        setNonblocking(master_fd);

        self.pid = fork_rc;
        self.pgid = fork_rc;

        self.reader_thread = try std.Thread.spawn(.{}, readerThreadMain, .{self});
        return self;
    }

    pub fn deinit(self: *PtyProc) void {
        self.shutdown_requested.store(true, .release);

        // Terminate child process group if still active before waking reader thread
        self.mutex.lockUncancelable(self.io);
        const should_kill = !self.exited and !self.reaped and self.pgid > 0;
        const pgid = self.pgid;
        const pid = self.pid;
        self.mutex.unlock(self.io);

        if (should_kill) {
            std.posix.kill(-pgid, .KILL) catch std.posix.kill(pid, .KILL) catch {};
        }

        const wake_byte = [_]u8{1};
        _ = std.c.write(self.wake_pipe[1], &wake_byte, 1);

        if (self.reader_thread) |th| {
            th.join();
            self.reader_thread = null;
        }

        if (!self.reaped and pid > 0) {
            var status: c_int = 0;
            _ = std.c.waitpid(pid, &status, 0);
            self.reaped = true;
        }

        _ = std.posix.system.close(self.master_fd);
        _ = std.posix.system.close(self.wake_pipe[0]);
        _ = std.posix.system.close(self.wake_pipe[1]);

        std.crypto.secureZero(u8, &self.osc7901_token);
        std.crypto.secureZero(u8, &self.osc7577_token);

        self.vt_stream.deinit();
        self.term.deinit(self.gpa);
        self.osc_filter.deinit(self.gpa);
        self.batcher.deinit(self.gpa);

        if (self.activity_owned_summary) |s| self.gpa.free(s);
        if (self.last_cwd) |s| self.gpa.free(s);
        if (self.last_title) |s| self.gpa.free(s);
        if (self.last_prompt_id) |s| self.gpa.free(s);
        if (self.last_resume_tool) |s| self.gpa.free(s);
        if (self.last_resume_id) |s| self.gpa.free(s);
        if (self.last_command_output) |s| self.gpa.free(s);
        if (self.last_region_output) |s| self.gpa.free(s);
        self.cmd_capture_buf.deinit(self.gpa);
        self.region_capture_buf.deinit(self.gpa);
        for (self.scrollback_lines.items) |line| self.gpa.free(line);
        self.scrollback_lines.deinit(self.gpa);
        self.cur_line.deinit(self.gpa);

        self.gpa.destroy(self);
    }

    pub fn writeInput(
        self: *PtyProc,
        bytes: []const u8,
        expected_prompt_id: ?[]const u8,
    ) kernel_error.Error!void {
        self.mutex.lockUncancelable(self.io);
        if (self.exited) {
            self.mutex.unlock(self.io);
            return error.Ebusy;
        }
        if (expected_prompt_id) |expected| {
            const current = self.last_prompt_id orelse {
                self.mutex.unlock(self.io);
                return error.ErevConflict;
            };
            if (!std.mem.eql(u8, expected, current)) {
                self.mutex.unlock(self.io);
                return error.ErevConflict;
            }
        }
        const fd = self.master_fd;
        self.mutex.unlock(self.io);

        var written: usize = 0;
        while (written < bytes.len) {
            const n = std.c.write(fd, bytes[written..].ptr, bytes.len - written);
            if (n > 0) {
                written += @intCast(n);
                continue;
            }
            const err = std.posix.errno(n);
            switch (err) {
                .INTR => continue,
                .AGAIN => {
                    var pfd = [_]std.posix.pollfd{.{
                        .fd = fd,
                        .events = std.posix.POLL.OUT,
                        .revents = 0,
                    }};
                    _ = std.posix.poll(&pfd, 100) catch return error.Einternal;
                },
                else => return error.Einternal,
            }
        }
    }

    pub fn resize(self: *PtyProc, size: core.PtySize) (kernel_error.Error || std.mem.Allocator.Error)!void {
        if (!size.isValid()) return error.Einternal;

        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        if (self.exited) return error.Ebusy;

        const ws: std.posix.winsize = .{
            .row = size.rows,
            .col = size.cols,
            .xpixel = 0,
            .ypixel = 0,
        };
        if (c_pty.ioctl(self.master_fd, TIOCSWINSZ_CMD, @intFromPtr(&ws)) < 0) {
            return error.Einternal;
        }
        self.term.resize(self.gpa, .{
            .cols = size.cols,
            .rows = size.rows,
        }) catch |err| switch (err) {
            error.OutOfMemory => return error.OutOfMemory,
            else => return error.Einternal,
        };
    }

    pub fn signal(self: *PtyProc, sig: core.StopSignal) kernel_error.Error!void {
        self.mutex.lockUncancelable(self.io);
        if (self.exited) {
            self.mutex.unlock(self.io);
            return;
        }
        const posix_sig: std.posix.SIG = switch (sig) {
            .interrupt => .INT,
            .terminate => .TERM,
            .kill => .KILL,
        };
        if (sig != .interrupt) self.stop_requested = true;
        const pgid = self.pgid;
        const pid = self.pid;
        self.mutex.unlock(self.io);

        std.posix.kill(-pgid, posix_sig) catch {
            std.posix.kill(pid, posix_sig) catch |err| switch (err) {
                error.ProcessNotFound => return,
                error.PermissionDenied => return error.Eperm,
                else => return error.Einternal,
            };
        };
    }

    pub fn pause(self: *PtyProc) kernel_error.Error!void {
        self.mutex.lockUncancelable(self.io);
        if (self.exited) {
            self.mutex.unlock(self.io);
            return error.Ebusy;
        }
        const pgid = self.pgid;
        const pid = self.pid;
        self.paused = true;
        self.setActivityLocked(.{ .blocked = .{ .kind = .resource_paused, .summary = "paused by caller" } }) catch {};
        self.mutex.unlock(self.io);

        std.posix.kill(-pgid, .STOP) catch std.posix.kill(pid, .STOP) catch |err| switch (err) {
            error.ProcessNotFound => return error.Enoent,
            error.PermissionDenied => return error.Eperm,
            else => return error.Einternal,
        };
        // Emit static summary outside mutex (never read `self.activity` unlocked).
        self.emitActivity(.{ .blocked = .{ .kind = .resource_paused, .summary = "paused by caller" } });
    }

    pub fn isPaused(self: *PtyProc) bool {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        return self.paused;
    }

    pub fn resumeProc(self: *PtyProc) kernel_error.Error!void {
        self.mutex.lockUncancelable(self.io);
        if (self.exited) {
            self.mutex.unlock(self.io);
            return error.Ebusy;
        }
        const pgid = self.pgid;
        const pid = self.pid;
        self.paused = false;
        self.setActivityLocked(.idle) catch {};
        self.mutex.unlock(self.io);

        std.posix.kill(-pgid, .CONT) catch std.posix.kill(pid, .CONT) catch |err| switch (err) {
            error.ProcessNotFound => return error.Enoent,
            error.PermissionDenied => return error.Eperm,
            else => return error.Einternal,
        };
        self.emitActivity(.idle);
    }

    pub const WaitOutcome = struct {
        timed_out: bool,
        code: ?i32,
        reason: ?core.ExitReason,
    };

    pub fn waitExit(self: *PtyProc, timeout_ms: ?u64) kernel_error.Error!WaitOutcome {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        const deadline_ms: ?u64 = if (timeout_ms) |ms| nowAwakeMs(self.io) +| ms else null;
        while (!self.exited) {
            if (deadline_ms) |dl| {
                const now = nowAwakeMs(self.io);
                if (now >= dl) {
                    return .{ .timed_out = true, .code = null, .reason = null };
                }
                const rem_ns: i96 = @as(i96, dl - now) * std.time.ns_per_ms;
                self.exit_cond.waitTimeout(self.io, &self.mutex, .{
                    .duration = .{ .raw = .{ .nanoseconds = rem_ns }, .clock = .awake },
                }) catch |err| switch (err) {
                    error.Timeout => return .{ .timed_out = true, .code = null, .reason = null },
                    error.Canceled => return error.Einternal,
                };
            } else {
                self.exit_cond.wait(self.io, &self.mutex) catch return error.Einternal;
            }
        }
        return .{
            .timed_out = false,
            .code = self.exit_code,
            .reason = self.exit_reason,
        };
    }

    pub fn inAltScreen(self: *PtyProc) bool {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        return self.isAltScreenLocked();
    }

    pub fn isEchoEnabled(self: *PtyProc) bool {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        return self.echo_enabled;
    }

    pub fn isBracketedPaste(self: *PtyProc) bool {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        return self.term.modes.get(.bracketed_paste);
    }

    /// Builds a Viewport-First checkpoint directly from `ghostty-vt` screen state + modes.
    pub fn buildCheckpoint(self: *PtyProc, gpa: std.mem.Allocator) !stream.ViewportCheckpoint {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        _ = self.refreshEchoLocked();
        const cols: u16 = @intCast(self.term.cols);
        const rows: u16 = @intCast(self.term.rows);
        const cursor_col: u16 = @intCast(self.term.screens.active.cursor.x);
        const cursor_row: u16 = @intCast(self.term.screens.active.cursor.y);
        const modes = self.collectModeBitsLocked();

        var vt_aw: std.Io.Writer.Allocating = .init(gpa);
        defer vt_aw.deinit();

        const pages = &self.term.screens.active.pages;
        const top_left = pages.getTopLeft(.active);
        const bottom_right = pages.getBottomRight(.active) orelse top_left;

        var fmt = vt.formatter.TerminalFormatter.init(&self.term, .{
            .emit = .vt,
            .unwrap = false,
            .trim = true,
        });
        fmt.extra = .styles;
        fmt.content = .{ .selection = vt.Selection.init(top_left, bottom_right, false) };
        fmt.format(&vt_aw.writer) catch return error.OutOfMemory;

        const scrollback_total = self.scrollback_lines.items.len + @as(usize, if (self.cur_line.items.len > 0) 1 else 0);
        return try stream.ViewportCheckpoint.build(gpa, .{
            .cols = cols,
            .rows = rows,
            .cursor_col = cursor_col,
            .cursor_row = cursor_row,
            .modes = modes,
            .scrollback_total_lines = scrollback_total,
            .ansi_viewport = vt_aw.written(),
        });
    }

    pub fn fetchHistory(
        self: *PtyProc,
        gpa: std.mem.Allocator,
        offset_from_bottom: u64,
        page_lines: u32,
    ) !stream.HistoryPage {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        var views = try self.collectLineSlicesLocked(gpa);
        defer views.deinit(gpa);

        return try stream.HistoryPage.build(
            gpa,
            views.items,
            @intCast(offset_from_bottom),
            @intCast(page_lines),
        );
    }

    pub const OwnedReadSnapshot = struct {
        arena: std.heap.ArenaAllocator,
        snapshot: core.ProcReadSnapshot,

        pub fn deinit(self: *OwnedReadSnapshot) void {
            self.arena.deinit();
            self.* = undefined;
        }
    };

    pub fn readSnapshot(
        self: *PtyProc,
        gpa: std.mem.Allocator,
        include_history_tail: bool,
        history_lines: u32,
    ) !OwnedReadSnapshot {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);

        var arena_state = std.heap.ArenaAllocator.init(gpa);
        errdefer arena_state.deinit();
        const arena = arena_state.allocator();

        const visible_owned = try self.term.plainString(gpa);
        defer gpa.free(visible_owned);
        const visible = try arena.dupe(u8, visible_owned);

        const hist_tail: ?[]const u8 = if (include_history_tail) blk: {
            var views = try self.collectLineSlicesLocked(gpa);
            defer views.deinit(gpa);
            const count = @min(@as(usize, history_lines), views.items.len);
            const start = views.items.len - count;
            var aw: std.Io.Writer.Allocating = .init(arena);
            for (views.items[start..], 0..) |line, idx| {
                if (idx > 0) aw.writer.writeByte('\n') catch return error.OutOfMemory;
                aw.writer.writeAll(line) catch return error.OutOfMemory;
            }
            break :blk try aw.toOwnedSlice();
        } else null;

        return .{
            .arena = arena_state,
            .snapshot = .{
                .target = self.instance,
                .cols = @intCast(self.term.cols),
                .rows = @intCast(self.term.rows),
                .in_alt_screen = self.isAltScreenLocked(),
                .visible_text = visible,
                .history_tail = hist_tail,
                .last_resume_tool = if (self.last_resume_tool) |t| try arena.dupe(u8, t) else null,
                .last_resume_id = if (self.last_resume_id) |r| try arena.dupe(u8, r) else null,
                .last_command_output = if (self.last_command_output) |o| try arena.dupe(u8, o) else null,
                .last_command_exit_code = self.last_command_exit_code,
                .last_region_output = if (self.last_region_output) |r| try arena.dupe(u8, r) else null,
            },
        };
    }

    pub fn grepScrollback(self: *PtyProc, gpa: std.mem.Allocator, query: core.GrepQuery) !grep.SearchResult {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        var views = try self.collectLineSlicesLocked(gpa);
        defer views.deinit(gpa);

        return try grep.searchLines(gpa, views.items, query);
    }

    pub fn getActivityClone(self: *PtyProc, gpa: std.mem.Allocator) !core.ProcActivity {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        return switch (self.activity) {
            .idle => .idle,
            .done => .done,
            .working => |w| .{ .working = w },
            .blocked => |b| .{ .blocked = .{
                .kind = b.kind,
                .summary = try gpa.dupe(u8, b.summary),
            } },
            .@"error" => |e| .{ .@"error" = .{
                .summary = try gpa.dupe(u8, e.summary),
            } },
        };
    }

    // -------------------------------------------------------------------------
    // Background reader thread & byte-interleaved OSC + VT processing
    // -------------------------------------------------------------------------

    fn readerThreadMain(self: *PtyProc) void {
        var read_buf: [8192]u8 = undefined;
        var pfds = [_]std.posix.pollfd{
            .{ .fd = self.master_fd, .events = std.posix.POLL.IN, .revents = 0 },
            .{ .fd = self.wake_pipe[0], .events = std.posix.POLL.IN, .revents = 0 },
        };

        while (!self.shutdown_requested.load(.acquire)) {
            self.mutex.lockUncancelable(self.io);
            const now_ms = nowAwakeMs(self.io);
            const deadline_opt = self.batcher.nextDeadlineMs();
            const cur_echo = self.echo_enabled;
            self.mutex.unlock(self.io);

            const timeout_ms: i32 = if (deadline_opt) |dl| blk: {
                if (dl <= now_ms) break :blk 0;
                const diff = dl - now_ms;
                break :blk @intCast(@min(diff, 250));
            } else if (!cur_echo)
                25
            else
                100;

            pfds[0].revents = 0;
            pfds[1].revents = 0;
            _ = std.posix.poll(&pfds, timeout_ms) catch {};

            if ((pfds[1].revents & std.posix.POLL.IN) != 0) {
                var drain: [64]u8 = undefined;
                _ = std.posix.read(self.wake_pipe[0], &drain) catch {};
                break;
            }

            var eof_or_hup = false;
            if ((pfds[0].revents & std.posix.POLL.IN) != 0) {
                while (!self.shutdown_requested.load(.acquire)) {
                    const n = std.posix.read(self.master_fd, &read_buf) catch |err| switch (err) {
                        error.WouldBlock => break,
                        error.InputOutput, error.ConnectionResetByPeer => {
                            eof_or_hup = true;
                            break;
                        },
                        else => {
                            eof_or_hup = true;
                            break;
                        },
                    };
                    if (n == 0) {
                        eof_or_hup = true;
                        break;
                    }
                    self.processRawChunk(read_buf[0..n]);
                }
            } else if ((pfds[0].revents & (std.posix.POLL.HUP | std.posix.POLL.ERR | std.posix.POLL.NVAL)) != 0) {
                eof_or_hup = true;
            }

            // Flush batcher deadline if elapsed and project silent termios ECHO transitions
            self.flushBatcherIfDue(eof_or_hup);
            self.checkEchoFlip();

            // Check if child exited (either EOF on master or non-blocking waitpid)
            if (self.pollChildExit(eof_or_hup)) break;
        }

        self.flushBatcherIfDue(true);
    }

    fn processRawChunk(self: *PtyProc, raw: []const u8) void {
        // Split cleanly right after OSC terminators (`BEL` = 0x07 or `ST` = ESC `\`) so that
        // OSC 133 C/D and OSC 7900 region boundaries interleave byte-accurately with text in the same read().
        var start: usize = 0;
        var i: usize = 0;
        while (i < raw.len) {
            if (raw[i] == 0x07) {
                self.processSingleSegment(raw[start .. i + 1]);
                start = i + 1;
            } else if (raw[i] == 0x1b and i + 1 < raw.len and raw[i + 1] == '\\') {
                self.processSingleSegment(raw[start .. i + 2]);
                start = i + 2;
                i += 2;
                continue;
            }
            i += 1;
        }
        if (start < raw.len) {
            self.processSingleSegment(raw[start..]);
        }
    }

    fn processSingleSegment(self: *PtyProc, seg: []const u8) void {
        const PendingCB = union(enum) {
            output: OutputFrame,
            activity: core.ProcActivity,
            resumed: struct { tool: []u8, resume_id: []u8 },
            osc: osc.StreamEvent,
        };
        var out_cbs: std.ArrayList(PendingCB) = .empty;
        defer {
            for (out_cbs.items) |*cb| {
                switch (cb.*) {
                    .output => |*f| f.deinit(self.gpa),
                    .activity => |a| switch (a) {
                        .blocked => |b| self.gpa.free(b.summary),
                        .@"error" => |e| self.gpa.free(e.summary),
                        else => {},
                    },
                    .resumed => |r| {
                        self.gpa.free(r.tool);
                        self.gpa.free(r.resume_id);
                    },
                    .osc => |*ev| ev.deinit(self.gpa),
                }
            }
            out_cbs.deinit(self.gpa);
        }

        self.mutex.lockUncancelable(self.io);
        var locked = true;
        errdefer if (locked) self.mutex.unlock(self.io);

        var feed_res = self.osc_filter.feed(self.gpa, seg) catch return;
        defer feed_res.deinit(self.gpa);

        if (feed_res.clean_output.len > 0) {
            self.vt_stream.nextSlice(feed_res.clean_output);
            self.appendPlainScrollbackLocked(feed_res.clean_output) catch {};
            if (self.cmd_capturing) {
                appendStrippedCapture(self.gpa, &self.cmd_capture_buf, feed_res.clean_output) catch {};
            }
            if (self.region_capturing) {
                appendStrippedCapture(self.gpa, &self.region_capture_buf, feed_res.clean_output) catch {};
            }

            const now_ms = nowAwakeMs(self.io);
            if (self.batcher.push(self.gpa, feed_res.clean_output, now_ms) catch null) |batched| {
                defer self.gpa.free(batched);
                if (self.encodeOutputFrameLocked(batched)) |frame| {
                    out_cbs.append(self.gpa, .{ .output = frame }) catch {
                        var f = frame;
                        f.deinit(self.gpa);
                    };
                }
            }
        }

        if (self.refreshEchoLocked() and self.callbacks.on_osc != null) {
            if (buildEchoProjectionEvent(self.gpa, self.echo_enabled)) |echo_ev| {
                out_cbs.append(self.gpa, .{ .osc = echo_ev }) catch {
                    var tmp_ev = echo_ev;
                    tmp_ev.deinit(self.gpa);
                };
            } else |_| {}
        }

        for (feed_res.events) |*ev| {
            self.applyStreamEventLocked(ev, &out_cbs) catch {};
            // Clone or move event for callbacks if listener attached
            if (self.callbacks.on_osc != null) {
                if (cloneStreamEvent(self.gpa, ev.*)) |cloned| {
                    out_cbs.append(self.gpa, .{ .osc = cloned }) catch {
                        var c = cloned;
                        c.deinit(self.gpa);
                    };
                } else |_| {}
            }
        }

        self.mutex.unlock(self.io);
        locked = false;

        // Fire all callbacks strictly outside `self.mutex` to guarantee zero AB-BA lock cycles.
        for (out_cbs.items) |*cb| {
            switch (cb.*) {
                .output => |frame| {
                    if (self.callbacks.on_output) |f| {
                        f(self.callbacks.ctx, self.instance, frame);
                    }
                },
                .activity => |act| {
                    if (self.callbacks.on_activity) |f| {
                        f(self.callbacks.ctx, self.instance, self.session_id, act);
                    }
                },
                .resumed => |r| {
                    if (self.callbacks.on_resume) |f| {
                        f(self.callbacks.ctx, self.instance, self.session_id, r.tool, r.resume_id);
                    }
                },
                .osc => |ev| {
                    if (self.callbacks.on_osc) |f| {
                        f(self.callbacks.ctx, self.instance, self.session_id, ev);
                    }
                },
            }
        }
    }

    fn flushBatcherIfDue(self: *PtyProc, force: bool) void {
        self.mutex.lockUncancelable(self.io);
        const now_ms = nowAwakeMs(self.io);
        const raw_opt: ?[]u8 = if (force)
            (self.batcher.flushNow(self.gpa, now_ms) catch null)
        else
            (self.batcher.pollFlush(self.gpa, now_ms) catch null);

        var frame_opt: ?OutputFrame = null;
        if (raw_opt) |raw| {
            defer self.gpa.free(raw);
            frame_opt = self.encodeOutputFrameLocked(raw);
        }
        self.mutex.unlock(self.io);

        if (frame_opt) |*frame| {
            defer frame.deinit(self.gpa);
            if (self.callbacks.on_output) |f| {
                f(self.callbacks.ctx, self.instance, frame.*);
            }
        }
    }

    fn encodeOutputFrameLocked(self: *PtyProc, raw: []const u8) ?OutputFrame {
        if (raw.len == 0) return null;
        var encoded = stream.encodePayload(self.gpa, raw) catch return null;
        self.output_seq += 1;
        const seq = self.output_seq;
        const out: OutputFrame = .{
            .seq = seq,
            .encoding = encoded.encoding,
            .payload = encoded.payload,
        };
        encoded.payload = &.{};
        return out;
    }

    fn pollChildExit(self: *PtyProc, eof_hint: bool) bool {
        if (self.reaped) return true;
        var status: c_int = 0;
        const flags: c_int = if (eof_hint) 0 else @intCast(std.c.W.NOHANG);
        const rc = std.c.waitpid(self.pid, &status, flags);
        if (rc != self.pid) return false;

        const ustat: u32 = @bitCast(status);
        var code: ?i32 = null;
        var reason: core.ExitReason = .lost;

        self.mutex.lockUncancelable(self.io);
        const stop_req = self.stop_requested;
        if (std.c.W.IFEXITED(ustat)) {
            const cval: i32 = @intCast(std.c.W.EXITSTATUS(ustat));
            code = cval;
            reason = if (stop_req) .stopped_by_caller else .{ .code = cval };
        } else if (std.c.W.IFSIGNALED(ustat)) {
            const sig: i32 = @intCast(@backingInt(std.c.W.TERMSIG(ustat)));
            reason = if (stop_req) .stopped_by_caller else .{ .signal = sig };
        }
        self.reaped = true;
        self.exited = true;
        self.exit_code = code;
        self.exit_reason = reason;
        self.exited_ms = @intCast(@max(0, @divTrunc(std.Io.Clock.real.now(self.io).nanoseconds, std.time.ns_per_ms)));
        self.exit_cond.broadcast(self.io);
        self.mutex.unlock(self.io);

        if (self.callbacks.on_exit) |f| {
            f(self.callbacks.ctx, self.instance, self.session_id, code, reason);
        }
        return true;
    }

    fn applyStreamEventLocked(
        self: *PtyProc,
        ev: *const osc.StreamEvent,
        out_cbs: anytype,
    ) !void {
        switch (ev.*) {
            .osc133 => |c133| switch (c133.phase) {
                .prompt_start => {
                    self.cmd_capturing = false;
                    try self.setActivityLocked(.idle);
                    try out_cbs.append(self.gpa, .{ .activity = .idle });
                },
                .command_start => {},
                .command_executed => {
                    self.cmd_capturing = true;
                    self.cmd_capture_buf.clearRetainingCapacity();
                    try self.setActivityLocked(.{ .working = .{ .progress = null } });
                    try out_cbs.append(self.gpa, .{ .activity = .{ .working = .{ .progress = null } } });
                },
                .command_finished => {
                    self.cmd_capturing = false;
                    self.last_command_exit_code = c133.exit_code;
                    const captured = try self.gpa.dupe(u8, self.cmd_capture_buf.items);
                    if (self.last_command_output) |old| self.gpa.free(old);
                    self.last_command_output = captured;
                },
            },
            .osc7 => |o7| {
                const copy = try self.gpa.dupe(u8, o7.path);
                if (self.last_cwd) |old| self.gpa.free(old);
                self.last_cwd = copy;
            },
            .osc7501 => |o7501| {
                const act = try activityFromProgramState(self.gpa, o7501.state, o7501.progress, o7501.kind, o7501.message);
                try self.setActivityWithOwned(act);
                try out_cbs.append(self.gpa, .{ .activity = try cloneActivity(self.gpa, act) });
            },
            .osc7577 => |o7577| {
                if (o7577.authenticated) {
                    const tool = try self.gpa.dupe(u8, o7577.tool);
                    errdefer self.gpa.free(tool);
                    const rid = try self.gpa.dupe(u8, o7577.resume_id);
                    if (self.last_resume_tool) |old| self.gpa.free(old);
                    if (self.last_resume_id) |old| self.gpa.free(old);
                    self.last_resume_tool = tool;
                    self.last_resume_id = rid;
                    try out_cbs.append(self.gpa, .{ .resumed = .{
                        .tool = try self.gpa.dupe(u8, tool),
                        .resume_id = try self.gpa.dupe(u8, rid),
                    } });
                }
            },
            .osc7900 => |o7900| switch (o7900) {
                .activity => |a| {
                    const act = try activityFromProgramState(self.gpa, a.state, a.progress, a.kind, a.summary);
                    try self.setActivityWithOwned(act);
                    try out_cbs.append(self.gpa, .{ .activity = try cloneActivity(self.gpa, act) });
                },
                .@"resume" => |r| {
                    const tool = try self.gpa.dupe(u8, r.tool);
                    errdefer self.gpa.free(tool);
                    const rid = try self.gpa.dupe(u8, r.resume_id);
                    if (self.last_resume_tool) |old| self.gpa.free(old);
                    if (self.last_resume_id) |old| self.gpa.free(old);
                    self.last_resume_tool = tool;
                    self.last_resume_id = rid;
                    try out_cbs.append(self.gpa, .{ .resumed = .{
                        .tool = try self.gpa.dupe(u8, tool),
                        .resume_id = try self.gpa.dupe(u8, rid),
                    } });
                },
                .region => |reg| switch (reg.op) {
                    .start => {
                        self.region_capturing = true;
                        self.region_capture_buf.clearRetainingCapacity();
                    },
                    .end => {
                        self.region_capturing = false;
                        const captured = try self.gpa.dupe(u8, self.region_capture_buf.items);
                        if (self.last_region_output) |old| self.gpa.free(old);
                        self.last_region_output = captured;
                    },
                },
                .prompt => |p| {
                    if (p.clear) {
                        if (self.last_prompt_id) |old| self.gpa.free(old);
                        self.last_prompt_id = null;
                    } else {
                        const copy = try self.gpa.dupe(u8, p.id);
                        if (self.last_prompt_id) |old| self.gpa.free(old);
                        self.last_prompt_id = copy;
                    }
                },
                .title => |t| {
                    const copy = try self.gpa.dupe(u8, t.title);
                    if (self.last_title) |old| self.gpa.free(old);
                    self.last_title = copy;
                },
                .badge => {},
            },
            .osc7901, .osc8, .osc52, .osc9_4 => {},
        }
    }

    fn setActivityLocked(self: *PtyProc, act: core.ProcActivity) !void {
        if (self.activity_owned_summary) |old| {
            self.gpa.free(old);
            self.activity_owned_summary = null;
        }
        switch (act) {
            .blocked => |b| {
                const copy = try self.gpa.dupe(u8, b.summary);
                self.activity_owned_summary = copy;
                self.activity = .{ .blocked = .{ .kind = b.kind, .summary = copy } };
            },
            .@"error" => |e| {
                const copy = try self.gpa.dupe(u8, e.summary);
                self.activity_owned_summary = copy;
                self.activity = .{ .@"error" = .{ .summary = copy } };
            },
            else => self.activity = act,
        }
    }

    fn setActivityWithOwned(self: *PtyProc, owned_act: core.ProcActivity) !void {
        if (self.activity_owned_summary) |old| {
            self.gpa.free(old);
            self.activity_owned_summary = null;
        }
        switch (owned_act) {
            .blocked => |b| {
                self.activity_owned_summary = @constCast(b.summary);
                self.activity = owned_act;
            },
            .@"error" => |e| {
                self.activity_owned_summary = @constCast(e.summary);
                self.activity = owned_act;
            },
            else => self.activity = owned_act,
        }
    }

    fn emitActivity(self: *PtyProc, act: core.ProcActivity) void {
        if (self.callbacks.on_activity) |f| {
            f(self.callbacks.ctx, self.instance, self.session_id, act);
        }
    }

    fn refreshEchoLocked(self: *PtyProc) bool {
        if (std.posix.tcgetattr(self.master_fd)) |attrs| {
            const next_echo = attrs.lflag.ECHO;
            if (next_echo != self.echo_enabled) {
                self.echo_enabled = next_echo;
                return true;
            }
        } else |_| {}
        return false;
    }

    fn checkEchoFlip(self: *PtyProc) void {
        self.mutex.lockUncancelable(self.io);
        const flipped = self.refreshEchoLocked();
        const echo_on = self.echo_enabled;
        self.mutex.unlock(self.io);

        if (flipped) {
            if (self.callbacks.on_osc) |f| {
                if (buildEchoProjectionEvent(self.gpa, echo_on)) |ev_const| {
                    var ev = ev_const;
                    defer ev.deinit(self.gpa);
                    f(self.callbacks.ctx, self.instance, self.session_id, ev);
                } else |_| {}
            }
        }
    }

    fn buildEchoProjectionEvent(gpa: std.mem.Allocator, echo_on: bool) !osc.StreamEvent {
        const kind = try gpa.dupe(u8, "echo");
        errdefer gpa.free(kind);
        const app = try gpa.dupe(u8, "termios");
        errdefer gpa.free(app);
        const msg = try gpa.dupe(u8, if (echo_on) "echo=true" else "echo=false");
        errdefer gpa.free(msg);
        const id = try gpa.dupe(u8, if (echo_on) "on" else "off");
        return .{ .osc7501 = .{
            .state = if (echo_on) .idle else .blocked,
            .kind = kind,
            .app = app,
            .message = msg,
            .id = id,
        } };
    }

    fn isAltScreenLocked(self: *const PtyProc) bool {
        return self.term.modes.get(.alt_screen) or
            self.term.modes.get(.alt_screen_save_cursor_clear_enter) or
            self.term.modes.get(.alt_screen_legacy);
    }

    fn collectModeBitsLocked(self: *const PtyProc) stream.VtModeBits {
        return .{
            .alt_screen = self.isAltScreenLocked(),
            .bracketed_paste = self.term.modes.get(.bracketed_paste),
            .app_cursor_keys = self.term.modes.get(.cursor_keys),
            .focus_events = self.term.modes.get(.focus_event),
            .mouse_sgr = self.term.modes.get(.mouse_format_sgr),
            .synchronized_output = self.term.modes.get(.synchronized_output),
            .auto_wrap = self.term.modes.get(.wraparound),
            .cursor_visible = self.term.modes.get(.cursor_visible),
            .origin_mode = self.term.modes.get(.origin),
            .app_keypad = self.term.modes.get(.keypad_keys),
            .echo = self.echo_enabled,
            .grapheme_cluster_2027 = self.term.modes.get(.grapheme_cluster),
            .theme_sync_2031 = self.term.modes.get(.report_color_scheme),
            .inband_resize_2048 = self.term.modes.get(.in_band_size_reports),
        };
    }

    fn appendPlainScrollbackLocked(self: *PtyProc, bytes: []const u8) !void {
        var i: usize = 0;
        while (i < bytes.len) : (i += 1) {
            const b = bytes[i];
            if (self.in_csi_escape) {
                if (b >= 0x40 and b <= 0x7e) self.in_csi_escape = false;
                continue;
            }
            if (self.in_esc_seq) {
                self.in_esc_seq = false;
                if (b == '[') {
                    self.in_csi_escape = true;
                }
                continue;
            }
            if (b == 0x1b) {
                self.in_esc_seq = true;
                continue;
            }
            if (b == '\r') {
                self.last_was_cr = true;
                continue;
            }
            if (b == '\n') {
                self.last_was_cr = false;
                try self.commitCurLineLocked();
                continue;
            }
            if (self.last_was_cr) {
                self.last_was_cr = false;
                self.cur_line.clearRetainingCapacity();
            }
            if (b == 0x08) {
                if (self.cur_line.items.len > 0) self.cur_line.items.len -= 1;
                continue;
            }
            if (b >= 0x20 or b == '\t') {
                if (self.cur_line.items.len < 16 * 1024) {
                    try self.cur_line.append(self.gpa, b);
                }
            }
        }
    }

    fn commitCurLineLocked(self: *PtyProc) !void {
        const line = try self.gpa.dupe(u8, self.cur_line.items);
        self.cur_line.clearRetainingCapacity();
        if (self.scrollback_lines.items.len >= MAX_SCROLLBACK_LINES) {
            const oldest = self.scrollback_lines.orderedRemove(0);
            self.gpa.free(oldest);
        }
        try self.scrollback_lines.append(self.gpa, line);
    }

    const LineSlices = struct {
        items: [][]const u8,
        tail_dup: ?[]u8,

        fn deinit(self: *LineSlices, gpa: std.mem.Allocator) void {
            if (self.tail_dup) |t| gpa.free(t);
            gpa.free(self.items);
            self.* = undefined;
        }
    };

    fn collectLineSlicesLocked(self: *const PtyProc, gpa: std.mem.Allocator) !LineSlices {
        const has_tail = self.cur_line.items.len > 0;
        const total = self.scrollback_lines.items.len + @as(usize, if (has_tail) 1 else 0);
        const slices = try gpa.alloc([]const u8, total);
        errdefer gpa.free(slices);

        for (self.scrollback_lines.items, 0..) |line, idx| {
            slices[idx] = line;
        }
        var tail_dup: ?[]u8 = null;
        if (has_tail) {
            tail_dup = try gpa.dupe(u8, self.cur_line.items);
            slices[self.scrollback_lines.items.len] = tail_dup.?;
        }
        return .{ .items = slices, .tail_dup = tail_dup };
    }
};

fn appendStrippedCapture(gpa: std.mem.Allocator, buf: *std.ArrayList(u8), clean_bytes: []const u8) !void {
    if (buf.items.len >= MAX_CAPTURE_BYTES) return;
    const stripped = try core.queue.sanitizeUntrustedText(gpa, clean_bytes);
    defer gpa.free(stripped);

    const remaining = MAX_CAPTURE_BYTES - buf.items.len;
    const take = @min(remaining, stripped.len);
    for (stripped[0..take]) |ch| {
        if (ch == '\r') continue;
        try buf.append(gpa, ch);
    }
}

fn activityFromProgramState(
    gpa: std.mem.Allocator,
    state: osc.ProgramState,
    progress: ?u8,
    kind: ?[]const u8,
    summary: ?[]const u8,
) !core.ProcActivity {
    return switch (state) {
        .idle, .clear => .idle,
        .working => .{ .working = .{ .progress = progress } },
        .done => .done,
        .blocked => .{ .blocked = .{
            .kind = parseBlockedKind(kind),
            .summary = try gpa.dupe(u8, summary orelse "blocked"),
        } },
        .@"error" => .{ .@"error" = .{
            .summary = try gpa.dupe(u8, summary orelse "error"),
        } },
    };
}

fn parseBlockedKind(kind: ?[]const u8) core.BlockedKind {
    const k = kind orelse return .question;
    return core.BlockedKind.fromStr(k) orelse .question;
}

fn cloneActivity(gpa: std.mem.Allocator, act: core.ProcActivity) !core.ProcActivity {
    return switch (act) {
        .idle => .idle,
        .done => .done,
        .working => |w| .{ .working = w },
        .blocked => |b| .{ .blocked = .{
            .kind = b.kind,
            .summary = try gpa.dupe(u8, b.summary),
        } },
        .@"error" => |e| .{ .@"error" = .{
            .summary = try gpa.dupe(u8, e.summary),
        } },
    };
}

fn cloneStreamEvent(gpa: std.mem.Allocator, ev: osc.StreamEvent) !osc.StreamEvent {
    return switch (ev) {
        .osc133 => |v| .{ .osc133 = .{
            .phase = v.phase,
            .exit_code = v.exit_code,
            .cmdline = if (v.cmdline) |c| try gpa.dupe(u8, c) else null,
        } },
        .osc7 => |v| .{ .osc7 = .{
            .host = try gpa.dupe(u8, v.host),
            .path = try gpa.dupe(u8, v.path),
        } },
        .osc8 => |v| .{ .osc8 = .{
            .id = if (v.id) |s| try gpa.dupe(u8, s) else null,
            .params = try gpa.dupe(u8, v.params),
            .uri = if (v.uri) |s| try gpa.dupe(u8, s) else null,
        } },
        .osc52 => |v| .{ .osc52 = .{
            .selection = try gpa.dupe(u8, v.selection),
            .data = try gpa.dupe(u8, v.data),
            .is_clear = v.is_clear,
        } },
        .osc9_4 => |v| .{ .osc9_4 = v },
        .osc7501 => |v| .{ .osc7501 = .{
            .state = v.state,
            .kind = if (v.kind) |s| try gpa.dupe(u8, s) else null,
            .progress = v.progress,
            .app = if (v.app) |s| try gpa.dupe(u8, s) else null,
            .message = if (v.message) |s| try gpa.dupe(u8, s) else null,
            .id = if (v.id) |s| try gpa.dupe(u8, s) else null,
        } },
        .osc7577 => |v| .{ .osc7577 = .{
            .tool = try gpa.dupe(u8, v.tool),
            .resume_id = try gpa.dupe(u8, v.resume_id),
            .cwd = if (v.cwd) |s| try gpa.dupe(u8, s) else null,
            .authenticated = v.authenticated,
        } },
        .osc7900 => |v| .{ .osc7900 = switch (v) {
            .badge => |b| .{ .badge = .{
                .key = if (b.key) |s| try gpa.dupe(u8, s) else null,
                .value = if (b.value) |s| try gpa.dupe(u8, s) else null,
                .scope = b.scope,
                .style = b.style,
                .clear = b.clear,
            } },
            .region => |r| .{ .region = .{
                .op = r.op,
                .id = try gpa.dupe(u8, r.id),
                .kind = try gpa.dupe(u8, r.kind),
                .title = if (r.title) |s| try gpa.dupe(u8, s) else null,
                .status = r.status,
                .ref_uri = if (r.ref_uri) |s| try gpa.dupe(u8, s) else null,
            } },
            .prompt => |p| blk: {
                const items = try gpa.alloc(osc.osc7900.PromptItem, p.items.len);
                var init_n: usize = 0;
                errdefer {
                    for (items[0..init_n]) |*it| it.deinit(gpa);
                    gpa.free(items);
                }
                for (p.items, 0..) |it, idx| {
                    items[idx] = .{
                        .label = try gpa.dupe(u8, it.label),
                        .send = try gpa.dupe(u8, it.send),
                        .style = it.style,
                        .mode = it.mode,
                    };
                    init_n += 1;
                }
                break :blk .{ .prompt = .{
                    .id = try gpa.dupe(u8, p.id),
                    .clear = p.clear,
                    .input = p.input,
                    .placeholder = if (p.placeholder) |s| try gpa.dupe(u8, s) else null,
                    .submit = try gpa.dupe(u8, p.submit),
                    .items = items,
                } };
            },
            .activity => |a| .{ .activity = .{
                .state = a.state,
                .kind = if (a.kind) |s| try gpa.dupe(u8, s) else null,
                .progress = a.progress,
                .summary = if (a.summary) |s| try gpa.dupe(u8, s) else null,
            } },
            .@"resume" => |r| .{ .@"resume" = .{
                .tool = try gpa.dupe(u8, r.tool),
                .resume_id = try gpa.dupe(u8, r.resume_id),
            } },
            .title => |t| .{ .title = .{
                .title = try gpa.dupe(u8, t.title),
            } },
        } },
        .osc7901 => |v| .{ .osc7901 = blk: {
            const refs = try gpa.alloc(osc.Osc7901Ref, v.refs.len);
            var init_n: usize = 0;
            errdefer {
                for (refs[0..init_n]) |*r| r.deinit(gpa);
                gpa.free(refs);
            }
            for (v.refs, 0..) |r, idx| {
                refs[idx] = .{
                    .uri = try gpa.dupe(u8, r.uri),
                    .mime = if (r.mime) |m| try gpa.dupe(u8, m) else null,
                };
                init_n += 1;
            }
            break :blk .{
                .id = try gpa.dupe(u8, v.id),
                .op = v.op,
                .to = if (v.to) |s| try gpa.dupe(u8, s) else null,
                .body = if (v.body) |s| try gpa.dupe(u8, s) else null,
                .body_ref = if (v.body_ref) |s| try gpa.dupe(u8, s) else null,
                .refs = refs,
                .authenticated = v.authenticated,
            };
        } },
    };
}

fn nowAwakeMs(io: std.Io) u64 {
    const ns = std.Io.Clock.awake.now(io).nanoseconds;
    if (ns <= 0) return 0;
    return @intCast(@divTrunc(ns, std.time.ns_per_ms));
}

fn setCloexec(fd: std.posix.fd_t) void {
    const flags = std.c.fcntl(fd, std.posix.F.GETFD);
    if (flags >= 0) {
        _ = std.c.fcntl(fd, std.posix.F.SETFD, flags | std.posix.FD_CLOEXEC);
    }
}

fn setNonblocking(fd: std.posix.fd_t) void {
    const flags = std.c.fcntl(fd, std.posix.F.GETFL);
    if (flags >= 0) {
        const nonblock_bit: c_int = @intCast(@as(u32, 1) << @bitOffsetOf(std.posix.O, "NONBLOCK"));
        _ = std.c.fcntl(fd, std.posix.F.SETFL, flags | nonblock_bit);
    }
}

fn resolveExecutableZ(
    io: std.Io,
    aa: std.mem.Allocator,
    program: []const u8,
    host_env: []const sandbox.EnvPair,
) ![*:0]const u8 {
    if (std.mem.indexOfScalar(u8, program, '/') != null) {
        return (try aa.dupeSentinel(u8, program, 0)).ptr;
    }

    var path_env: []const u8 = "/usr/local/bin:/usr/bin:/bin:/opt/homebrew/bin";
    for (host_env) |p| {
        if (std.mem.eql(u8, p.key, "PATH") and p.value.len > 0) {
            path_env = p.value;
            break;
        }
    }

    var it = std.mem.splitScalar(u8, path_env, ':');
    while (it.next()) |dir_part| {
        if (dir_part.len == 0) continue;
        const cand = try std.fmt.allocPrintSentinel(aa, "{s}/{s}", .{ dir_part, program }, 0);
        if (std.Io.Dir.cwd().access(io, cand, .{ .execute = true })) |_| {
            return cand.ptr;
        } else |_| {}
    }
    return error.Enoent;
}

fn buildArgvZ(
    aa: std.mem.Allocator,
    program: []const u8,
    args: []const []const u8,
) ![*:null]const ?[*:0]const u8 {
    const arr = try aa.alloc(?[*:0]const u8, args.len + 2);
    arr[0] = (try aa.dupeSentinel(u8, program, 0)).ptr;
    for (args, 0..) |arg, i| {
        if (std.mem.indexOfScalar(u8, arg, 0) != null) return error.Eperm;
        arr[i + 1] = (try aa.dupeSentinel(u8, arg, 0)).ptr;
    }
    arr[args.len + 1] = null;
    return @ptrCast(arr.ptr);
}

fn buildChildEnvZ(
    aa: std.mem.Allocator,
    opts: SpawnPtyOptions,
    tok_7901: []const u8,
    tok_7577: []const u8,
) ![*:null]const ?[*:0]const u8 {
    var sanitized = try sandbox.buildSanitizedEnv(aa, opts.host_env, opts.net_scope, opts.injected_secrets);
    _ = &sanitized;

    var pairs: std.ArrayList(sandbox.EnvPair) = .empty;
    var has_term = false;
    var has_path = false;
    for (sanitized.items) |p| {
        if (std.mem.eql(u8, p.key, "TERM")) has_term = true;
        if (std.mem.eql(u8, p.key, "PATH")) has_path = true;
        try pairs.append(aa, p);
    }
    if (!has_path) try pairs.append(aa, .{ .key = "PATH", .value = "/usr/local/bin:/usr/bin:/bin" });
    if (!has_term) try pairs.append(aa, .{ .key = "TERM", .value = "xterm-256color" });

    for (opts.extra_env) |p| {
        if (std.mem.indexOfScalar(u8, p.key, 0) != null or std.mem.indexOfScalar(u8, p.value, 0) != null) {
            return error.Eperm;
        }
        if (core.secrets.isReservedOrDangerousEnvName(p.key)) return error.Eperm;
        try pairs.append(aa, p);
    }

    const proc_hex = try std.fmt.allocPrint(aa, "{f}", .{opts.instance.proc_id});
    const sess_hex = try std.fmt.allocPrint(aa, "{f}", .{opts.session_id});
    try pairs.append(aa, .{ .key = "OCTOII_PROC_ID", .value = proc_hex });
    try pairs.append(aa, .{ .key = "OCTOII_SESSION_ID", .value = sess_hex });
    try pairs.append(aa, .{ .key = "OSC7901_TOKEN", .value = tok_7901 });
    try pairs.append(aa, .{ .key = "OSC7577_TOKEN", .value = tok_7577 });

    const out = try aa.alloc(?[*:0]const u8, pairs.items.len + 1);
    for (pairs.items, 0..) |p, i| {
        if (std.mem.indexOfScalar(u8, p.key, '=') != null) return error.Eperm;
        const entry = try std.fmt.allocPrintSentinel(aa, "{s}={s}", .{ p.key, p.value }, 0);
        out[i] = entry.ptr;
    }
    out[pairs.items.len] = null;
    return @ptrCast(out.ptr);
}

test "PtyProc runs real /bin/sh with Ghostty-VT, FrameBatcher, resize, signals, and OSC HMAC verification" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    const OscRec = struct {
        mutex: std.Io.Mutex = .init,
        verified_7901: usize = 0,
        all_7901: usize = 0,
        output_bytes: usize = 0,
    };
    var rec: OscRec = .{};

    const hooks: PtyCallbacks = .{
        .ctx = @ptrCast(&rec),
        .on_output = struct {
            fn cb(ctx: ?*anyopaque, _: core.ProcInstance, frame: OutputFrame) void {
                const r: *OscRec = @ptrCast(@alignCast(ctx.?));
                r.mutex.lockUncancelable(std.testing.io);
                defer r.mutex.unlock(std.testing.io);
                r.output_bytes += frame.payload.len;
            }
        }.cb,
        .on_osc = struct {
            fn cb(ctx: ?*anyopaque, _: core.ProcInstance, _: core.SessionId, ev: osc.StreamEvent) void {
                const r: *OscRec = @ptrCast(@alignCast(ctx.?));
                r.mutex.lockUncancelable(std.testing.io);
                defer r.mutex.unlock(std.testing.io);
                if (ev == .osc7901) {
                    r.all_7901 += 1;
                    if (ev.osc7901.authenticated) r.verified_7901 += 1;
                }
            }
        }.cb,
    };

    const proc_id = core.ProcId.fromBytes(@splat(0x11));
    const sess_id = core.SessionId.fromBytes(@splat(0x22));

    var pty = try PtyProc.spawn(io, gpa, .{
        .instance = .{ .proc_id = proc_id, .instance_gen = 1 },
        .session_id = sess_id,
        .program = "/bin/sh",
        .args = &.{"-s"},
        .pty_size = .{ .cols = 80, .rows = 24 },
        .host_env = &.{.{ .key = "OPENAI_API_KEY", .value = "must-strip" }},
        .callbacks = hooks,
    });
    defer pty.deinit();

    // Verify sandbox stripped sensitive host env, emit signed OSC 7901, forged OSC 7901, and OSC 133 C/D
    const tok7901 = pty.osc7901_token;
    const valid_body = "v=1:op=upsert:id=m1:body=b2s";
    const valid_mac = osc.open_osc.computeHmacHex(osc.osc7901.OSC7901_DOMAIN, &tok7901, valid_body);
    const bad_mac: [64]u8 = @splat('0');
    const script = try std.fmt.allocPrint(
        gpa,
        "printf '\\033]133;C\\007pty-ok:%s:\\n\\033]133;D;0\\007' \"$OPENAI_API_KEY\"\n" ++
            "printf '\\033]7901;{s}:t={s}\\007'\n" ++
            "printf '\\033]7901;v=1:op=upsert:id=bad:body=Zm9yZ2Vk:t={s}\\007'\n" ++
            "exit 0\n",
        .{ valid_body, valid_mac, bad_mac },
    );
    defer gpa.free(script);

    try pty.resize(.{ .cols = 100, .rows = 30 });
    try pty.writeInput(script, null);

    const outcome = try pty.waitExit(5_000);
    try std.testing.expect(!outcome.timed_out);
    try std.testing.expectEqual(@as(?i32, 0), outcome.code);

    var snap = try pty.readSnapshot(gpa, true, 50);
    defer snap.deinit();
    try std.testing.expectEqual(@as(u16, 100), snap.snapshot.cols);
    try std.testing.expectEqual(@as(u16, 30), snap.snapshot.rows);
    try std.testing.expect(std.mem.indexOf(u8, snap.snapshot.visible_text, "pty-ok::") != null);
    try std.testing.expect(snap.snapshot.last_command_output != null);
    try std.testing.expect(std.mem.indexOf(u8, snap.snapshot.last_command_output.?, "pty-ok::") != null);
    try std.testing.expectEqual(@as(?i32, 0), snap.snapshot.last_command_exit_code);

    var cp = try pty.buildCheckpoint(gpa);
    defer cp.deinit(gpa);
    const vp_decoded = try cp.decodeViewport(gpa);
    defer gpa.free(vp_decoded);
    try std.testing.expect(vp_decoded.len > 0);

    var gres = try pty.grepScrollback(gpa, core.GrepQuery.literal("pty-ok"));
    defer gres.deinit();
    try std.testing.expect(gres.total_matches >= 1);

    rec.mutex.lockUncancelable(io);
    defer rec.mutex.unlock(io);
    try std.testing.expectEqual(@as(usize, 1), rec.verified_7901);
    try std.testing.expectEqual(@as(usize, 1), rec.all_7901);
    try std.testing.expect(rec.output_bytes > 0);
}

test "PtyProc projects real-time termios ECHO disable/restore flips via on_osc and buildCheckpoint" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    const EchoRec = struct {
        io: std.Io,
        mutex: std.Io.Mutex = .init,
        saw_secret_prompt: bool = false,
        saw_echo_off_cb: bool = false,
        saw_echo_on_cb: bool = false,
    };
    var rec: EchoRec = .{ .io = io };

    const hooks: PtyCallbacks = .{
        .ctx = @ptrCast(&rec),
        .on_output = struct {
            fn cb(ctx: ?*anyopaque, _: core.ProcInstance, frame: OutputFrame) void {
                const r: *EchoRec = @ptrCast(@alignCast(ctx.?));
                const decoded = stream.decodePayload(std.heap.c_allocator, frame.encoding, frame.payload) catch return;
                defer std.heap.c_allocator.free(decoded);
                if (std.mem.indexOf(u8, decoded, "secret_prompt") != null) {
                    r.mutex.lockUncancelable(r.io);
                    r.saw_secret_prompt = true;
                    r.mutex.unlock(r.io);
                }
            }
        }.cb,
        .on_osc = struct {
            fn cb(ctx: ?*anyopaque, _: core.ProcInstance, _: core.SessionId, ev: osc.StreamEvent) void {
                const r: *EchoRec = @ptrCast(@alignCast(ctx.?));
                if (ev == .osc7501) {
                    const v = ev.osc7501;
                    if (v.kind) |k| {
                        if (std.mem.eql(u8, k, "echo")) {
                            r.mutex.lockUncancelable(r.io);
                            defer r.mutex.unlock(r.io);
                            if (v.id) |id| {
                                if (std.mem.eql(u8, id, "off")) r.saw_echo_off_cb = true;
                                if (std.mem.eql(u8, id, "on")) r.saw_echo_on_cb = true;
                            }
                        }
                    }
                }
            }
        }.cb,
    };

    var pty = try PtyProc.spawn(io, gpa, .{
        .instance = .{ .proc_id = core.ProcId.fromBytes(@splat(0x44)), .instance_gen = 1 },
        .session_id = core.SessionId.fromBytes(@splat(0x55)),
        .program = "/bin/sh",
        .args = &.{ "-c", "stty -echo; printf 'secret_prompt\\n'; sleep 0.3; stty echo; printf 'echo_restored\\n'; sleep 0.1" },
        .pty_size = .{ .cols = 80, .rows = 24 },
        .callbacks = hooks,
    });
    defer pty.deinit();

    // Wait until child enters ECHO=false and emits `secret_prompt`
    var observed_echo_false = false;
    var cp_echo_false = true;
    for (0..60) |_| {
        rec.mutex.lockUncancelable(io);
        const prompt_seen = rec.saw_secret_prompt;
        rec.mutex.unlock(io);
        if (prompt_seen and !pty.isEchoEnabled()) {
            observed_echo_false = true;
            var cp = try pty.buildCheckpoint(gpa);
            cp_echo_false = cp.modes.echo;
            cp.deinit(gpa);
            break;
        }
        io.sleep(.{ .nanoseconds = 15 * std.time.ns_per_ms }, .awake) catch {};
    }
    try std.testing.expect(observed_echo_false);
    try std.testing.expect(!cp_echo_false);

    const exit_res = try pty.waitExit(5_000);
    try std.testing.expect(!exit_res.timed_out);
    try std.testing.expectEqual(@as(?i32, 0), exit_res.code);
    try std.testing.expect(pty.isEchoEnabled());

    rec.mutex.lockUncancelable(io);
    defer rec.mutex.unlock(io);
    try std.testing.expect(rec.saw_echo_off_cb);
    try std.testing.expect(rec.saw_echo_on_cb);
}
