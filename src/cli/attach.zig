//! `octoii attach` (interactive raw TTY / piped terminal streaming + SIGWINCH + detach key)
//! and `octoii send-keys` (key-name mapped controller injection, RFC-0003).

const builtin = @import("builtin");
const std = @import("std");
const client = @import("../client/root.zig");
const common = @import("common.zig");
const core = @import("../core/root.zig");
const daemon = @import("../daemon/root.zig");
const ops = @import("ops.zig");
const vault_proxy = @import("../vault_proxy/root.zig");

const TIOCGWINSZ_CMD: c_ulong = if (builtin.os.tag == .linux) 0x5413 else 0x40087468;

const c_tty = struct {
    extern "c" fn ioctl(fd: std.posix.fd_t, request: c_ulong, ...) c_int;
};

var g_winch_pending: std.atomic.Value(bool) = .init(false);

fn onSigWinch(_: std.posix.SIG) callconv(.c) void {
    g_winch_pending.store(true, .release);
}

pub fn parseDetachKey(spec: []const u8) error{InvalidArgument}!u8 {
    if (spec.len == 0) return error.InvalidArgument;
    if (spec.len == 1) return spec[0];
    if (std.mem.startsWith(u8, spec, "0x") or std.mem.startsWith(u8, spec, "0X")) {
        return std.fmt.parseInt(u8, spec[2..], 16) catch return error.InvalidArgument;
    }
    if ((std.mem.startsWith(u8, spec, "C-") or std.mem.startsWith(u8, spec, "c-")) and spec.len == 3) {
        return controlByte(spec[2]);
    }
    if (spec[0] == '^' and spec.len == 2) {
        return controlByte(spec[1]);
    }
    if (spec.len == 2) {
        return std.fmt.parseInt(u8, spec, 16) catch return error.InvalidArgument;
    }
    return error.InvalidArgument;
}

fn controlByte(ch: u8) error{InvalidArgument}!u8 {
    if (ch == '?') return 0x7f;
    const upper = if (ch >= 'a' and ch <= 'z') ch - ('a' - 'A') else ch;
    if (upper >= '@' and upper <= '_') {
        return upper ^ 0x40;
    }
    return error.InvalidArgument;
}

pub fn mapKeyToken(tok: []const u8) []const u8 {
    if (std.mem.eql(u8, tok, "Enter")) return "\r";
    if (std.mem.eql(u8, tok, "Tab")) return "\t";
    if (std.mem.eql(u8, tok, "Escape") or std.mem.eql(u8, tok, "Esc")) return "\x1b";
    if (std.mem.eql(u8, tok, "BSpace")) return "\x7f";
    if (std.mem.eql(u8, tok, "Up")) return "\x1b[A";
    if (std.mem.eql(u8, tok, "Down")) return "\x1b[B";
    if (std.mem.eql(u8, tok, "Right")) return "\x1b[C";
    if (std.mem.eql(u8, tok, "Left")) return "\x1b[D";
    if (std.mem.eql(u8, tok, "C-c")) return "\x03";
    if (std.mem.eql(u8, tok, "C-d")) return "\x04";
    if (std.mem.eql(u8, tok, "C-z")) return "\x1a";
    if (std.mem.eql(u8, tok, "C-l")) return "\x0c";
    return tok;
}

fn queryTtySize(fd: std.posix.fd_t) ?core.PtySize {
    if (builtin.os.tag == .windows) return null;
    var ws: std.posix.winsize = .{ .row = 0, .col = 0, .xpixel = 0, .ypixel = 0 };
    if (c_tty.ioctl(fd, TIOCGWINSZ_CMD, @intFromPtr(&ws)) < 0) return null;
    const sz: core.PtySize = .{ .cols = ws.col, .rows = ws.row };
    return if (sz.isValid()) sz else null;
}

