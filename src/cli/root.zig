//! RFC-0003 pipeline-friendly `octoii` CLI dispatcher and subcommand modules.

const std = @import("std");
pub const args = @import("args.zig");
pub const attach = @import("attach.zig");
pub const common = @import("common.zig");
pub const daemon_cmd = @import("daemon_cmd.zig");
pub const layout_cmd = @import("layout_cmd.zig");
pub const nodes = @import("nodes.zig");
pub const ops = @import("ops.zig");
pub const osc_cmd = @import("osc_cmd.zig");
pub const services_cmd = @import("services_cmd.zig");

const client = @import("../client/root.zig");
const core = @import("../core/root.zig");
const daemon = @import("../daemon/root.zig");

pub const SCHEMA_VERSION = common.SCHEMA_VERSION;
pub const ExitCode = common.ExitCode;
pub const RunContext = common.RunContext;

pub fn run(ctx: RunContext) u8 {
    defer {
        ctx.stdout.flush() catch {};
        ctx.stderr.flush() catch {};
    }

    const extracted = args.extractGlobalArgs(ctx.arena, ctx.args) catch |err| {
        common.writeError(ctx, false, @errorName(err), "missing value for global flag");
        return ExitCode.denied;
    };
    const globals = extracted.globals;
    const rest = extracted.rest;

    var eff_ctx = ctx;
    if (globals.no_color) {
        eff_ctx.stdout_is_tty = false;
        eff_ctx.stderr_is_tty = false;
    }

    if (globals.version) {
        return cmdVersion(eff_ctx, globals.json);
    }

    if (rest.len == 0) {
        if (globals.help) {
            eff_ctx.stdout.writeAll(args.MAIN_HELP) catch return ExitCode.runtime_error;
            return ExitCode.ok;
        }
        eff_ctx.stderr.writeAll(args.MAIN_HELP) catch return ExitCode.runtime_error;
        return ExitCode.denied;
    }

    const cmd = rest[0];
    const cmd_args = rest[1..];

    if (globals.help) {
        if (args.helpForCommand(cmd)) |txt| {
            eff_ctx.stdout.writeAll(txt) catch return ExitCode.runtime_error;
            return ExitCode.ok;
        }
        common.writeError(eff_ctx, globals.json, "InvalidArgument", "unknown subcommand");
        return ExitCode.denied;
    }

    if (std.mem.eql(u8, cmd, "version")) {
        if (cmd_args.len > 0) {
            common.writeError(eff_ctx, globals.json, "InvalidArgument", "usage: octoii version");
            return ExitCode.denied;
        }
        return cmdVersion(eff_ctx, globals.json);
    }
    if (std.mem.eql(u8, cmd, "help")) {
        if (cmd_args.len == 0) {
            eff_ctx.stdout.writeAll(args.MAIN_HELP) catch return ExitCode.runtime_error;
            return ExitCode.ok;
        }
        if (cmd_args.len == 1) {
            if (args.helpForCommand(cmd_args[0])) |txt| {
                eff_ctx.stdout.writeAll(txt) catch return ExitCode.runtime_error;
                return ExitCode.ok;
            }
        }
        common.writeError(eff_ctx, globals.json, "InvalidArgument", "unknown help topic");
        return ExitCode.denied;
    }
    if (std.mem.eql(u8, cmd, "status")) return osc_cmd.cmdStatus(eff_ctx, globals.json, cmd_args);
    if (std.mem.eql(u8, cmd, "reply")) return osc_cmd.cmdReply(eff_ctx, globals.json, cmd_args);
    if (std.mem.eql(u8, cmd, "shell-init")) return osc_cmd.cmdShellInit(eff_ctx, globals.json, cmd_args);
    if (std.mem.eql(u8, cmd, "home")) return services_cmd.cmdHome(eff_ctx, globals.json, cmd_args);
    if (std.mem.eql(u8, cmd, "exec")) return services_cmd.cmdExec(eff_ctx, globals.json, cmd_args);
    if (std.mem.eql(u8, cmd, "doctor")) {
        return ops.cmdDoctor(eff_ctx, globals.json, globals.sock_override, globals.node_override, cmd_args);
    }

    const sock_path = args.resolveSocketPath(eff_ctx.arena, eff_ctx.env, globals.sock_override) catch |err| {
        const msg = switch (err) {
            error.PathTooLong => "UNIX socket path exceeds OS sun_path limit",
            else => @errorName(err),
        };
        common.writeError(eff_ctx, globals.json, @errorName(err), msg);
        return common.exitCodeForError(err);
    };

    if (std.mem.eql(u8, cmd, "daemon")) {
        return daemon_cmd.cmdDaemon(eff_ctx, globals.json, sock_path, cmd_args);
    }
    if (std.mem.eql(u8, cmd, "ls")) return ops.cmdLs(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "inbox")) return ops.cmdInbox(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "session")) return ops.cmdSession(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "spawn")) return ops.cmdSpawn(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "read")) return ops.cmdRead(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "attach")) return attach.cmdAttach(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "send-keys")) return attach.cmdSendKeys(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "send")) return ops.cmdSend(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "grep")) return layout_cmd.cmdGrep(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "top")) return layout_cmd.cmdTop(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "export")) return layout_cmd.cmdExport(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "tab")) return layout_cmd.cmdTab(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "split")) return layout_cmd.cmdSplit(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "queue")) return ops.cmdQueue(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "wait")) return ops.cmdWait(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "pause")) return ops.cmdPause(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "resume")) return ops.cmdResume(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "stop")) return ops.cmdStop(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "ask")) return ops.cmdAsk(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "artifact")) return ops.cmdArtifact(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "events")) return ops.cmdEvents(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);
    if (std.mem.eql(u8, cmd, "node")) return ops.cmdNode(eff_ctx, globals.json, sock_path, globals.node_override, cmd_args);

    common.writeError(eff_ctx, globals.json, "InvalidArgument", "unknown command; run 'octoii --help'");
    return ExitCode.denied;
}