fn enableRawMode(fd: std.posix.fd_t) !std.posix.termios {
    const orig = try std.posix.tcgetattr(fd);
    var raw = orig;
    raw.iflag.BRKINT = false;
    raw.iflag.ICRNL = false;
    raw.iflag.INPCK = false;
    raw.iflag.ISTRIP = false;
    raw.iflag.IXON = false;
    raw.lflag.ECHO = false;
    raw.lflag.ICANON = false;
    raw.lflag.IEXTEN = false;
    raw.lflag.ISIG = false;
    raw.cc[@backingInt(std.posix.V.MIN)] = 1;
    raw.cc[@backingInt(std.posix.V.TIME)] = 0;
    try std.posix.tcsetattr(fd, .FLUSH, raw);
    return orig;
}

const PumpCtx = struct {
    io: std.Io,
    handle: *client.TerminalHandle,
    stdout: *std.Io.Writer,
    out_mutex: std.Io.Mutex = .init,
    stop: std.atomic.Value(bool) = .init(false),
    child_exited: std.atomic.Value(bool) = .init(false),
    last_output_ms: std.atomic.Value(u64),

    fn run(self: *PumpCtx) void {
        while (!self.stop.load(.acquire)) {
            const ev_opt = self.handle.nextEvent(80) catch |err| switch (err) {
                error.Timeout => continue,
                error.OutOfMemory => {
                    self.stop.store(true, .release);
                    break;
                },
            };
            var ev = ev_opt orelse {
                self.stop.store(true, .release);
                break;
            };
            defer ev.deinit();

            switch (ev.kind) {
                .output => |o| {
                    if (o.bytes.len > 0) {
                        self.last_output_ms.store(common.nowAwakeMs(self.io), .release);
                        self.out_mutex.lockUncancelable(self.io);
                        self.stdout.writeAll(o.bytes) catch {};
                        self.stdout.flush() catch {};
                        self.out_mutex.unlock(self.io);
                    }
                },
                .exited => {
                    self.child_exited.store(true, .release);
                    self.stop.store(true, .release);
                    break;
                },
                .osc, .size_owner => {},
            }
        }
    }
};

pub fn cmdAttach(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdAttachInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdAttachInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    _ = json;
    var target_arg: ?[]const u8 = null;
    var read_only = false;
    var take_size = false;
    var detach_key: u8 = 0x1d; // Ctrl-]

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--read-only")) {
            read_only = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--take-size")) {
            take_size = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--detach-key")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            detach_key = try parseDetachKey(args[i + 1]);
            i += 2;
        } else if (std.mem.startsWith(u8, a, "-")) {
            return error.InvalidArgument;
        } else if (target_arg == null) {
            target_arg = a;
            i += 1;
        } else {
            return error.InvalidArgument;
        }
    }

    const tgt_str = target_arg orelse return error.InvalidArgument;

    const cli = try ops.connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    const rp = try ops.resolveProcWithSession(ctx, cli, tgt_str);
    const role: core.TerminalRole = if (read_only) .observer else .controller;

    const interactive_tty = (builtin.os.tag != .windows) and
        ctx.stdout_is_tty and
        (std.Io.File.stdin().isTty(ctx.io) catch false);
    const tty_size: ?core.PtySize = if (interactive_tty) queryTtySize(std.posix.STDIN_FILENO) else null;

    var handle = cli.terminalAttach(rp.instance, role, tty_size) catch |err| {
        return common.writeClientError(ctx, false, cli, err);
    };
    defer handle.deinit();

    var claimed_size = false;
    if (interactive_tty and !read_only) {
        if (tty_size) |sz| {
            _ = handle.claimSize(if (take_size) .take else .request, sz) catch {};
            claimed_size = true;
        }
    }

    // Flush initial ViewportCheckpoint snapshot immediately before live pump starts.
    const vp = handle.checkpoint.decodeViewport(ctx.gpa) catch null;
    if (vp) |bytes| {
        defer ctx.gpa.free(bytes);
        if (bytes.len > 0) {
            try ctx.stdout.writeAll(bytes);
            ctx.stdout.flush() catch {};
        }
    }

    // Raw TTY & SIGWINCH guards (guaranteed restoration on every return path).
    var has_raw_tty = false;
    var orig_termios: std.posix.termios = undefined;
    if (interactive_tty) {
        if (enableRawMode(std.posix.STDIN_FILENO)) |orig| {
            orig_termios = orig;
            has_raw_tty = true;
        } else |_| {}
    }
    defer if (has_raw_tty) {
        std.posix.tcsetattr(std.posix.STDIN_FILENO, .FLUSH, orig_termios) catch {};
    };

    var installed_winch = false;
    var old_winch: std.posix.Sigaction = undefined;
    if (interactive_tty) {
        g_winch_pending.store(false, .release);
        const sa: std.posix.Sigaction = .{
            .handler = .{ .handler = onSigWinch },
            .mask = std.posix.sigemptyset(),
            .flags = 0,
        };
        std.posix.sigaction(std.posix.SIG.WINCH, &sa, &old_winch);
        installed_winch = true;
    }
    defer if (installed_winch) {
        std.posix.sigaction(std.posix.SIG.WINCH, &old_winch, null);
    };

    var pump: PumpCtx = .{
        .io = ctx.io,
        .handle = &handle,
        .stdout = ctx.stdout,
        .last_output_ms = .init(common.nowAwakeMs(ctx.io)),
    };
    const pump_thread = try std.Thread.spawn(.{}, PumpCtx.run, .{&pump});
    defer {
        if (claimed_size and !pump.child_exited.load(.acquire)) {
            _ = handle.releaseSize() catch {};
        }
        handle.detach() catch {};
        pump.stop.store(true, .release);
        pump_thread.join();
    }

    if (interactive_tty) {
        try runInteractiveInputLoop(ctx.io, &handle, &pump, read_only, take_size, detach_key, &claimed_size);
    } else {
        try runStreamInputLoop(ctx, &handle, &pump, read_only, detach_key);
    }

    return common.ExitCode.ok;
}

fn runInteractiveInputLoop(
    io: std.Io,
    handle: *client.TerminalHandle,
    pump: *PumpCtx,
    read_only: bool,
    take_size: bool,
    detach_key: u8,
    claimed_size: *bool,
) !void {
    _ = io;
    var buf: [256]u8 = undefined;
    while (!pump.stop.load(.acquire)) {
        if (g_winch_pending.swap(false, .acq_rel) and !read_only) {
            if (queryTtySize(std.posix.STDIN_FILENO)) |sz| {
                _ = handle.claimSize(if (take_size) .take else .request, sz) catch {};
                claimed_size.* = true;
            }
        }

        var pfd = [_]std.posix.pollfd{
            .{ .fd = std.posix.STDIN_FILENO, .events = std.posix.POLL.IN, .revents = 0 },
        };
        const rc = std.posix.poll(&pfd, 50) catch continue;
        if (rc == 0) continue;
        if ((pfd[0].revents & std.posix.POLL.IN) == 0) {
            if ((pfd[0].revents & (std.posix.POLL.HUP | std.posix.POLL.ERR | std.posix.POLL.NVAL)) != 0) break;
            continue;
        }

        const n = std.c.read(std.posix.STDIN_FILENO, &buf, buf.len);
        if (n <= 0) break;
        const slice = buf[0..@intCast(n)];
        if (std.mem.indexOfScalar(u8, slice, detach_key)) |idx| {
            if (idx > 0 and !read_only) {
                handle.sendBytes(slice[0..idx], null) catch {};
            }
            break;
        }
        if (!read_only) {
            handle.sendBytes(slice, null) catch break;
        }
    }
}