fn cmdVersion(ctx: RunContext, json: bool) u8 {
    if (json) {
        var js = common.openJsonOk(ctx.stdout) catch return ExitCode.runtime_error;
        js.objectField("version") catch return ExitCode.runtime_error;
        js.write(args.OCTOII_VERSION) catch return ExitCode.runtime_error;
        common.closeJsonLine(&js) catch return ExitCode.runtime_error;
    } else {
        ctx.stdout.print("octoii {s}\n", .{args.OCTOII_VERSION}) catch return ExitCode.runtime_error;
    }
    return ExitCode.ok;
}

test {
    std.testing.refAllDecls(@This());
    std.testing.refAllDecls(args);
    std.testing.refAllDecls(attach);
    std.testing.refAllDecls(common);
    std.testing.refAllDecls(daemon_cmd);
    std.testing.refAllDecls(layout_cmd);
    std.testing.refAllDecls(nodes);
    std.testing.refAllDecls(ops);
    std.testing.refAllDecls(osc_cmd);
    std.testing.refAllDecls(services_cmd);
}

pub fn runCliCapture(
    io: std.Io,
    gpa: std.mem.Allocator,
    env: *const std.process.Environ.Map,
    cli_args: []const []const u8,
    stdin_data: []const u8,
) !struct { code: u8, stdout: []u8, stderr: []u8 } {
    var arena_state = std.heap.ArenaAllocator.init(gpa);
    defer arena_state.deinit();

    var in_r: std.Io.Reader = .fixed(stdin_data);
    var out_w: std.Io.Writer.Allocating = .init(gpa);
    errdefer out_w.deinit();
    var err_w: std.Io.Writer.Allocating = .init(gpa);
    errdefer err_w.deinit();

    const code = run(.{
        .io = io,
        .gpa = gpa,
        .arena = arena_state.allocator(),
        .args = cli_args,
        .env = env,
        .stdin = &in_r,
        .stdout = &out_w.writer,
        .stderr = &err_w.writer,
    });

    return .{
        .code = code,
        .stdout = try out_w.toOwnedSlice(),
        .stderr = try err_w.toOwnedSlice(),
    };
}

test "CLI unit dispatch + end-to-end UDS daemon lifecycle (session, spawn, read, send, wait, queue, ask, inbox, artifact, events, node, doctor)" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var env: std.process.Environ.Map = .init(gpa);
    defer env.deinit();

    // 1. Help & unknown command & doctor offline
    {
        const h = try runCliCapture(io, gpa, &env, &.{"--help"}, "");
        defer gpa.free(h.stdout);
        defer gpa.free(h.stderr);
        try std.testing.expectEqual(@as(u8, 0), h.code);
        try std.testing.expect(std.mem.indexOf(u8, h.stdout, "Usage:") != null);

        const unk = try runCliCapture(io, gpa, &env, &.{"no-such-cmd"}, "");
        defer gpa.free(unk.stdout);
        defer gpa.free(unk.stderr);
        try std.testing.expectEqual(@as(u8, 2), unk.code);
    }

    // Prepare workspace temp dir + bounded UDS socket path
    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "data");
    try tmp.dir.createDirPath(io, "work");

    const data_abs = try tmp.dir.realPathFileAlloc(io, "data", gpa);
    defer gpa.free(data_abs);
    const work_abs = try tmp.dir.realPathFileAlloc(io, "work", gpa);
    defer gpa.free(work_abs);

    var sock_rnd: [8]u8 = undefined;
    io.random(&sock_rnd);
    const sock_hex = std.fmt.bytesToHex(sock_rnd, .lower);
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-cli-{s}.sock", .{sock_hex});
    defer {
        std.Io.Dir.cwd().deleteFile(io, sock_path) catch {};
        gpa.free(sock_path);
    }

    // 2. Launch `octoii daemon` in a background thread with cooperative stop flag
    var stop_flag: std.atomic.Value(bool) = .init(false);
    var daemon_ready: std.atomic.Value(bool) = .init(false);
    var daemon_exit_code: std.atomic.Value(u8) = .init(255);

    const DaemonRunner = struct {
        io: std.Io,
        gpa: std.mem.Allocator,
        sock: []const u8,
        data: []const u8,
        env: *const std.process.Environ.Map,
        stop: *std.atomic.Value(bool),
        ready: *std.atomic.Value(bool),
        exit_out: *std.atomic.Value(u8),

        fn threadMain(self: *@This()) void {
            var arena_state = std.heap.ArenaAllocator.init(self.gpa);
            defer arena_state.deinit();

            var in_r: std.Io.Reader = .fixed("");
            var out_w: std.Io.Writer.Allocating = .init(self.gpa);
            defer out_w.deinit();
            var err_w: std.Io.Writer.Allocating = .init(self.gpa);
            defer err_w.deinit();

            const FlagSink = struct {
                inner: *std.Io.Writer,
                ready: *std.atomic.Value(bool),
                // Note: daemon prints banner then flushes; we check socket readiness on main thread.
            };
            _ = FlagSink;

            const rc = run(.{
                .io = self.io,
                .gpa = self.gpa,
                .arena = arena_state.allocator(),
                .args = &.{
                    "--sock",
                    self.sock,
                    "daemon",
                    "--data-dir",
                    self.data,
                    "--name",
                    "cli-e2e-node",
                    "--guard-ms",
                    "0",
                },
                .env = self.env,
                .stdin = &in_r,
                .stdout = &out_w.writer,
                .stderr = &err_w.writer,
                .daemon_stop_flag = self.stop,
            });
            self.ready.store(true, .release);
            self.exit_out.store(rc, .release);
        }
    };

    var runner: DaemonRunner = .{
        .io = io,
        .gpa = gpa,
        .sock = sock_path,
        .data = data_abs,
        .env = &env,
        .stop = &stop_flag,
        .ready = &daemon_ready,
        .exit_out = &daemon_exit_code,
    };

    const daemon_thread = try std.Thread.spawn(.{}, DaemonRunner.threadMain, .{&runner});
    defer {
        stop_flag.store(true, .release);
        daemon_thread.join();
    }

    // Wait briefly until UDS socket accepts handshake
    var connected = false;
    var tries: usize = 0;
    while (tries < 100) : (tries += 1) {
        if (client.OctoiiClient.connectUnix(io, gpa, sock_path, .{ .connect_timeout_ms = 500 })) |probe_cli| {
            probe_cli.deinit();
            connected = true;
            break;
        } else |_| {}
        if (daemon_ready.load(.acquire)) break;
        try std.Io.sleep(io, .{ .nanoseconds = 20 * std.time.ns_per_ms }, .awake);
    }
    try std.testing.expect(connected);

    // 3. doctor --json
    {
        const res = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "doctor" }, "");
        defer gpa.free(res.stdout);
        defer gpa.free(res.stderr);
        try std.testing.expectEqual(@as(u8, 0), res.code);
        try std.testing.expect(std.mem.indexOf(u8, res.stdout, "\"schema_version\":1") != null);
        try std.testing.expect(std.mem.indexOf(u8, res.stdout, "\"daemon_reachable\":true") != null);
        try std.testing.expect(std.mem.indexOf(u8, res.stdout, "\"node_name\":\"cli-e2e-node\"") != null);
    }

    // 4. session open + ls + archive + reopen
    const sess_id_hex = blk: {
        const res = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "session", "open", "--title", "cli-e2e", "--cwd", work_abs }, "");
        defer gpa.free(res.stdout);
        defer gpa.free(res.stderr);
        try std.testing.expectEqual(@as(u8, 0), res.code);
        var arena_st = std.heap.ArenaAllocator.init(gpa);
        defer arena_st.deinit();
        const Envelope = struct {
            schema_version: u32,
            ok: bool,
            session: struct { session_id: []const u8 },
        };
        const parsed = try std.json.parseFromSliceLeaky(Envelope, arena_st.allocator(), std.mem.trimEnd(u8, res.stdout, "\r\n"), .{ .ignore_unknown_fields = true });
        try std.testing.expectEqual(@as(u32, 1), parsed.schema_version);
        try std.testing.expect(parsed.ok);
        break :blk try gpa.dupe(u8, parsed.session.session_id);
    };
    defer gpa.free(sess_id_hex);

    {
        const arch = try runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "session", "archive", sess_id_hex[0..12] }, "");
        defer gpa.free(arch.stdout);
        defer gpa.free(arch.stderr);
        try std.testing.expectEqual(@as(u8, 0), arch.code);

        const reop = try runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "session", "reopen", sess_id_hex[0..12] }, "");
        defer gpa.free(reop.stdout);
        defer gpa.free(reop.stderr);
        try std.testing.expectEqual(@as(u8, 0), reop.code);
    }

    // 5. spawn --dry-run
    {
        const dry = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "spawn", "--session", sess_id_hex, "--dry-run", "--", "/bin/echo", "hi" }, "");
        defer gpa.free(dry.stdout);
        defer gpa.free(dry.stderr);
        try std.testing.expectEqual(@as(u8, 0), dry.code);
        try std.testing.expect(std.mem.indexOf(u8, dry.stdout, "\"dry_run\":true") != null);
    }

    // 6. spawn real PTY + wait --until cmd-done + wait --until exit + read --grep + --last-cmd
    const proc_inst = blk: {
        const sp = try runCliCapture(io, gpa, &env, &.{
            "--json",
            "--sock",
            sock_path,
            "spawn",
            "--session",
            sess_id_hex,
            "--",
            "/bin/sh",
            "-c",
            "sleep 0.08; printf '\\033]133;C\\007hello-grep-marker\\n\\033]133;D;7\\007'; sleep 0.15",
        }, "");
        defer gpa.free(sp.stdout);
        defer gpa.free(sp.stderr);
        try std.testing.expectEqual(@as(u8, 0), sp.code);
        var arena_st = std.heap.ArenaAllocator.init(gpa);
        defer arena_st.deinit();
        const Res = struct { proc: []const u8 };
        const parsed = try std.json.parseFromSliceLeaky(Res, arena_st.allocator(), std.mem.trimEnd(u8, sp.stdout, "\r\n"), .{ .ignore_unknown_fields = true });
        break :blk try gpa.dupe(u8, parsed.proc);
    };
    defer gpa.free(proc_inst);

    {
        const w_cmd = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "wait", proc_inst[0..12], "--until", "cmd-done", "--timeout-ms", "5000" }, "");
        defer gpa.free(w_cmd.stdout);
        defer gpa.free(w_cmd.stderr);
        try std.testing.expectEqual(@as(u8, 0), w_cmd.code);
        try std.testing.expect(std.mem.indexOf(u8, w_cmd.stdout, "\"exit_code\":7") != null);

        const w_exit = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "wait", proc_inst, "--until", "exit", "--timeout-ms", "5000" }, "");
        defer gpa.free(w_exit.stdout);
        defer gpa.free(w_exit.stderr);
        try std.testing.expectEqual(@as(u8, 0), w_exit.code);

        const rd_grep = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "read", proc_inst, "--grep", "hello-grep-marker" }, "");
        defer gpa.free(rd_grep.stdout);
        defer gpa.free(rd_grep.stderr);
        try std.testing.expectEqual(@as(u8, 0), rd_grep.code);
        try std.testing.expect(std.mem.indexOf(u8, rd_grep.stdout, "hello-grep-marker") != null);

        const rd_lc = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "read", proc_inst, "--last-cmd" }, "");
        defer gpa.free(rd_lc.stdout);
        defer gpa.free(rd_lc.stderr);
        try std.testing.expectEqual(@as(u8, 0), rd_lc.code);
        try std.testing.expect(std.mem.indexOf(u8, rd_lc.stdout, "\"last_command_exit_code\":7") != null);
    }

    // 7. Sleep proc -> pause / resume / wait timeout exit code 2 / stop
    const sleeper_inst = blk: {
        const sp = try runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "spawn", "--session", sess_id_hex, "--", "/bin/sleep", "10" }, "");
        defer gpa.free(sp.stdout);
        defer gpa.free(sp.stderr);
        try std.testing.expectEqual(@as(u8, 0), sp.code);
        break :blk try gpa.dupe(u8, std.mem.trimEnd(u8, sp.stdout, "\r\n"));
    };
    defer gpa.free(sleeper_inst);

    {
        const wt = try runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "wait", sleeper_inst, "--until", "exit", "--timeout-ms", "40" }, "");
        defer gpa.free(wt.stdout);
        defer gpa.free(wt.stderr);
        try std.testing.expectEqual(@as(u8, 2), wt.code);

        const ps = try runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "pause", sleeper_inst }, "");
        defer gpa.free(ps.stdout);
        defer gpa.free(ps.stderr);
        try std.testing.expectEqual(@as(u8, 0), ps.code);

        const rs = try runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "resume", sleeper_inst }, "");
        defer gpa.free(rs.stdout);
        defer gpa.free(rs.stderr);
        try std.testing.expectEqual(@as(u8, 0), rs.code);

        const stp = try runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "stop", sleeper_inst, "--signal", "kill" }, "");
        defer gpa.free(stp.stdout);
        defer gpa.free(stp.stderr);
        try std.testing.expectEqual(@as(u8, 0), stp.code);
    }

    // 8. send (>64 KiB auto-artifact) + queue ls/clear + artifact put/stat/get/ls
    {
        const huge = try gpa.alloc(u8, 70 * 1024);
        defer gpa.free(huge);
        @memset(huge, 'A');

        const target_sess = try std.fmt.allocPrint(gpa, "@{s}", .{sess_id_hex});
        defer gpa.free(target_sess);

        const s_res = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "send", target_sess, "--coalesce" }, huge);
        defer gpa.free(s_res.stdout);
        defer gpa.free(s_res.stderr);
        try std.testing.expectEqual(@as(u8, 0), s_res.code);
        try std.testing.expect(std.mem.indexOf(u8, s_res.stdout, "\"offloaded_artifact\":\"") != null);

        const qls = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "queue", "ls", "--session", sess_id_hex }, "");
        defer gpa.free(qls.stdout);
        defer gpa.free(qls.stderr);
        try std.testing.expectEqual(@as(u8, 0), qls.code);
        try std.testing.expect(std.mem.indexOf(u8, qls.stdout, "[artifact blake3:") != null);

        const qclr = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "queue", "clear", "--session", sess_id_hex }, "");
        defer gpa.free(qclr.stdout);
        defer gpa.free(qclr.stderr);
        try std.testing.expectEqual(@as(u8, 0), qclr.code);

        const aput = try runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "artifact", "put", "--session", sess_id_hex, "--mime", "text/plain", "--name", "note.txt" }, "artifact-body-123");
        defer gpa.free(aput.stdout);
        defer gpa.free(aput.stderr);
        try std.testing.expectEqual(@as(u8, 0), aput.code);
        const art_uri = std.mem.trimEnd(u8, aput.stdout, "\r\n");
        try std.testing.expect(std.mem.startsWith(u8, art_uri, "blake3:"));

        const astat = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "artifact", "stat", "--session", sess_id_hex, art_uri }, "");
        defer gpa.free(astat.stdout);
        defer gpa.free(astat.stderr);
        try std.testing.expectEqual(@as(u8, 0), astat.code);

        const aget = try runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "artifact", "get", "--session", sess_id_hex, art_uri }, "");
        defer gpa.free(aget.stdout);
        defer gpa.free(aget.stderr);
        try std.testing.expectEqual(@as(u8, 0), aget.code);
        try std.testing.expectEqualStrings("artifact-body-123", aget.stdout);

        const als = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "artifact", "ls", "--session", sess_id_hex }, "");
        defer gpa.free(als.stdout);
        defer gpa.free(als.stderr);
        try std.testing.expectEqual(@as(u8, 0), als.code);
    }

    // 9. ask + inbox priority ordering + ask reply
    {
        const sid = try core.SessionId.fromHex(sess_id_hex);
        const ask_id = core.AskId.fromBytes(@splat(0x71));
        const digest: [32]u8 = @splat(0x3a);

        const c = try client.OctoiiClient.connectUnix(io, gpa, sock_path, .{});
        defer c.deinit();
        var opened = try c.askOpen(.{
            .id = ask_id,
            .session_id = sid,
            .kind = .confirm,
            .summary = "Approve CLI deploy?",
            .choices = &.{ "yes", "no" },
            .digest = digest,
            .created_ms = 1_000,
        }, null);
        opened.deinit();

        const ib = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "inbox", "--session", sess_id_hex }, "");
        defer gpa.free(ib.stdout);
        defer gpa.free(ib.stderr);
        try std.testing.expectEqual(@as(u8, 0), ib.code);
        try std.testing.expect(std.mem.indexOf(u8, ib.stdout, "\"category\":\"ask_opened\"") != null);

        const als = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "ask", "ls", "--status", "pending" }, "");
        defer gpa.free(als.stdout);
        defer gpa.free(als.stderr);
        try std.testing.expectEqual(@as(u8, 0), als.code);

        const ask_hex = ask_id.toHex();
        const arep = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "ask", "reply", ask_hex[0..12], "yes" }, "");
        defer gpa.free(arep.stdout);
        defer gpa.free(arep.stderr);
        try std.testing.expectEqual(@as(u8, 0), arep.code);
        try std.testing.expect(std.mem.indexOf(u8, arep.stdout, "\"status\":\"replied\"") != null);
    }

    // 10. events NDJSON + node info/metrics/sync + ls
    {
        const evs = try runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "events", "--count", "2", "--timeout-ms", "5000" }, "");
        defer gpa.free(evs.stdout);
        defer gpa.free(evs.stderr);
        try std.testing.expectEqual(@as(u8, 0), evs.code);
        var line_count: usize = 0;
        var it = std.mem.splitScalar(u8, std.mem.trimEnd(u8, evs.stdout, "\n"), '\n');
        while (it.next()) |line| {
            if (line.len > 0) {
                try std.testing.expect(std.mem.indexOf(u8, line, "\"schema_version\":1") != null);
                line_count += 1;
            }
        }
        try std.testing.expectEqual(@as(usize, 2), line_count);

        const ni = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "node", "info" }, "");
        defer gpa.free(ni.stdout);
        defer gpa.free(ni.stderr);
        try std.testing.expectEqual(@as(u8, 0), ni.code);

        const nm = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "node", "metrics" }, "");
        defer gpa.free(nm.stdout);
        defer gpa.free(nm.stderr);
        try std.testing.expectEqual(@as(u8, 0), nm.code);

        const ns = try runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "node", "sync" }, "");
        defer gpa.free(ns.stdout);
        defer gpa.free(ns.stderr);
        try std.testing.expectEqual(@as(u8, 0), ns.code);

        const ls_res = try runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "ls", "--all" }, "");
        defer gpa.free(ls_res.stdout);
        defer gpa.free(ls_res.stderr);
        try std.testing.expectEqual(@as(u8, 0), ls_res.code);
        try std.testing.expect(std.mem.indexOf(u8, ls_res.stdout, sess_id_hex) != null);
    }

    stop_flag.store(true, .release);
    // Explicitly join via checking ready in brief loop (defer will still safely join once)
    var j_tries: usize = 0;
    while (!daemon_ready.load(.acquire) and j_tries < 100) : (j_tries += 1) {
        try std.Io.sleep(io, .{ .nanoseconds = 10 * std.time.ns_per_ms }, .awake);
    }
    try std.testing.expect(daemon_ready.load(.acquire));
    try std.testing.expectEqual(@as(u8, 0), daemon_exit_code.load(.acquire));
}