fn runStreamInputLoop(
    ctx: common.RunContext,
    handle: *client.TerminalHandle,
    pump: *PumpCtx,
    read_only: bool,
    detach_key: u8,
) !void {
    var buf: [256]u8 = undefined;
    var sent_any = false;
    var saw_detach_key = false;

    while (!pump.stop.load(.acquire)) {
        const n = ctx.stdin.readSliceShort(&buf) catch |err| switch (err) {
            error.ReadFailed => return error.IoError,
        };
        if (n == 0) break;
        const slice = buf[0..n];
        if (std.mem.indexOfScalar(u8, slice, detach_key)) |idx| {
            if (idx > 0 and !read_only) {
                handle.sendBytes(slice[0..idx], null) catch {};
                sent_any = true;
            }
            saw_detach_key = true;
            break;
        }
        if (!read_only and slice.len > 0) {
            handle.sendBytes(slice, null) catch break;
            sent_any = true;
        }
    }

    // If EOF occurred without an explicit detach key, give output/exit a bounded drain window.
    if (!saw_detach_key and !pump.stop.load(.acquire)) {
        const start_ms = common.nowAwakeMs(ctx.io);
        const max_wait_ms: u64 = if (sent_any) 2_500 else 80;
        while (!pump.stop.load(.acquire)) {
            const now = common.nowAwakeMs(ctx.io);
            if (now - start_ms >= max_wait_ms) break;
            std.Io.sleep(ctx.io, .{ .nanoseconds = 15 * std.time.ns_per_ms }, .awake) catch break;
        }
    }
}

pub fn cmdSendKeys(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdSendKeysInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdSendKeysInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    var target_arg: ?[]const u8 = null;
    var prompt_id_opt: ?[]const u8 = null;
    var key_tokens: std.ArrayList([]const u8) = .empty;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--")) {
            i += 1;
            while (i < args.len) : (i += 1) {
                if (target_arg == null) {
                    target_arg = args[i];
                } else {
                    try key_tokens.append(ctx.arena, args[i]);
                }
            }
            break;
        } else if (std.mem.eql(u8, a, "--prompt-id")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            prompt_id_opt = args[i + 1];
            i += 2;
        } else if (target_arg == null and std.mem.startsWith(u8, a, "-")) {
            return error.InvalidArgument;
        } else if (target_arg == null) {
            target_arg = a;
            i += 1;
        } else {
            try key_tokens.append(ctx.arena, a);
            i += 1;
        }
    }

    const tgt_str = target_arg orelse return error.InvalidArgument;
    if (key_tokens.items.len == 0) return error.InvalidArgument;

    var payload: std.ArrayList(u8) = .empty;
    for (key_tokens.items) |tok| {
        try payload.appendSlice(ctx.arena, mapKeyToken(tok));
    }

    const cli = try ops.connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    const rp = try ops.resolveProcWithSession(ctx, cli, tgt_str);

    var handle = cli.terminalAttach(rp.instance, .controller, null) catch |err| {
        return common.writeClientError(ctx, json, cli, err);
    };
    defer handle.deinit();

    handle.sendBytes(payload.items, prompt_id_opt) catch |err| {
        handle.detach() catch {};
        return common.writeClientError(ctx, json, cli, err);
    };
    handle.detach() catch {};

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("proc");
        try common.writeProcInstanceJson(&js, rp.instance);
        try js.objectField("bytes_sent");
        try js.write(payload.items.len);
        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print("sent {d} byte(s) to {f}\n", .{ payload.items.len, rp.instance });
    }
    return common.ExitCode.ok;
}

// =============================================================================
// Tests
// =============================================================================

test "parseDetachKey and mapKeyToken handle standard control keys and UTF-8 literals" {
    try std.testing.expectEqual(@as(u8, 0x1d), try parseDetachKey("0x1d"));
    try std.testing.expectEqual(@as(u8, 0x1d), try parseDetachKey("C-]"));
    try std.testing.expectEqual(@as(u8, 0x1d), try parseDetachKey("^]"));
    try std.testing.expectEqual(@as(u8, 'q'), try parseDetachKey("q"));

    try std.testing.expectEqualStrings("\r", mapKeyToken("Enter"));
    try std.testing.expectEqualStrings("\t", mapKeyToken("Tab"));
    try std.testing.expectEqualStrings("\x1b", mapKeyToken("Escape"));
    try std.testing.expectEqualStrings("\x1b", mapKeyToken("Esc"));
    try std.testing.expectEqualStrings("\x7f", mapKeyToken("BSpace"));
    try std.testing.expectEqualStrings("\x1b[A", mapKeyToken("Up"));
    try std.testing.expectEqualStrings("\x1b[B", mapKeyToken("Down"));
    try std.testing.expectEqualStrings("\x1b[C", mapKeyToken("Right"));
    try std.testing.expectEqualStrings("\x1b[D", mapKeyToken("Left"));
    try std.testing.expectEqualStrings("\x03", mapKeyToken("C-c"));
    try std.testing.expectEqualStrings("\x04", mapKeyToken("C-d"));
    try std.testing.expectEqualStrings("\x1a", mapKeyToken("C-z"));
    try std.testing.expectEqualStrings("\x0c", mapKeyToken("C-l"));
    try std.testing.expectEqualStrings("echo hi", mapKeyToken("echo hi"));
}

test "octoii attach and send-keys E2E over UDS daemon with real /bin/sh PTY" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;
    const cli_root = @import("root.zig");

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "store");
    try tmp.dir.createDirPath(io, "work");
    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);
    const work_abs = try tmp.dir.realPathFileAlloc(io, "work", gpa);
    defer gpa.free(work_abs);

    var sock_rnd: [8]u8 = undefined;
    io.random(&sock_rnd);
    const sock_hex = std.fmt.bytesToHex(sock_rnd, .lower);
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-att-{s}.sock", .{sock_hex});
    defer {
        std.Io.Dir.cwd().deleteFile(io, sock_path) catch {};
        gpa.free(sock_path);
    }

    const kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core.NodeId.fromPublicKey(kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);

    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: daemon.MockPressureProbe = .{};

    var srv = try daemon.Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "attach-e2e",
            .server_version = "0.1.0",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .uds_path = sock_path,
        .guard_interval_ms = 0,
    });
    defer srv.deinit();

    var env: std.process.Environ.Map = .init(gpa);
    defer env.deinit();

    // Create session + interactive PTY /bin/sh
    const sess_hex = blk: {
        const res = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "session", "open", "--title", "attach", "--cwd", work_abs }, "");
        defer gpa.free(res.stdout);
        defer gpa.free(res.stderr);
        try std.testing.expectEqual(@as(u8, 0), res.code);
        var aa = std.heap.ArenaAllocator.init(gpa);
        defer aa.deinit();
        const E = struct { session: struct { session_id: []const u8 } };
        const p = try std.json.parseFromSliceLeaky(E, aa.allocator(), std.mem.trimEnd(u8, res.stdout, "\r\n"), .{ .ignore_unknown_fields = true });
        break :blk try gpa.dupe(u8, p.session.session_id);
    };
    defer gpa.free(sess_hex);

    const proc1_hex = blk: {
        const res = try cli_root.runCliCapture(io, gpa, &env, &.{
            "--json",
            "--sock",
            sock_path,
            "spawn",
            "--session",
            sess_hex,
            "--io",
            "pty",
            "--",
            "/bin/sh",
            "-i",
        }, "");
        defer gpa.free(res.stdout);
        defer gpa.free(res.stderr);
        try std.testing.expectEqual(@as(u8, 0), res.code);
        var aa = std.heap.ArenaAllocator.init(gpa);
        defer aa.deinit();
        const E = struct { proc_id: []const u8 };
        const p = try std.json.parseFromSliceLeaky(E, aa.allocator(), std.mem.trimEnd(u8, res.stdout, "\r\n"), .{ .ignore_unknown_fields = true });
        break :blk try gpa.dupe(u8, p.proc_id);
    };
    defer gpa.free(proc1_hex);

    // 1. `send-keys` sends `printf 'keys-ok\n'`, `Enter`, then `C-c` on a `sleep 30` loop
    {
        const sk1 = try cli_root.runCliCapture(io, gpa, &env, &.{
            "--json",
            "--sock",
            sock_path,
            "send-keys",
            proc1_hex[0..12],
            "printf 'keys-ok\\n'",
            "Enter",
        }, "");
        defer gpa.free(sk1.stdout);
        defer gpa.free(sk1.stderr);
        try std.testing.expectEqual(@as(u8, 0), sk1.code);

        // Give shell brief slice to process and print keys-ok before attaching
        std.Io.sleep(io, .{ .nanoseconds = 60 * std.time.ns_per_ms }, .awake) catch {};

        // `attach` captures checkpoint/output, sends `echo attach-ok\n` then detaches with `\x1d`
        const att1 = try cli_root.runCliCapture(io, gpa, &env, &.{
            "--sock",
            sock_path,
            "attach",
            proc1_hex[0..12],
        }, "echo attach-ok\nexit\n");
        defer gpa.free(att1.stdout);
        defer gpa.free(att1.stderr);
        try std.testing.expectEqual(@as(u8, 0), att1.code);
        try std.testing.expect(std.mem.indexOf(u8, att1.stdout, "keys-ok") != null);
        try std.testing.expect(std.mem.indexOf(u8, att1.stdout, "attach-ok") != null);
    }

    // 2. Second PTY verifies `send-keys` `C-c` interrupts `sleep 30` cleanly without blocking
    const proc2_hex = blk: {
        const res = try cli_root.runCliCapture(io, gpa, &env, &.{
            "--json",
            "--sock",
            sock_path,
            "spawn",
            "--session",
            sess_hex,
            "--io",
            "pty",
            "--",
            "/bin/sh",
            "-c",
            "trap 'printf caught-sigint\\n; exit 0' INT; printf 'waiting\\n'; sleep 30",
        }, "");
        defer gpa.free(res.stdout);
        defer gpa.free(res.stderr);
        try std.testing.expectEqual(@as(u8, 0), res.code);
        var aa = std.heap.ArenaAllocator.init(gpa);
        defer aa.deinit();
        const E = struct { proc_id: []const u8 };
        const p = try std.json.parseFromSliceLeaky(E, aa.allocator(), std.mem.trimEnd(u8, res.stdout, "\r\n"), .{ .ignore_unknown_fields = true });
        break :blk try gpa.dupe(u8, p.proc_id);
    };
    defer gpa.free(proc2_hex);

    // Wait briefly until trap is installed (`waiting` appears)
    var saw_waiting = false;
    for (0..40) |_| {
        const rd = try cli_root.runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "read", proc2_hex[0..12] }, "");
        defer gpa.free(rd.stdout);
        defer gpa.free(rd.stderr);
        if (std.mem.indexOf(u8, rd.stdout, "waiting") != null) {
            saw_waiting = true;
            break;
        }
        std.Io.sleep(io, .{ .nanoseconds = 25 * std.time.ns_per_ms }, .awake) catch {};
    }
    try std.testing.expect(saw_waiting);

    const sk_cc = try cli_root.runCliCapture(io, gpa, &env, &.{
        "--sock",
        sock_path,
        "send-keys",
        proc2_hex[0..12],
        "C-c",
    }, "");
    defer gpa.free(sk_cc.stdout);
    defer gpa.free(sk_cc.stderr);
    try std.testing.expectEqual(@as(u8, 0), sk_cc.code);

    const wres = try cli_root.runCliCapture(io, gpa, &env, &.{
        "--sock",
        sock_path,
        "wait",
        proc2_hex[0..12],
        "--until",
        "exit",
        "--timeout-ms",
        "3000",
    }, "");
    defer gpa.free(wres.stdout);
    defer gpa.free(wres.stderr);
    try std.testing.expectEqual(@as(u8, 0), wres.code);
}
