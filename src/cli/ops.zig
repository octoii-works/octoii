//! Stateful RFC-0002 / RFC-0003 CLI operational commands over `OctoiiClient` (`octoii/v1`).

const std = @import("std");
const builtin = @import("builtin");
const args_mod = @import("args.zig");
const client = @import("../client/root.zig");
const common = @import("common.zig");
const core = @import("../core/root.zig");
const daemon_uds = @import("../daemon/uds.zig");
const nodes = @import("nodes.zig");
const osc = @import("../osc/root.zig");
const protocol = @import("../protocol/root.zig");
const sandbox = @import("../sandbox/root.zig");
const storage = @import("../storage/root.zig");
const tunnel = @import("../tunnel/tunnel.zig");

const ResolvedProc = struct {
    instance: core.ProcInstance,
    session_id: core.SessionId,
};

pub fn connectClient(
    ctx: common.RunContext,
    sock_path: []const u8,
    node_override: ?[]const u8,
) !*client.OctoiiClient {
    const opts: client.ConnectOptions = .{
        .client_name = "octoii-cli",
        .client_version = args_mod.OCTOII_VERSION,
    };
    if (node_override) |node| {
        if (node.len == 0) return error.InvalidArgument;
        if (node[0] == '{') {
            return try client.OctoiiClient.connectQuic(ctx.io, ctx.gpa, node, opts);
        }
        if (std.mem.startsWith(u8, node, "/")) {
            return try client.OctoiiClient.connectUnix(ctx.io, ctx.gpa, node, opts);
        }
        if (std.mem.eql(u8, node, "local")) {
            return try client.OctoiiClient.connectUnix(ctx.io, ctx.gpa, sock_path, opts);
        }
        return try nodes.connectAliasQuic(ctx, node);
    }
    return try client.OctoiiClient.connectUnix(ctx.io, ctx.gpa, sock_path, opts);
}

fn isLowerHexPrefix(s: []const u8, max_len: usize) bool {
    if (s.len == 0 or s.len > max_len) return false;
    for (s) |ch| {
        const ok = (ch >= '0' and ch <= '9') or (ch >= 'a' and ch <= 'f');
        if (!ok) return false;
    }
    return true;
}

pub fn resolveSessionId(
    ctx: common.RunContext,
    cli: *client.OctoiiClient,
    raw_opt: ?[]const u8,
) !core.SessionId {
    var cand_opt = raw_opt orelse common.resolveSessionEnv(ctx.env);
    if (cand_opt) |cand| {
        if (std.mem.eql(u8, cand, "self") or std.mem.eql(u8, cand, "current")) {
            cand_opt = common.resolveSessionEnv(ctx.env) orelse return error.MissingSession;
        }
    }

    if (cand_opt) |cand_raw| {
        const cand = if (std.mem.startsWith(u8, cand_raw, "@")) cand_raw[1..] else cand_raw;
        if (!isLowerHexPrefix(cand, core.SessionId.hex_len)) return error.InvalidHex;
        if (cand.len == core.SessionId.hex_len) {
            return try core.SessionId.fromHex(cand);
        }
        var res = try cli.sessionList(true, false);
        defer res.deinit();

        var match: ?core.SessionId = null;
        for (res.value) |s| {
            const hex = s.id.toHex();
            if (std.mem.startsWith(u8, &hex, cand)) {
                if (match != null) return error.AmbiguousTarget;
                match = s.id;
            }
        }
        return match orelse error.Enoent;
    }

    var active = try cli.sessionList(false, false);
    defer active.deinit();
    if (active.value.len == 1) return active.value[0].id;
    if (active.value.len == 0) return error.Enoent;
    return error.AmbiguousTarget;
}

pub fn resolveProcWithSession(
    ctx: common.RunContext,
    cli: *client.OctoiiClient,
    raw: []const u8,
) !ResolvedProc {
    if (raw.len == 0) return error.InvalidArgument;

    const eff_raw = if (std.mem.eql(u8, raw, "self"))
        (common.resolveProcEnv(ctx.env) orelse return error.InvalidArgument)
    else
        raw;

    var sess_filter: ?core.SessionId = null;
    var proc_spec = eff_raw;
    if (std.mem.indexOfScalar(u8, eff_raw, '/')) |slash| {
        const sess_part = eff_raw[0..slash];
        proc_spec = eff_raw[slash + 1 ..];
        if (sess_part.len == 0 or proc_spec.len == 0) return error.InvalidArgument;
        sess_filter = try resolveSessionId(ctx, cli, sess_part);
    }

    var proc_hex_prefix = proc_spec;
    var gen_opt: ?u64 = null;
    if (std.mem.indexOfScalar(u8, proc_spec, '#')) |hash| {
        proc_hex_prefix = proc_spec[0..hash];
        gen_opt = try args_mod.parseU64Arg(proc_spec[hash + 1 ..]);
    }
    if (!isLowerHexPrefix(proc_hex_prefix, core.ProcId.hex_len)) return error.InvalidHex;

    var list_res = try cli.procList(sess_filter, true);
    defer list_res.deinit();

    var found: ?ResolvedProc = null;
    for (list_res.value) |p| {
        const hex = p.instance.proc_id.toHex();
        if (!std.mem.startsWith(u8, &hex, proc_hex_prefix)) continue;
        if (gen_opt) |g| {
            if (p.instance.instance_gen != g) continue;
        }
        if (found != null) return error.AmbiguousTarget;
        found = .{ .instance = p.instance, .session_id = p.session_id };
    }
    return found orelse error.Enoent;
}

fn resolveQueueItemId(
    cli: *client.OctoiiClient,
    session_id: core.SessionId,
    raw: []const u8,
) !core.QueueItemId {
    if (!isLowerHexPrefix(raw, core.QueueItemId.hex_len)) return error.InvalidHex;
    if (raw.len == core.QueueItemId.hex_len) return try core.QueueItemId.fromHex(raw);

    var res = try cli.queueList(.{ .session_id = session_id });
    defer res.deinit();
    var match: ?core.QueueItemId = null;
    for (res.value) |q| {
        const hex = q.id.toHex();
        if (std.mem.startsWith(u8, &hex, raw)) {
            if (match != null) return error.AmbiguousTarget;
            match = q.id;
        }
    }
    return match orelse error.Enoent;
}

fn canonicalizeCwd(
    io: std.Io,
    arena: std.mem.Allocator,
    raw_cwd: []const u8,
) ![]u8 {
    const m = try sandbox.verifyMountDir(io, arena, raw_cwd, .read_only);
    return try arena.dupe(u8, m.path);
}

fn lifecycleLabel(arena: std.mem.Allocator, lc: protocol.ProcLifecycle) ![]const u8 {
    return switch (lc) {
        .starting => "starting",
        .running => "running",
        .lost => "lost",
        .exited => |ex| if (ex.code) |c|
            try std.fmt.allocPrint(arena, "exited({d})", .{c})
        else
            try std.fmt.allocPrint(arena, "exited({s})", .{@tagName(ex.reason)}),
    };
}

fn activityLabel(arena: std.mem.Allocator, act: core.ProcActivity) ![]const u8 {
    return switch (act) {
        .idle => "idle",
        .done => "done",
        .working => |w| if (w.progress) |p|
            try std.fmt.allocPrint(arena, "working({d}%)", .{p})
        else
            "working",
        .blocked => |b| try std.fmt.allocPrint(arena, "blocked({s}: {s})", .{ b.kind.asStr(), b.summary }),
        .@"error" => |e| try std.fmt.allocPrint(arena, "error({s})", .{e.summary}),
    };
}

// =============================================================================
// 1. doctor
// =============================================================================

pub fn cmdDoctor(
    ctx: common.RunContext,
    json: bool,
    sock_override: ?[]const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    if (args.len > 0) {
        common.writeError(ctx, json, "InvalidArgument", "usage: octoii doctor [--json]");
        return common.ExitCode.denied;
    }

    var sock_valid = true;
    var sock_err_name: ?[]const u8 = null;
    const sock_path = args_mod.resolveSocketPath(ctx.arena, ctx.env, sock_override) catch |err| blk: {
        sock_valid = false;
        sock_err_name = @errorName(err);
        break :blk "";
    };

    const data_dir = args_mod.resolveDataDir(ctx.arena, ctx.env, null) catch "";
    var data_dir_exists = false;
    if (data_dir.len > 0) {
        if (std.Io.Dir.cwd().openDir(ctx.io, data_dir, .{})) |dir_val| {
            var d = dir_val;
            d.close(ctx.io);
            data_dir_exists = true;
        } else |_| {}
    }

    var daemon_reachable = false;
    var daemon_error: ?[]const u8 = null;
    var node_name: ?[]const u8 = null;
    var node_id_hex: ?[]const u8 = null;
    var server_version: ?[]const u8 = null;
    var tunnel_path: ?[]const u8 = null;
    var tunnel_rtt_ms: ?u32 = null;
    var ping_ms: ?u64 = null;

    if (sock_valid) {
        if (connectClient(ctx, sock_path, node_override)) |cli| {
            defer cli.deinit();
            daemon_reachable = true;
            if (cli.ping(2_000)) |ms| {
                ping_ms = ms;
            } else |_| {}
            if (cli.nodeInfo()) |info_res_val| {
                var info_res = info_res_val;
                defer info_res.deinit();
                node_name = ctx.arena.dupe(u8, info_res.value.name) catch null;
                const hex = info_res.value.node_id.toHex();
                node_id_hex = ctx.arena.dupe(u8, &hex) catch null;
                server_version = ctx.arena.dupe(u8, info_res.value.version) catch null;
            } else |_| {}
            if (cli.nodeMetrics()) |m_res_val| {
                var m_res = m_res_val;
                defer m_res.deinit();
                tunnel_path = @tagName(m_res.value.tunnel_path);
                tunnel_rtt_ms = m_res.value.tunnel_rtt_ms;
            } else |_| {}
        } else |err| {
            daemon_error = @errorName(err);
        }
    } else {
        daemon_error = sock_err_name;
    }

    const sandbox_backend: []const u8 = switch (builtin.os.tag) {
        .macos => "seatbelt",
        .linux => "landlock",
        else => "unsupported",
    };
    var sandbox_available = false;
    switch (builtin.os.tag) {
        .macos => {
            if (std.Io.Dir.cwd().openFile(ctx.io, "/usr/bin/sandbox-exec", .{})) |f_val| {
                f_val.close(ctx.io);
                sandbox_available = true;
            } else |_| {}
        },
        .linux => {
            sandbox_available = true;
        },
        else => {},
    }

    const has_octoii_sock = common.getEnvNonEmpty(ctx.env, "OCTOII_SOCK") != null;
    const has_octoii_session = common.resolveSessionEnv(ctx.env) != null;
    const has_octoii_proc = common.resolveProcEnv(ctx.env) != null;
    const has_osc7901_token = common.getEnvNonEmpty(ctx.env, "OSC7901_TOKEN") != null;
    const has_osc7577_token = common.getEnvNonEmpty(ctx.env, "OSC7577_TOKEN") != null;

    if (json) {
        var js = common.openJsonOk(ctx.stdout) catch return common.ExitCode.runtime_error;
        js.objectField("platform") catch return common.ExitCode.runtime_error;
        js.write(@tagName(builtin.os.tag)) catch return common.ExitCode.runtime_error;
        js.objectField("arch") catch return common.ExitCode.runtime_error;
        js.write(@tagName(builtin.cpu.arch)) catch return common.ExitCode.runtime_error;
        js.objectField("socket_path") catch return common.ExitCode.runtime_error;
        js.write(sock_path) catch return common.ExitCode.runtime_error;
        js.objectField("socket_valid") catch return common.ExitCode.runtime_error;
        js.write(sock_valid) catch return common.ExitCode.runtime_error;
        js.objectField("max_sun_path_bytes") catch return common.ExitCode.runtime_error;
        js.write(daemon_uds.MAX_SUN_PATH_BYTES) catch return common.ExitCode.runtime_error;
        js.objectField("data_dir") catch return common.ExitCode.runtime_error;
        js.write(data_dir) catch return common.ExitCode.runtime_error;
        js.objectField("data_dir_exists") catch return common.ExitCode.runtime_error;
        js.write(data_dir_exists) catch return common.ExitCode.runtime_error;
        js.objectField("daemon_reachable") catch return common.ExitCode.runtime_error;
        js.write(daemon_reachable) catch return common.ExitCode.runtime_error;
        js.objectField("daemon_error") catch return common.ExitCode.runtime_error;
        js.write(daemon_error) catch return common.ExitCode.runtime_error;
        js.objectField("node_id") catch return common.ExitCode.runtime_error;
        js.write(node_id_hex) catch return common.ExitCode.runtime_error;
        js.objectField("node_name") catch return common.ExitCode.runtime_error;
        js.write(node_name) catch return common.ExitCode.runtime_error;
        js.objectField("server_version") catch return common.ExitCode.runtime_error;
        js.write(server_version) catch return common.ExitCode.runtime_error;
        js.objectField("ping_ms") catch return common.ExitCode.runtime_error;
        js.write(ping_ms) catch return common.ExitCode.runtime_error;
        js.objectField("tunnel_alpn") catch return common.ExitCode.runtime_error;
        js.write(protocol.PROTOCOL_ALPN) catch return common.ExitCode.runtime_error;
        js.objectField("tunnel_path") catch return common.ExitCode.runtime_error;
        js.write(tunnel_path) catch return common.ExitCode.runtime_error;
        js.objectField("tunnel_rtt_ms") catch return common.ExitCode.runtime_error;
        js.write(tunnel_rtt_ms) catch return common.ExitCode.runtime_error;
        js.objectField("sandbox_backend") catch return common.ExitCode.runtime_error;
        js.write(sandbox_backend) catch return common.ExitCode.runtime_error;
        js.objectField("sandbox_available") catch return common.ExitCode.runtime_error;
        js.write(sandbox_available) catch return common.ExitCode.runtime_error;
        js.objectField("env") catch return common.ExitCode.runtime_error;
        js.beginObject() catch return common.ExitCode.runtime_error;
        js.objectField("has_octoii_sock") catch return common.ExitCode.runtime_error;
        js.write(has_octoii_sock) catch return common.ExitCode.runtime_error;
        js.objectField("has_octoii_session") catch return common.ExitCode.runtime_error;
        js.write(has_octoii_session) catch return common.ExitCode.runtime_error;
        js.objectField("has_octoii_proc") catch return common.ExitCode.runtime_error;
        js.write(has_octoii_proc) catch return common.ExitCode.runtime_error;
        js.objectField("has_osc7901_token") catch return common.ExitCode.runtime_error;
        js.write(has_osc7901_token) catch return common.ExitCode.runtime_error;
        js.objectField("has_osc7577_token") catch return common.ExitCode.runtime_error;
        js.write(has_osc7577_token) catch return common.ExitCode.runtime_error;
        js.endObject() catch return common.ExitCode.runtime_error;
        common.closeJsonLine(&js) catch return common.ExitCode.runtime_error;
    } else {
        ctx.stdout.print("octoii doctor ({s}/{s})\n", .{ @tagName(builtin.os.tag), @tagName(builtin.cpu.arch) }) catch return common.ExitCode.runtime_error;
        ctx.stdout.print("  socket   : {s} (valid={any}, max={d})\n", .{ sock_path, sock_valid, daemon_uds.MAX_SUN_PATH_BYTES }) catch return common.ExitCode.runtime_error;
        ctx.stdout.print("  data_dir : {s} (exists={any})\n", .{ data_dir, data_dir_exists }) catch return common.ExitCode.runtime_error;
        if (daemon_reachable) {
            ctx.stdout.print("  daemon   : reachable (node={s} id={s} ping={any}ms)\n", .{
                node_name orelse "?",
                node_id_hex orelse "?",
                ping_ms,
            }) catch return common.ExitCode.runtime_error;
        } else {
            ctx.stdout.print("  daemon   : unreachable ({s})\n", .{daemon_error orelse "not running"}) catch return common.ExitCode.runtime_error;
        }
        ctx.stdout.print("  sandbox  : {s} (available={any})\n", .{ sandbox_backend, sandbox_available }) catch return common.ExitCode.runtime_error;
        ctx.stdout.print("  tunnel   : {s} (path={s})\n", .{ protocol.PROTOCOL_ALPN, tunnel_path orelse "idle" }) catch return common.ExitCode.runtime_error;
        ctx.stdout.print("  env      : sock={any} session={any} proc={any} osc7901={any} osc7577={any}\n", .{
            has_octoii_sock,
            has_octoii_session,
            has_octoii_proc,
            has_osc7901_token,
            has_osc7577_token,
        }) catch return common.ExitCode.runtime_error;
    }

    _ = tunnel;
    return if (!sock_valid) common.ExitCode.denied else common.ExitCode.ok;
}

// =============================================================================
// 2. ls & inbox
// =============================================================================

pub fn cmdLs(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdLsInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdLsInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    var session_arg: ?[]const u8 = null;
    var include_all = false;
    var attention = false;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--session")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            session_arg = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--all") or std.mem.eql(u8, a, "-a")) {
            include_all = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--attention")) {
            attention = true;
            i += 1;
        } else {
            return error.InvalidArgument;
        }
    }

    if (attention) {
        var fwd: std.ArrayList([]const u8) = .empty;
        if (session_arg) |sa| {
            try fwd.append(ctx.arena, "--session");
            try fwd.append(ctx.arena, sa);
        }
        return cmdInboxInner(ctx, json, sock_path, node_override, fwd.items);
    }

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    const session_filter: ?core.SessionId = if (session_arg != null)
        try resolveSessionId(ctx, cli, session_arg)
    else
        null;

    var sess_res = cli.sessionList(include_all, false) catch |err| return common.writeClientError(ctx, json, cli, err);
    defer sess_res.deinit();

    var proc_res = cli.procList(session_filter, include_all) catch |err| return common.writeClientError(ctx, json, cli, err);
    defer proc_res.deinit();

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("sessions");
        try js.beginArray();
        for (sess_res.value) |s| {
            if (session_filter) |sf| if (!s.id.eql(sf)) continue;
            try common.writeJsonSession(&js, s);
        }
        try js.endArray();
        try js.objectField("procs");
        try js.beginArray();
        for (proc_res.value) |p| {
            try common.writeJsonProc(&js, p);
        }
        try js.endArray();
        try common.closeJsonLine(&js);
    } else {
        const use_color = common.allowColor(ctx, json);
        var shown_sessions: usize = 0;
        for (sess_res.value) |s| {
            if (session_filter) |sf| if (!s.id.eql(sf)) continue;
            shown_sessions += 1;
            const title = if (s.title.len > 0) s.title else "(untitled)";
            if (use_color) {
                try ctx.stdout.print("\x1b[1msession {f}\x1b[0m  status={s}  rev={d}  title={s}  cwd={s}\n", .{
                    s.id,
                    s.status.asStr(),
                    s.rev,
                    title,
                    s.fs_scope.cwd,
                });
            } else {
                try ctx.stdout.print("session {f}  status={s}  rev={d}  title={s}  cwd={s}\n", .{
                    s.id,
                    s.status.asStr(),
                    s.rev,
                    title,
                    s.fs_scope.cwd,
                });
            }
            for (proc_res.value) |p| {
                if (!p.session_id.eql(s.id)) continue;
                const lc = try lifecycleLabel(ctx.arena, p.lifecycle);
                const act = try activityLabel(ctx.arena, p.activity);
                try ctx.stdout.print("  proc {f}  io={s}  {s}  activity={s}  cmd={s}\n", .{
                    p.instance,
                    p.io.asStr(),
                    lc,
                    act,
                    p.program,
                });
            }
        }
        if (shown_sessions == 0) {
            try ctx.stdout.writeAll("(no sessions)\n");
        }
    }
    return common.ExitCode.ok;
}

pub fn cmdInbox(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdInboxInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

const InboxEntry = struct {
    priority: u8,
    category: []const u8,
    timestamp_ms: u64,
    session_id: core.SessionId,
    proc: ?core.ProcInstance = null,
    ask: ?core.AskRecord = null,
    program: ?[]const u8 = null,
    summary: []const u8,
};

fn cmdInboxInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    var session_arg: ?[]const u8 = null;
    var i: usize = 0;
    while (i < args.len) {
        if (std.mem.eql(u8, args[i], "--session")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            session_arg = args[i + 1];
            i += 2;
        } else {
            return error.InvalidArgument;
        }
    }

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    const session_filter: ?core.SessionId = if (session_arg != null)
        try resolveSessionId(ctx, cli, session_arg)
    else
        null;

    var asks_res = cli.askList(session_filter, .pending) catch |err| return common.writeClientError(ctx, json, cli, err);
    defer asks_res.deinit();

    var procs_res = cli.procList(session_filter, false) catch |err| return common.writeClientError(ctx, json, cli, err);
    defer procs_res.deinit();

    var items: std.ArrayList(InboxEntry) = .empty;
    for (asks_res.value) |rec| {
        try items.append(ctx.arena, .{
            .priority = 0,
            .category = "ask_opened",
            .timestamp_ms = rec.request.created_ms,
            .session_id = rec.request.session_id,
            .proc = rec.request.proc,
            .ask = rec,
            .summary = rec.request.summary,
        });
    }

    for (procs_res.value) |p| {
        switch (p.activity) {
            .blocked => |b| {
                const prio: u8 = switch (b.kind) {
                    .permission, .auth, .resource_paused => 1,
                    .question => 2,
                };
                try items.append(ctx.arena, .{
                    .priority = prio,
                    .category = if (prio == 1) "blocked_urgent" else "blocked_question",
                    .timestamp_ms = p.created_ms,
                    .session_id = p.session_id,
                    .proc = p.instance,
                    .program = p.program,
                    .summary = if (b.summary.len > 0) b.summary else b.kind.asStr(),
                });
            },
            .@"error" => |e| {
                try items.append(ctx.arena, .{
                    .priority = 3,
                    .category = "error",
                    .timestamp_ms = p.created_ms,
                    .session_id = p.session_id,
                    .proc = p.instance,
                    .program = p.program,
                    .summary = if (e.summary.len > 0) e.summary else "process reported error",
                });
            },
            .done => {
                try items.append(ctx.arena, .{
                    .priority = 4,
                    .category = "done",
                    .timestamp_ms = p.created_ms,
                    .session_id = p.session_id,
                    .proc = p.instance,
                    .program = p.program,
                    .summary = "done",
                });
            },
            .idle, .working => {},
        }
    }

    std.sort.block(InboxEntry, items.items, {}, struct {
        fn lessThan(_: void, a: InboxEntry, b: InboxEntry) bool {
            if (a.priority != b.priority) return a.priority < b.priority;
            return a.timestamp_ms < b.timestamp_ms;
        }
    }.lessThan);

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("items");
        try js.beginArray();
        for (items.items) |it| {
            try js.beginObject();
            try js.objectField("priority");
            try js.write(it.priority);
            try js.objectField("category");
            try js.write(it.category);
            try js.objectField("timestamp_ms");
            try js.write(it.timestamp_ms);
            try js.objectField("session_id");
            try common.writeIdHex(&js, it.session_id);
            try js.objectField("proc");
            if (it.proc) |pr| try common.writeProcInstanceJson(&js, pr) else try js.write(null);
            try js.objectField("program");
            try js.write(it.program);
            try js.objectField("summary");
            try js.write(it.summary);
            if (it.ask) |a| {
                try js.objectField("ask");
                try common.writeJsonAskRecord(&js, a);
            } else {
                try js.objectField("ask");
                try js.write(null);
            }
            try js.endObject();
        }
        try js.endArray();
        try common.closeJsonLine(&js);
    } else {
        if (items.items.len == 0) {
            try ctx.stdout.writeAll("(inbox clean)\n");
        } else {
            for (items.items) |it| {
                if (it.ask) |a| {
                    try ctx.stdout.print("[P{d} {s}] ask={f}  session={f}  kind={s}  {s}\n", .{
                        it.priority,
                        it.category,
                        a.request.id,
                        it.session_id,
                        a.request.kind.asStr(),
                        it.summary,
                    });
                } else if (it.proc) |pr| {
                    try ctx.stdout.print("[P{d} {s}] proc={f}  cmd={s}  {s}\n", .{
                        it.priority,
                        it.category,
                        pr,
                        it.program orelse "?",
                        it.summary,
                    });
                }
            }
        }
    }
    return common.ExitCode.ok;
}

// =============================================================================
// 3. session <open|ls|get|archive|reopen|delete>
// =============================================================================

pub fn cmdSession(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdSessionInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdSessionInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    if (args.len == 0) return error.InvalidArgument;
    const sub = args[0];
    const rest = args[1..];

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    if (std.mem.eql(u8, sub, "open")) {
        var title: []const u8 = "";
        var cwd_opt: ?[]const u8 = null;
        var mounts_spec: std.ArrayList(args_mod.MountSpec) = .empty;
        var tags: std.ArrayList([]const u8) = .empty;

        var i: usize = 0;
        while (i < rest.len) {
            const a = rest[i];
            if (std.mem.eql(u8, a, "--title")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                title = rest[i + 1];
                i += 2;
            } else if (std.mem.eql(u8, a, "--cwd")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                cwd_opt = rest[i + 1];
                i += 2;
            } else if (std.mem.eql(u8, a, "--mount")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                try mounts_spec.append(ctx.arena, try args_mod.parseMountSpec(rest[i + 1]));
                i += 2;
            } else if (std.mem.eql(u8, a, "--tag")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                try tags.append(ctx.arena, rest[i + 1]);
                i += 2;
            } else {
                return error.InvalidArgument;
            }
        }

        const raw_cwd = cwd_opt orelse ".";
        const cwd_verified = try sandbox.verifyMountDir(ctx.io, ctx.arena, raw_cwd, .read_write);

        var verified_mounts: std.ArrayList(core.VerifiedMount) = .empty;
        if (mounts_spec.items.len == 0) {
            try verified_mounts.append(ctx.arena, cwd_verified);
        } else {
            for (mounts_spec.items) |ms| {
                try verified_mounts.append(ctx.arena, try sandbox.verifyMountDir(ctx.io, ctx.arena, ms.path, ms.mode));
            }
        }

        var res = cli.sessionCreate(.{
            .title = title,
            .tags = tags.items,
            .fs_scope = .{
                .cwd = cwd_verified.path,
                .mounts = verified_mounts.items,
            },
        }, null) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("session");
            try common.writeJsonSession(&js, res.value);
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("{f}\n", .{res.value.id});
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "ls")) {
        var archived = false;
        var deleted = false;
        for (rest) |a| {
            if (std.mem.eql(u8, a, "--archived")) archived = true else if (std.mem.eql(u8, a, "--deleted")) deleted = true else return error.InvalidArgument;
        }
        var res = cli.sessionList(archived, deleted) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("sessions");
            try js.beginArray();
            for (res.value) |s| try common.writeJsonSession(&js, s);
            try js.endArray();
            try common.closeJsonLine(&js);
        } else {
            for (res.value) |s| {
                const title = if (s.title.len > 0) s.title else "(untitled)";
                try ctx.stdout.print("{f}  {s}  rev={d}  {s}  {s}\n", .{
                    s.id,
                    s.status.asStr(),
                    s.rev,
                    title,
                    s.fs_scope.cwd,
                });
            }
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "get")) {
        if (rest.len != 1) return error.InvalidArgument;
        const sid = try resolveSessionId(ctx, cli, rest[0]);
        var res = cli.sessionGet(sid) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("session");
            try common.writeJsonSession(&js, res.value);
            try common.closeJsonLine(&js);
        } else {
            const s = res.value;
            try ctx.stdout.print("session={f} status={s} rev={d} title={s} cwd={s}\n", .{
                s.id,
                s.status.asStr(),
                s.rev,
                if (s.title.len > 0) s.title else "(untitled)",
                s.fs_scope.cwd,
            });
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "archive") or std.mem.eql(u8, sub, "reopen") or std.mem.eql(u8, sub, "delete")) {
        var sid_arg: ?[]const u8 = null;
        var expected_rev: ?u64 = null;
        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--expected-rev")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                expected_rev = try args_mod.parseU64Arg(rest[i + 1]);
                i += 2;
            } else if (sid_arg == null) {
                sid_arg = rest[i];
                i += 1;
            } else {
                return error.InvalidArgument;
            }
        }
        const sid = try resolveSessionId(ctx, cli, sid_arg);
        if (std.mem.eql(u8, sub, "delete")) {
            cli.sessionDelete(sid, expected_rev) catch |err| return common.writeClientError(ctx, json, cli, err);
            if (json) {
                var js = try common.openJsonOk(ctx.stdout);
                try js.objectField("session_id");
                try common.writeIdHex(&js, sid);
                try js.objectField("status");
                try js.write("deleted");
                try common.closeJsonLine(&js);
            } else {
                try ctx.stdout.print("deleted {f}\n", .{sid});
            }
            return common.ExitCode.ok;
        }
        const target_status: core.SessionStatus = if (std.mem.eql(u8, sub, "archive")) .archived else .active;
        var res = cli.sessionUpdateStatus(.{
            .session_id = sid,
            .status = target_status,
            .expected_rev = expected_rev,
        }) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("session");
            try common.writeJsonSession(&js, res.value);
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("{f} status={s} rev={d}\n", .{ res.value.id, res.value.status.asStr(), res.value.rev });
        }
        return common.ExitCode.ok;
    }

    return error.InvalidArgument;
}

// =============================================================================
// 4. spawn
// =============================================================================

pub fn cmdSpawn(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdSpawnInner(ctx, json, sock_path, node_override, args) catch |err| {
        const msg = switch (err) {
            error.MissingProgram => "usage: octoii spawn [options] -- <program> [args...]",
            else => @errorName(err),
        };
        common.writeError(ctx, json, @errorName(err), msg);
        return common.exitCodeForError(err);
    };
}

fn cmdSpawnInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    var session_arg: ?[]const u8 = null;
    var io_kind: core.ProcIo = .pty;
    var access_mode: core.AccessMode = .auto;
    var net_scope: core.NetScope = .full;
    var cwd_opt: ?[]const u8 = null;
    var mounts_spec: std.ArrayList(args_mod.MountSpec) = .empty;
    var secret_refs: std.ArrayList(core.SecretRef) = .empty;
    var extra_env: std.ArrayList(protocol.EnvVar) = .empty;
    var task_opt: ?[]const u8 = null;
    var parent_proc_arg: ?[]const u8 = null;
    var detach = false;
    var cols_opt: ?u16 = null;
    var rows_opt: ?u16 = null;
    var dry_run = false;

    var cmd_argv: []const []const u8 = &.{};
    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--")) {
            cmd_argv = args[i + 1 ..];
            break;
        } else if (std.mem.eql(u8, a, "--session")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            session_arg = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--io")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            io_kind = try args_mod.parseProcIo(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--access")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            access_mode = try args_mod.parseAccessMode(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--net")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            net_scope = try args_mod.parseNetScope(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--cwd")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            cwd_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--mount")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            try mounts_spec.append(ctx.arena, try args_mod.parseMountSpec(args[i + 1]));
            i += 2;
        } else if (std.mem.eql(u8, a, "--secret")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            const sref = core.SecretRef.parse(args[i + 1]) catch return error.InvalidArgument;
            try secret_refs.append(ctx.arena, sref);
            i += 2;
        } else if (std.mem.eql(u8, a, "--env")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            const kv = try args_mod.parseEnvPairSpec(args[i + 1]);
            try extra_env.append(ctx.arena, .{ .key = kv.key, .value = kv.value });
            i += 2;
        } else if (std.mem.eql(u8, a, "--task")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            task_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--parent-proc")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            parent_proc_arg = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--detach")) {
            detach = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--cols")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            cols_opt = try args_mod.parseU16Arg(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--rows")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            rows_opt = try args_mod.parseU16Arg(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--dry-run")) {
            dry_run = true;
            i += 1;
        } else if (std.mem.startsWith(u8, a, "-")) {
            return error.InvalidArgument;
        } else {
            cmd_argv = args[i..];
            break;
        }
    }

    if (cmd_argv.len == 0) return error.MissingProgram;
    const program = cmd_argv[0];
    const prog_args = cmd_argv[1..];
    if (program.len == 0) return error.MissingProgram;

    var pty_size_opt: ?core.PtySize = null;
    if (cols_opt != null or rows_opt != null) {
        const sz: core.PtySize = .{
            .cols = cols_opt orelse core.PtySize.default.cols,
            .rows = rows_opt orelse core.PtySize.default.rows,
        };
        if (!sz.isValid()) return error.InvalidArgument;
        pty_size_opt = sz;
    }

    var task_text: ?[]const u8 = task_opt;
    if (task_opt) |t| {
        if (std.mem.eql(u8, t, "-")) {
            task_text = try common.readAllStdin(ctx, core.queue.MAX_QUEUE_TEXT_BYTES);
        }
    }

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    const session_id = try resolveSessionId(ctx, cli, session_arg);

    var spawned_by_opt: ?core.ProcId = null;
    if (parent_proc_arg) |pp| {
        const rp = try resolveProcWithSession(ctx, cli, pp);
        spawned_by_opt = rp.instance.proc_id;
    } else if (common.resolveProcEnv(ctx.env)) |ep| {
        if (resolveProcWithSession(ctx, cli, ep)) |rp| {
            spawned_by_opt = rp.instance.proc_id;
        } else |_| {}
    }

    var requested_fs: ?core.FsScope = null;
    var sess_owned: ?client.Owned(core.Session) = null;
    defer if (sess_owned) |*so| so.deinit();

    if (cwd_opt != null or mounts_spec.items.len > 0) {
        var verified_mounts: std.ArrayList(core.VerifiedMount) = .empty;
        for (mounts_spec.items) |ms| {
            try verified_mounts.append(ctx.arena, try sandbox.verifyMountDir(ctx.io, ctx.arena, ms.path, ms.mode));
        }

        const norm_cwd: []const u8 = if (cwd_opt) |cw|
            try canonicalizeCwd(ctx.io, ctx.arena, cw)
        else
            verified_mounts.items[0].path;

        if (mounts_spec.items.len == 0) {
            // Preserve parent session mounts when caller narrows `--cwd` only.
            sess_owned = cli.sessionGet(session_id) catch |err| return common.writeClientError(ctx, json, cli, err);
            for (sess_owned.?.value.fs_scope.mounts) |pm| {
                try verified_mounts.append(ctx.arena, pm);
            }
        }

        requested_fs = .{
            .cwd = norm_cwd,
            .mounts = verified_mounts.items,
        };
    }

    const req: protocol.SpawnProcRequest = .{
        .session_id = session_id,
        .io = io_kind,
        .program = program,
        .args = prog_args,
        .fs_scope = requested_fs,
        .net_scope = net_scope,
        .access_mode = access_mode,
        .secret_refs = secret_refs.items,
        .parent_exit_policy = if (detach) .detached else .cascade_stop,
        .pty_size = pty_size_opt,
        .env = extra_env.items,
        .spawned_by = spawned_by_opt,
    };

    if (dry_run) {
        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("dry_run");
            try js.write(true);
            try js.objectField("session_id");
            try common.writeIdHex(&js, session_id);
            try js.objectField("io");
            try js.write(io_kind.asStr());
            try js.objectField("program");
            try js.write(program);
            try js.objectField("args");
            try js.beginArray();
            for (prog_args) |pa| try js.write(pa);
            try js.endArray();
            try js.objectField("access_mode");
            try js.write(access_mode.asStr());
            try js.objectField("net_scope");
            try js.write(net_scope.asStr());
            try js.objectField("parent_exit_policy");
            try js.write(req.parent_exit_policy.asStr());
            try js.objectField("cwd");
            try js.write(if (requested_fs) |fs| fs.cwd else null);
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("dry-run session={f} io={s} access={s} net={s} cmd={s}\n", .{
                session_id,
                io_kind.asStr(),
                access_mode.asStr(),
                net_scope.asStr(),
                program,
            });
        }
        return common.ExitCode.ok;
    }

    const inst = cli.procSpawn(req, null) catch |err| return common.writeClientError(ctx, json, cli, err);

    var task_item_id: ?core.QueueItemId = null;
    if (task_text) |tt| {
        if (tt.len > 0) {
            var q_res = cli.queueSend(.{
                .session_id = session_id,
                .target = inst,
                .text = tt,
                .mode = .enqueue,
                .attribute_sender = true,
                .wait = false,
            }, null) catch |err| return common.writeClientError(ctx, json, cli, err);
            defer q_res.deinit();
            task_item_id = q_res.value.id;
        }
    }

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("proc");
        try common.writeProcInstanceJson(&js, inst);
        try js.objectField("proc_id");
        try common.writeIdHex(&js, inst.proc_id);
        try js.objectField("instance_gen");
        try js.write(inst.instance_gen);
        try js.objectField("session_id");
        try common.writeIdHex(&js, session_id);
        try js.objectField("io");
        try js.write(io_kind.asStr());
        try js.objectField("task_item_id");
        try common.writeOptIdHex(&js, task_item_id);
        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print("{f}\n", .{inst});
    }
    return common.ExitCode.ok;
}

// =============================================================================
// 5. read
// =============================================================================

pub fn cmdRead(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdReadInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdReadInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    var target_arg: ?[]const u8 = null;
    var lines_opt: ?u32 = null;
    var grep_opt: ?[]const u8 = null;
    var regex = false;
    var ignore_case = false;
    var last_cmd = false;
    var last_block = false;
    var format_vt = false;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--lines") or std.mem.eql(u8, a, "-n")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            lines_opt = try args_mod.parseU32Arg(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--grep")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            grep_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--regex")) {
            regex = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "-i") or std.mem.eql(u8, a, "--ignore-case")) {
            ignore_case = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--last-cmd")) {
            last_cmd = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--last-block")) {
            last_block = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--format")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            const f = args[i + 1];
            if (std.mem.eql(u8, f, "plain")) {
                format_vt = false;
            } else if (std.mem.eql(u8, f, "vt")) {
                format_vt = true;
            } else {
                return error.InvalidArgument;
            }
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

    if (format_vt) {
        common.writeError(ctx, json, "InvalidArgument", "--format vt is only available via live terminal attach");
        return common.ExitCode.denied;
    }

    const tgt_str = target_arg orelse return error.InvalidArgument;

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    const rp = try resolveProcWithSession(ctx, cli, tgt_str);

    if (grep_opt) |pattern| {
        var g_res = cli.procGrep(rp.instance, .{
            .pattern = pattern,
            .regex = regex,
            .case_insensitive = ignore_case,
        }) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer g_res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("proc");
            try common.writeProcInstanceJson(&js, g_res.value.target);
            try js.objectField("total_matches");
            try js.write(g_res.value.total_matches);
            try js.objectField("matches");
            try js.beginArray();
            for (g_res.value.matches) |m| {
                try js.beginObject();
                try js.objectField("line");
                try js.write(m.line);
                try js.objectField("text");
                try js.write(m.text);
                try js.objectField("is_match");
                try js.write(m.is_match);
                try js.endObject();
            }
            try js.endArray();
            try common.closeJsonLine(&js);
        } else {
            for (g_res.value.matches) |m| {
                try ctx.stdout.print("{d}: {s}\n", .{ m.line, m.text });
            }
        }
        return common.ExitCode.ok;
    }

    const want_hist = (lines_opt != null and lines_opt.? > 0);
    var res = cli.procRead(rp.instance, want_hist, lines_opt orelse 0) catch |err| return common.writeClientError(ctx, json, cli, err);
    defer res.deinit();
    const s = res.value;

    if (last_cmd) {
        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("proc");
            try common.writeProcInstanceJson(&js, s.target);
            try js.objectField("last_command_exit_code");
            try js.write(s.last_command_exit_code);
            try js.objectField("last_command_output");
            try js.write(s.last_command_output);
            try common.closeJsonLine(&js);
        } else if (s.last_command_output) |out_txt| {
            try ctx.stdout.writeAll(out_txt);
            if (!std.mem.endsWith(u8, out_txt, "\n")) try ctx.stdout.writeByte('\n');
            if (s.last_command_exit_code) |rc| {
                try ctx.stderr.print("[exit {d}]\n", .{rc});
            }
        } else {
            return error.Enoent;
        }
        return common.ExitCode.ok;
    }

    if (last_block) {
        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("proc");
            try common.writeProcInstanceJson(&js, s.target);
            try js.objectField("last_region_output");
            try js.write(s.last_region_output);
            try common.closeJsonLine(&js);
        } else if (s.last_region_output) |reg_txt| {
            try ctx.stdout.writeAll(reg_txt);
            if (!std.mem.endsWith(u8, reg_txt, "\n")) try ctx.stdout.writeByte('\n');
        } else {
            return error.Enoent;
        }
        return common.ExitCode.ok;
    }

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("proc");
        try common.writeProcInstanceJson(&js, s.target);
        try js.objectField("cols");
        try js.write(s.cols);
        try js.objectField("rows");
        try js.write(s.rows);
        try js.objectField("in_alt_screen");
        try js.write(s.in_alt_screen);
        try js.objectField("visible_text");
        try js.write(s.visible_text);
        try js.objectField("history_tail");
        try js.write(s.history_tail);
        try js.objectField("last_command_exit_code");
        try js.write(s.last_command_exit_code);
        try js.objectField("last_command_output");
        try js.write(s.last_command_output);
        try js.objectField("last_region_output");
        try js.write(s.last_region_output);
        try common.closeJsonLine(&js);
    } else {
        if (s.history_tail) |ht| {
            if (ht.len > 0) {
                try ctx.stdout.writeAll(ht);
                if (!std.mem.endsWith(u8, ht, "\n")) try ctx.stdout.writeByte('\n');
            }
        }
        if (s.visible_text.len > 0) {
            try ctx.stdout.writeAll(s.visible_text);
            if (!std.mem.endsWith(u8, s.visible_text, "\n")) try ctx.stdout.writeByte('\n');
        }
    }
    return common.ExitCode.ok;
}

// =============================================================================
// 6. send & queue
// =============================================================================

pub fn cmdSend(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdSendInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdSendInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    var session_arg: ?[]const u8 = null;
    var target_arg: ?[]const u8 = null;
    var pos_words: std.ArrayList([]const u8) = .empty;
    var steer = false;
    var coalesce = false;
    var wait = false;
    var attribute_sender = true;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--session")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            session_arg = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--steer")) {
            steer = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--coalesce")) {
            coalesce = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--wait")) {
            wait = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--no-attribute")) {
            attribute_sender = false;
            i += 1;
        } else if (std.mem.startsWith(u8, a, "-") and a.len > 1) {
            return error.InvalidArgument;
        } else if (target_arg == null) {
            target_arg = a;
            i += 1;
        } else {
            try pos_words.append(ctx.arena, a);
            i += 1;
        }
    }

    if (steer and coalesce) return error.InvalidArgument;
    const raw_target = target_arg orelse return error.InvalidArgument;

    const raw_text: []const u8 = if (pos_words.items.len > 0)
        try std.mem.join(ctx.arena, " ", pos_words.items)
    else blk: {
        const piped = try common.readAllStdin(ctx, core.artifact.MAX_ARTIFACT_BYTES);
        if (piped.len == 0) return error.InvalidArgument;
        break :blk piped;
    };

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    var session_id: core.SessionId = undefined;
    var target_inst: ?core.ProcInstance = null;

    if (std.mem.startsWith(u8, raw_target, "@")) {
        const s_str = if (raw_target.len > 1) raw_target[1..] else null;
        session_id = try resolveSessionId(ctx, cli, s_str orelse session_arg);
    } else {
        const rp = try resolveProcWithSession(ctx, cli, raw_target);
        target_inst = rp.instance;
        session_id = if (session_arg) |sa| try resolveSessionId(ctx, cli, sa) else rp.session_id;
    }

    var final_text = raw_text;
    var offloaded_hash: ?[]u8 = null;

    // Auto-store large payloads (>64 KiB minus attribution margin) as content-addressed Artifact.
    const inline_limit = core.queue.MAX_QUEUE_TEXT_BYTES - 128;
    if (raw_text.len > inline_limit) {
        var art_res = cli.artifactPut(
            session_id,
            "text/plain; charset=utf-8",
            "message.txt",
            raw_text,
            null,
        ) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer art_res.deinit();

        offloaded_hash = try ctx.arena.dupe(u8, art_res.value.hash_hex);
        final_text = try std.fmt.allocPrint(ctx.arena, "[artifact blake3:{s} ({d} bytes)]", .{
            art_res.value.hash_hex,
            art_res.value.size_bytes,
        });
    }

    const mode: core.DeliveryMode = if (steer) .steer else if (coalesce) .coalesce else .enqueue;

    var q_res = cli.queueSend(.{
        .session_id = session_id,
        .target = target_inst,
        .text = final_text,
        .mode = mode,
        .attribute_sender = attribute_sender,
        .wait = wait,
    }, null) catch |err| return common.writeClientError(ctx, json, cli, err);
    defer q_res.deinit();

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("offloaded_artifact");
        try js.write(offloaded_hash);
        try js.objectField("item");
        try common.writeJsonQueueItem(&js, q_res.value);
        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print("{f} status={s} mode={s}", .{
            q_res.value.id,
            q_res.value.status.asStr(),
            q_res.value.mode.asStr(),
        });
        if (offloaded_hash) |h| {
            try ctx.stdout.print(" artifact=blake3:{s}", .{h});
        }
        try ctx.stdout.writeByte('\n');
    }
    return common.ExitCode.ok;
}

pub fn cmdQueue(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdQueueInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdQueueInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    if (args.len == 0) return error.InvalidArgument;
    const sub = args[0];
    const rest = args[1..];

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    if (std.mem.eql(u8, sub, "ls")) {
        var session_arg: ?[]const u8 = null;
        var target_arg: ?[]const u8 = null;
        var status_filter: ?core.QueueItemStatus = null;
        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--session")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                session_arg = rest[i + 1];
                i += 2;
            } else if (std.mem.eql(u8, rest[i], "--target")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                target_arg = rest[i + 1];
                i += 2;
            } else if (std.mem.eql(u8, rest[i], "--status")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                status_filter = core.QueueItemStatus.fromStr(rest[i + 1]) orelse return error.InvalidArgument;
                i += 2;
            } else {
                return error.InvalidArgument;
            }
        }

        const target_resolved: ?ResolvedProc = if (target_arg) |ta| try resolveProcWithSession(ctx, cli, ta) else null;
        const sid = if (session_arg) |sa|
            try resolveSessionId(ctx, cli, sa)
        else if (target_resolved) |tr|
            tr.session_id
        else
            try resolveSessionId(ctx, cli, null);

        var res = cli.queueList(.{
            .session_id = sid,
            .target = if (target_resolved) |tr| tr.instance else null,
            .status = status_filter,
        }) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("items");
            try js.beginArray();
            for (res.value) |q| try common.writeJsonQueueItem(&js, q);
            try js.endArray();
            try common.closeJsonLine(&js);
        } else {
            for (res.value) |q| {
                try ctx.stdout.print("{f}  status={s}  mode={s}  {s}\n", .{
                    q.id,
                    q.status.asStr(),
                    q.mode.asStr(),
                    q.text,
                });
            }
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "rm")) {
        var session_arg: ?[]const u8 = null;
        var item_arg: ?[]const u8 = null;
        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--session")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                session_arg = rest[i + 1];
                i += 2;
            } else if (item_arg == null) {
                item_arg = rest[i];
                i += 1;
            } else {
                return error.InvalidArgument;
            }
        }
        const item_raw = item_arg orelse return error.InvalidArgument;
        const sid = try resolveSessionId(ctx, cli, session_arg);
        const item_id = try resolveQueueItemId(cli, sid, item_raw);
        cli.queueCancel(sid, item_id) catch |err| return common.writeClientError(ctx, json, cli, err);

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("item_id");
            try common.writeIdHex(&js, item_id);
            try js.objectField("status");
            try js.write("cancelled");
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("cancelled {f}\n", .{item_id});
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "clear")) {
        var session_arg: ?[]const u8 = null;
        var target_arg: ?[]const u8 = null;
        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--session")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                session_arg = rest[i + 1];
                i += 2;
            } else if (std.mem.eql(u8, rest[i], "--target")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                target_arg = rest[i + 1];
                i += 2;
            } else {
                return error.InvalidArgument;
            }
        }
        const target_resolved: ?ResolvedProc = if (target_arg) |ta| try resolveProcWithSession(ctx, cli, ta) else null;
        const sid = if (session_arg) |sa|
            try resolveSessionId(ctx, cli, sa)
        else if (target_resolved) |tr|
            tr.session_id
        else
            try resolveSessionId(ctx, cli, null);

        var res = cli.queueList(.{
            .session_id = sid,
            .target = if (target_resolved) |tr| tr.instance else null,
            .status = .queued,
        }) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        var cancelled: usize = 0;
        for (res.value) |q| {
            cli.queueCancel(sid, q.id) catch |err| return common.writeClientError(ctx, json, cli, err);
            cancelled += 1;
        }
        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("session_id");
            try common.writeIdHex(&js, sid);
            try js.objectField("cancelled");
            try js.write(cancelled);
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("cancelled {d} items\n", .{cancelled});
        }
        return common.ExitCode.ok;
    }

    return error.InvalidArgument;
}

// =============================================================================
// 7. wait, pause, resume, stop
// =============================================================================

pub fn cmdWait(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdWaitInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn activityMatchesWait(until: args_mod.WaitUntil, act: core.ProcActivity) bool {
    return switch (until) {
        .idle => act == .idle,
        .blocked => act == .blocked,
        .done => act == .done,
        .cmd_done, .exit => false,
    };
}

fn cmdWaitInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    var target_arg: ?[]const u8 = null;
    var until: args_mod.WaitUntil = .exit;
    var timeout_ms: ?u64 = null;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--until")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            until = try args_mod.parseWaitUntil(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--timeout-ms")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            timeout_ms = try args_mod.parseU64Arg(args[i + 1]);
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

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    const rp = try resolveProcWithSession(ctx, cli, tgt_str);

    if (until == .exit) {
        const rep = cli.procWait(rp.instance, timeout_ms) catch |err| return common.writeClientError(ctx, json, cli, err);
        if (rep.timed_out) {
            common.writeError(ctx, json, "Timeout", "wait timed out before process exit");
            return common.ExitCode.denied;
        }
        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("proc");
            try common.writeProcInstanceJson(&js, rep.target);
            try js.objectField("until");
            try js.write("exit");
            try js.objectField("code");
            try js.write(rep.code);
            try js.objectField("reason");
            try js.write(if (rep.reason) |r| @tagName(r) else null);
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("{f} exited code={any}\n", .{ rep.target, rep.code });
        }
        return common.ExitCode.ok;
    }

    const deadline_ms: ?u64 = if (timeout_ms) |ms| common.nowAwakeMs(ctx.io) +| ms else null;

    if (until == .cmd_done) {
        // Attach observer BEFORE checking process state so live OSC 133;D is never missed.
        var term = cli.terminalAttach(rp.instance, .observer, null) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer {
            term.detach() catch {};
            term.deinit();
        }

        // If process already exited before attach, check whether OSC 133;D already completed.
        {
            var init_view = cli.procGet(rp.instance) catch |err| return common.writeClientError(ctx, json, cli, err);
            defer init_view.deinit();
            if (init_view.value.lifecycle == .exited or init_view.value.lifecycle == .lost) {
                var snap = cli.procRead(rp.instance, false, 0) catch |err| return common.writeClientError(ctx, json, cli, err);
                defer snap.deinit();
                if (snap.value.last_command_exit_code != null or snap.value.last_command_output != null) {
                    if (json) {
                        var js = try common.openJsonOk(ctx.stdout);
                        try js.objectField("proc");
                        try common.writeProcInstanceJson(&js, rp.instance);
                        try js.objectField("until");
                        try js.write("cmd-done");
                        try js.objectField("exit_code");
                        try js.write(snap.value.last_command_exit_code);
                        try common.closeJsonLine(&js);
                    } else {
                        try ctx.stdout.print("{f} cmd-done exit={any}\n", .{ rp.instance, snap.value.last_command_exit_code });
                    }
                    return common.ExitCode.ok;
                }
                return error.ProcessExited;
            }
        }

        while (true) {
            const rem: ?u64 = if (deadline_ms) |dl| blk: {
                const now = common.nowAwakeMs(ctx.io);
                if (now >= dl) return error.Timeout;
                break :blk dl - now;
            } else null;

            var ev = (try term.nextEvent(rem)) orelse return error.ConnectionClosed;
            defer ev.deinit();
            switch (ev.kind) {
                .osc => |o| {
                    if (std.mem.eql(u8, o.kind, "osc133")) {
                        const parsed = std.json.parseFromSliceLeaky(osc.Osc133, ctx.arena, o.payload_json, .{ .ignore_unknown_fields = true }) catch continue;
                        if (parsed.phase == .command_finished) {
                            if (json) {
                                var js = try common.openJsonOk(ctx.stdout);
                                try js.objectField("proc");
                                try common.writeProcInstanceJson(&js, rp.instance);
                                try js.objectField("until");
                                try js.write("cmd-done");
                                try js.objectField("exit_code");
                                try js.write(parsed.exit_code);
                                try common.closeJsonLine(&js);
                            } else {
                                try ctx.stdout.print("{f} cmd-done exit={any}\n", .{ rp.instance, parsed.exit_code });
                            }
                            return common.ExitCode.ok;
                        }
                    }
                },
                .exited => {
                    var snap = cli.procRead(rp.instance, false, 0) catch return error.ProcessExited;
                    defer snap.deinit();
                    if (snap.value.last_command_exit_code != null or snap.value.last_command_output != null) {
                        if (json) {
                            var js = try common.openJsonOk(ctx.stdout);
                            try js.objectField("proc");
                            try common.writeProcInstanceJson(&js, rp.instance);
                            try js.objectField("until");
                            try js.write("cmd-done");
                            try js.objectField("exit_code");
                            try js.write(snap.value.last_command_exit_code);
                            try common.closeJsonLine(&js);
                        } else {
                            try ctx.stdout.print("{f} cmd-done exit={any}\n", .{ rp.instance, snap.value.last_command_exit_code });
                        }
                        return common.ExitCode.ok;
                    }
                    return error.ProcessExited;
                },
                else => {},
            }
        }
    }

    // Event-driven wait for `idle` | `blocked` | `done`: subscribe BEFORE checking initial state.
    var ev_stream = cli.eventsWatch(0, rp.session_id) catch |err| return common.writeClientError(ctx, json, cli, err);
    defer {
        ev_stream.unwatch() catch {};
        ev_stream.deinit();
    }

    var init_view = cli.procGet(rp.instance) catch |err| return common.writeClientError(ctx, json, cli, err);
    defer init_view.deinit();
    if (activityMatchesWait(until, init_view.value.activity)) {
        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("proc");
            try common.writeProcInstanceJson(&js, rp.instance);
            try js.objectField("until");
            try js.write(until.asStr());
            try js.objectField("state");
            try js.write(@tagName(init_view.value.activity));
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("{f} {s}\n", .{ rp.instance, until.asStr() });
        }
        return common.ExitCode.ok;
    }
    if (init_view.value.lifecycle == .exited or init_view.value.lifecycle == .lost) {
        return error.ProcessExited;
    }

    while (true) {
        const rem: ?u64 = if (deadline_ms) |dl| blk: {
            const now = common.nowAwakeMs(ctx.io);
            if (now >= dl) return error.Timeout;
            break :blk dl - now;
        } else null;

        var ev = (try ev_stream.nextEvent(rem)) orelse return error.ConnectionClosed;
        defer ev.deinit();
        switch (ev.event.kind) {
            .proc_activity => |pa| {
                if (pa.instance.eql(rp.instance) and activityMatchesWait(until, pa.activity)) {
                    if (json) {
                        var js = try common.openJsonOk(ctx.stdout);
                        try js.objectField("proc");
                        try common.writeProcInstanceJson(&js, rp.instance);
                        try js.objectField("until");
                        try js.write(until.asStr());
                        try js.objectField("state");
                        try js.write(@tagName(pa.activity));
                        try common.closeJsonLine(&js);
                    } else {
                        try ctx.stdout.print("{f} {s}\n", .{ rp.instance, until.asStr() });
                    }
                    return common.ExitCode.ok;
                }
            },
            .proc_exited => |pe| {
                if (pe.instance.eql(rp.instance)) return error.ProcessExited;
            },
            else => {},
        }
    }
}

pub fn cmdPause(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdSignalAction(ctx, json, sock_path, node_override, args, .pause);
}

pub fn cmdResume(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdSignalAction(ctx, json, sock_path, node_override, args, .@"resume");
}

pub fn cmdStop(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdSignalAction(ctx, json, sock_path, node_override, args, .stop);
}

const SignalAction = enum { pause, @"resume", stop };

fn cmdSignalAction(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
    action: SignalAction,
) u8 {
    return cmdSignalActionInner(ctx, json, sock_path, node_override, args, action) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdSignalActionInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
    action: SignalAction,
) !u8 {
    var target_arg: ?[]const u8 = null;
    var cascade = true;
    var sig: core.StopSignal = .terminate;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--no-cascade")) {
            cascade = false;
            i += 1;
        } else if (action == .stop and std.mem.eql(u8, a, "--signal")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            sig = try args_mod.parseStopSignal(args[i + 1]);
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

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    const rp = try resolveProcWithSession(ctx, cli, tgt_str);
    switch (action) {
        .pause => cli.procPause(rp.instance, cascade) catch |err| return common.writeClientError(ctx, json, cli, err),
        .@"resume" => cli.procResume(rp.instance, cascade) catch |err| return common.writeClientError(ctx, json, cli, err),
        .stop => cli.procStop(rp.instance, sig, cascade) catch |err| return common.writeClientError(ctx, json, cli, err),
    }

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("proc");
        try common.writeProcInstanceJson(&js, rp.instance);
        try js.objectField("action");
        try js.write(@tagName(action));
        if (action == .stop) {
            try js.objectField("signal");
            try js.write(sig.asStr());
        }
        try js.objectField("cascade");
        try js.write(cascade);
        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print("{s} {f}\n", .{ @tagName(action), rp.instance });
    }
    return common.ExitCode.ok;
}

// =============================================================================
// 8. ask, artifact, events, node
// =============================================================================

pub fn cmdAsk(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdAskInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdAskInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    if (args.len == 0) return error.InvalidArgument;
    const sub = args[0];
    const rest = args[1..];

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    if (std.mem.eql(u8, sub, "ls")) {
        var session_arg: ?[]const u8 = null;
        var status_opt: ?core.AskStatus = null;
        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--session")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                session_arg = rest[i + 1];
                i += 2;
            } else if (std.mem.eql(u8, rest[i], "--status")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                status_opt = core.AskStatus.fromStr(rest[i + 1]) orelse return error.InvalidArgument;
                i += 2;
            } else {
                return error.InvalidArgument;
            }
        }
        const sid: ?core.SessionId = if (session_arg != null) try resolveSessionId(ctx, cli, session_arg) else null;
        var res = cli.askList(sid, status_opt) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("asks");
            try js.beginArray();
            for (res.value) |r| try common.writeJsonAskRecord(&js, r);
            try js.endArray();
            try common.closeJsonLine(&js);
        } else {
            for (res.value) |r| {
                const dig = std.fmt.bytesToHex(r.request.digest, .lower);
                try ctx.stdout.print("{f}  status={s}  kind={s}  digest={s}  {s}\n", .{
                    r.request.id,
                    r.status.asStr(),
                    r.request.kind.asStr(),
                    dig[0..12],
                    r.request.summary,
                });
            }
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "reply")) {
        var ask_arg: ?[]const u8 = null;
        var answer_parts: std.ArrayList([]const u8) = .empty;
        var digest_hex_opt: ?[]const u8 = null;

        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--digest")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                digest_hex_opt = rest[i + 1];
                i += 2;
            } else if (ask_arg == null) {
                ask_arg = rest[i];
                i += 1;
            } else {
                try answer_parts.append(ctx.arena, rest[i]);
                i += 1;
            }
        }
        const ask_prefix = ask_arg orelse return error.InvalidArgument;
        if (answer_parts.items.len == 0) return error.InvalidArgument;
        const answer = try std.mem.join(ctx.arena, " ", answer_parts.items);
        if (!isLowerHexPrefix(ask_prefix, core.AskId.hex_len)) return error.InvalidHex;

        var list_res = cli.askList(null, null) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer list_res.deinit();
        var matched_ask: ?core.AskRecord = null;
        for (list_res.value) |rec| {
            const hex = rec.request.id.toHex();
            if (std.mem.startsWith(u8, &hex, ask_prefix)) {
                if (matched_ask != null) return error.AmbiguousTarget;
                matched_ask = rec;
            }
        }
        const target_rec = matched_ask orelse return error.Enoent;

        if (digest_hex_opt) |dh| {
            if (dh.len != 64) return error.InvalidArgument;
            var expected: [32]u8 = undefined;
            _ = std.fmt.hexToBytes(&expected, dh) catch return error.InvalidHex;
            if (!std.crypto.timing_safe.eql([32]u8, target_rec.request.digest, expected)) {
                return error.Eperm;
            }
        }

        var rep = cli.askReply(target_rec.request.id, target_rec.request.digest, answer) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer rep.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("ask");
            try common.writeJsonAskRecord(&js, rep.value);
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("replied {f} status={s}\n", .{ rep.value.request.id, rep.value.status.asStr() });
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "cancel")) {
        var ask_arg: ?[]const u8 = null;
        var reason_opt: ?[]const u8 = null;
        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--reason")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                reason_opt = rest[i + 1];
                i += 2;
            } else if (ask_arg == null) {
                ask_arg = rest[i];
                i += 1;
            } else {
                return error.InvalidArgument;
            }
        }
        const ask_prefix = ask_arg orelse return error.InvalidArgument;
        if (!isLowerHexPrefix(ask_prefix, core.AskId.hex_len)) return error.InvalidHex;

        var list_res = cli.askList(null, null) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer list_res.deinit();
        var matched_id: ?core.AskId = null;
        for (list_res.value) |rec| {
            const hex = rec.request.id.toHex();
            if (std.mem.startsWith(u8, &hex, ask_prefix)) {
                if (matched_id != null) return error.AmbiguousTarget;
                matched_id = rec.request.id;
            }
        }
        const ask_id = matched_id orelse return error.Enoent;
        var rep = cli.askCancel(ask_id, reason_opt) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer rep.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("ask");
            try common.writeJsonAskRecord(&js, rep.value);
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("cancelled {f}\n", .{rep.value.request.id});
        }
        return common.ExitCode.ok;
    }

    return error.InvalidArgument;
}

pub fn cmdArtifact(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdArtifactInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn stripArtifactUri(raw: []const u8) []const u8 {
    if (std.mem.startsWith(u8, raw, core.artifact.URI_PREFIX)) {
        return raw[core.artifact.URI_PREFIX.len..];
    }
    return raw;
}

fn cmdArtifactInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    if (args.len == 0) return error.InvalidArgument;
    const sub = args[0];
    const rest = args[1..];

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    if (std.mem.eql(u8, sub, "put")) {
        var session_arg: ?[]const u8 = null;
        var mime: []const u8 = "application/octet-stream";
        var name_opt: ?[]const u8 = null;
        var path_arg: ?[]const u8 = null;

        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--session")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                session_arg = rest[i + 1];
                i += 2;
            } else if (std.mem.eql(u8, rest[i], "--mime")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                mime = rest[i + 1];
                i += 2;
            } else if (std.mem.eql(u8, rest[i], "--name")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                name_opt = rest[i + 1];
                i += 2;
            } else if (path_arg == null) {
                path_arg = rest[i];
                i += 1;
            } else {
                return error.InvalidArgument;
            }
        }

        const data: []const u8 = if (path_arg != null and !std.mem.eql(u8, path_arg.?, "-")) blk: {
            var f = std.Io.Dir.cwd().openFile(ctx.io, path_arg.?, .{ .mode = .read_only }) catch |err| switch (err) {
                error.FileNotFound => return error.Enoent,
                else => return error.IoError,
            };
            defer f.close(ctx.io);
            const st = try f.stat(ctx.io);
            if (st.size > core.artifact.MAX_ARTIFACT_BYTES) return error.PayloadTooLarge;
            const len: usize = @intCast(st.size);
            const buf = try ctx.arena.alloc(u8, len);
            var n: usize = 0;
            while (n < len) {
                const got = try f.readPositionalAll(ctx.io, buf[n..], n);
                if (got == 0) return error.IoError;
                n += got;
            }
            if (name_opt == null) {
                name_opt = std.fs.path.basename(path_arg.?);
            }
            break :blk buf;
        } else try common.readAllStdin(ctx, core.artifact.MAX_ARTIFACT_BYTES);

        const sid = try resolveSessionId(ctx, cli, session_arg);
        var res = cli.artifactPut(sid, mime, name_opt, data, null) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("artifact");
            try common.writeJsonArtifactMeta(&js, res.value);
            try common.closeJsonLine(&js);
        } else {
            var uri_buf: [core.artifact.URI_PREFIX.len + 64]u8 = undefined;
            const uri = res.value.uriBuf(&uri_buf) catch res.value.hash_hex;
            try ctx.stdout.print("{s}\n", .{uri});
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "get")) {
        var session_arg: ?[]const u8 = null;
        var out_path: ?[]const u8 = null;
        var hash_arg: ?[]const u8 = null;

        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--session")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                session_arg = rest[i + 1];
                i += 2;
            } else if (std.mem.eql(u8, rest[i], "-o") or std.mem.eql(u8, rest[i], "--out")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                out_path = rest[i + 1];
                i += 2;
            } else if (hash_arg == null) {
                hash_arg = rest[i];
                i += 1;
            } else {
                return error.InvalidArgument;
            }
        }
        const hash_hex = stripArtifactUri(hash_arg orelse return error.InvalidArgument);
        const sid = try resolveSessionId(ctx, cli, session_arg);

        var res = cli.artifactGet(sid, hash_hex) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (out_path) |op| {
            var f = try std.Io.Dir.cwd().createFile(ctx.io, op, .{ .truncate = true });
            defer f.close(ctx.io);
            try f.writeStreamingAll(ctx.io, res.value.bytes);
        }

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("artifact");
            try common.writeJsonArtifactMeta(&js, res.value.meta);
            try js.objectField("written_path");
            try js.write(out_path);
            if (out_path == null) {
                const enc_len = std.base64.standard.Encoder.calcSize(res.value.bytes.len);
                const b64 = try ctx.arena.alloc(u8, enc_len);
                _ = std.base64.standard.Encoder.encode(b64, res.value.bytes);
                try js.objectField("data_base64");
                try js.write(b64);
            }
            try common.closeJsonLine(&js);
        } else if (out_path != null) {
            try ctx.stdout.print("wrote {d} bytes to {s}\n", .{ res.value.bytes.len, out_path.? });
        } else {
            try ctx.stdout.writeAll(res.value.bytes);
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "stat")) {
        var session_arg: ?[]const u8 = null;
        var hash_arg: ?[]const u8 = null;
        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--session")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                session_arg = rest[i + 1];
                i += 2;
            } else if (hash_arg == null) {
                hash_arg = rest[i];
                i += 1;
            } else {
                return error.InvalidArgument;
            }
        }
        const hash_hex = stripArtifactUri(hash_arg orelse return error.InvalidArgument);
        const sid = try resolveSessionId(ctx, cli, session_arg);
        var res = cli.artifactStat(sid, hash_hex) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("artifact");
            try common.writeJsonArtifactMeta(&js, res.value);
            try common.closeJsonLine(&js);
        } else {
            const m = res.value;
            try ctx.stdout.print("blake3:{s}  size={d}  mime={s}  name={s}\n", .{
                m.hash_hex,
                m.size_bytes,
                m.mime,
                m.name orelse "-",
            });
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "ls")) {
        var session_arg: ?[]const u8 = null;
        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--session")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                session_arg = rest[i + 1];
                i += 2;
            } else {
                return error.InvalidArgument;
            }
        }
        const sid = try resolveSessionId(ctx, cli, session_arg);
        var res = cli.artifactList(sid) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("artifacts");
            try js.beginArray();
            for (res.value) |m| try common.writeJsonArtifactMeta(&js, m);
            try js.endArray();
            try common.closeJsonLine(&js);
        } else {
            for (res.value) |m| {
                try ctx.stdout.print("blake3:{s}  {d}B  {s}  {s}\n", .{
                    m.hash_hex,
                    m.size_bytes,
                    m.mime,
                    m.name orelse "-",
                });
            }
        }
        return common.ExitCode.ok;
    }

    return error.InvalidArgument;
}

pub fn cmdEvents(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdEventsInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdEventsInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    _ = json; // events always outputs NDJSON per RFC-0003 §1.1
    var session_arg: ?[]const u8 = null;
    var after_seq: u64 = 0;
    var count_opt: ?u64 = null;
    var timeout_ms: ?u64 = null;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--session")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            session_arg = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--after-seq")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            after_seq = try args_mod.parseU64Arg(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--count")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            count_opt = try args_mod.parseU64Arg(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--timeout-ms")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            timeout_ms = try args_mod.parseU64Arg(args[i + 1]);
            i += 2;
        } else {
            return error.InvalidArgument;
        }
    }

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    const session_filter: ?core.SessionId = if (session_arg != null)
        try resolveSessionId(ctx, cli, session_arg)
    else
        null;

    var ev_stream = cli.eventsWatch(after_seq, session_filter) catch |err| return common.writeClientError(ctx, true, cli, err);
    defer {
        ev_stream.unwatch() catch {};
        ev_stream.deinit();
    }

    const deadline_ms: ?u64 = if (timeout_ms) |ms| common.nowAwakeMs(ctx.io) +| ms else null;
    var emitted: u64 = 0;

    while (true) {
        if (count_opt) |limit| {
            if (emitted >= limit) break;
        }

        const rem: ?u64 = if (deadline_ms) |dl| blk: {
            const now = common.nowAwakeMs(ctx.io);
            if (now >= dl) {
                if (count_opt != null) return error.Timeout;
                return common.ExitCode.ok;
            }
            break :blk dl - now;
        } else null;

        var ev = ev_stream.nextEvent(rem) catch |err| switch (err) {
            error.Timeout => {
                if (count_opt != null) return error.Timeout;
                return common.ExitCode.ok;
            },
            else => return err,
        } orelse break;
        defer ev.deinit();

        try writeKernelEventNdjson(ctx.stdout, ev.event);
        ctx.stdout.flush() catch {};
        emitted += 1;
    }

    return common.ExitCode.ok;
}

fn writeKernelEventNdjson(w: *std.Io.Writer, ev: core.KernelEvent) !void {
    var js: std.json.Stringify = .{ .writer = w, .options = .{} };
    try js.beginObject();
    try js.objectField("schema_version");
    try js.write(common.SCHEMA_VERSION);
    try js.objectField("seq");
    try js.write(ev.seq);
    try js.objectField("timestamp_ms");
    try js.write(ev.timestamp_ms);
    try js.objectField("actor");
    try common.writeIdHex(&js, ev.actor);
    try js.objectField("session_id");
    try common.writeOptIdHex(&js, ev.session_id);
    try js.objectField("kind");
    try js.write(ev.kindName());
    try js.objectField("detail");
    try js.beginObject();
    switch (ev.kind) {
        .session_updated => |su| {
            try js.objectField("rev");
            try js.write(su.rev);
            try js.objectField("status");
            try js.write(su.status.asStr());
        },
        .proc_started => |ps| {
            try js.objectField("proc");
            try common.writeProcInstanceJson(&js, ps.instance);
            try js.objectField("program");
            try js.write(ps.program);
        },
        .proc_activity => |pa| {
            try js.objectField("proc");
            try common.writeProcInstanceJson(&js, pa.instance);
            try js.objectField("state");
            try js.write(@tagName(pa.activity));
        },
        .proc_resume_updated => |pr| {
            try js.objectField("proc");
            try common.writeProcInstanceJson(&js, pr.instance);
            try js.objectField("tool");
            try js.write(pr.tool);
            try js.objectField("resume_id");
            try js.write(pr.resume_id);
        },
        .proc_exited => |pe| {
            try js.objectField("proc");
            try common.writeProcInstanceJson(&js, pe.instance);
            try js.objectField("code");
            try js.write(pe.code);
            try js.objectField("reason");
            try js.write(@tagName(pe.reason));
        },
        .queue_enqueued => |qe| {
            try js.objectField("item_id");
            try common.writeIdHex(&js, qe.item_id);
            try js.objectField("target");
            if (qe.target) |t| try common.writeProcInstanceJson(&js, t) else try js.write(null);
        },
        .queue_delivered => |qd| {
            try js.objectField("item_id");
            try common.writeIdHex(&js, qd.item_id);
            try js.objectField("target");
            try common.writeProcInstanceJson(&js, qd.target);
        },
        .ask_opened => |ao| {
            try js.objectField("ask_id");
            try common.writeIdHex(&js, ao.ask.id);
            try js.objectField("kind");
            try js.write(ao.ask.kind.asStr());
            try js.objectField("summary");
            try js.write(ao.ask.summary);
        },
        .ask_replied => |ar| {
            try js.objectField("ask_id");
            try common.writeIdHex(&js, ar.id);
            try js.objectField("status");
            try js.write(ar.status.asStr());
            try js.objectField("approver");
            try common.writeIdHex(&js, ar.approver);
        },
        .artifact_stored => |as| {
            try js.objectField("hash");
            try js.write(as.hash_hex);
            try js.objectField("size_bytes");
            try js.write(as.size_bytes);
            try js.objectField("mime");
            try js.write(as.mime);
        },
        .node_synced => |ns| {
            try js.objectField("peer");
            try common.writeIdHex(&js, ns.peer);
            try js.objectField("latest_seq");
            try js.write(ns.latest_seq);
        },
        .node_pressure => |np| {
            try js.objectField("disk");
            try js.write(@tagName(np.disk));
            try js.objectField("memory");
            try js.write(@tagName(np.memory));
            try js.objectField("cpu_io");
            try js.write(@tagName(np.cpu_io));
        },
        .osc7901_message => |om| {
            try js.objectField("proc");
            try common.writeProcInstanceJson(&js, om.instance);
            try js.objectField("message_id");
            try js.write(om.message_id);
            try js.objectField("op");
            try js.write(om.op);
            try js.objectField("to");
            try js.write(om.to);
        },
    }
    try js.endObject();
    try js.endObject();
    try w.writeByte('\n');
}

pub fn cmdNode(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdNodeInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdNodeInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    if (args.len == 0) return error.InvalidArgument;
    const sub = args[0];
    const rest = args[1..];

    if (std.mem.eql(u8, sub, "pair")) return try nodes.cmdPair(ctx, json, rest);
    if (std.mem.eql(u8, sub, "join")) return try nodes.cmdJoin(ctx, json, rest);
    if (std.mem.eql(u8, sub, "ls")) return try nodes.cmdLs(ctx, json, rest);
    if (std.mem.eql(u8, sub, "rm")) return try nodes.cmdRm(ctx, json, rest);

    const cli = try connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    if (std.mem.eql(u8, sub, "info")) {
        if (rest.len != 0) return error.InvalidArgument;
        var res = cli.nodeInfo() catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();
        const info = res.value;
        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("node_id");
            try common.writeIdHex(&js, info.node_id);
            try js.objectField("name");
            try js.write(info.name);
            try js.objectField("version");
            try js.write(info.version);
            try js.objectField("platform");
            try js.write(info.platform);
            try js.objectField("arch");
            try js.write(info.arch);
            try js.objectField("started_ms");
            try js.write(info.started_ms);
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("node={f} name={s} version={s} ({s}/{s})\n", .{
                info.node_id,
                info.name,
                info.version,
                info.platform,
                info.arch,
            });
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "metrics")) {
        if (rest.len != 0) return error.InvalidArgument;
        var res = cli.nodeMetrics() catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();
        const m = res.value;
        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("cpu_permille");
            try js.write(m.cpu_permille);
            try js.objectField("ram_used_bytes");
            try js.write(m.ram_used_bytes);
            try js.objectField("ram_total_bytes");
            try js.write(m.ram_total_bytes);
            try js.objectField("disk_free_bytes");
            try js.write(m.disk_free_bytes);
            try js.objectField("disk_total_bytes");
            try js.write(m.disk_total_bytes);
            try js.objectField("pressure_cpu_io");
            try js.write(@tagName(m.pressure_cpu_io));
            try js.objectField("pressure_memory");
            try js.write(@tagName(m.pressure_memory));
            try js.objectField("pressure_disk");
            try js.write(@tagName(m.pressure_disk));
            try js.objectField("tunnel_path");
            try js.write(@tagName(m.tunnel_path));
            try js.objectField("tunnel_rtt_ms");
            try js.write(m.tunnel_rtt_ms);
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("cpu={d}‰ ram={d}/{d}MB disk_free={d}MB pressure=({s},{s},{s}) tunnel={s}\n", .{
                m.cpu_permille,
                m.ram_used_bytes / (1024 * 1024),
                m.ram_total_bytes / (1024 * 1024),
                m.disk_free_bytes / (1024 * 1024),
                @tagName(m.pressure_cpu_io),
                @tagName(m.pressure_memory),
                @tagName(m.pressure_disk),
                @tagName(m.tunnel_path),
            });
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "sync")) {
        var peer_opt: ?core.NodeId = null;
        var session_arg: ?[]const u8 = null;
        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--peer")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                peer_opt = try core.NodeId.fromHex(rest[i + 1]);
                i += 2;
            } else if (std.mem.eql(u8, rest[i], "--session")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                session_arg = rest[i + 1];
                i += 2;
            } else {
                return error.InvalidArgument;
            }
        }
        const sid: ?core.SessionId = if (session_arg != null) try resolveSessionId(ctx, cli, session_arg) else null;
        var res = cli.nodeSync(peer_opt, sid) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("local_node");
            try common.writeIdHex(&js, res.value.local_node);
            try js.objectField("latest_seq");
            try js.write(res.value.latest_seq);
            try js.objectField("peers");
            try js.beginArray();
            for (res.value.peers) |pr| {
                try js.beginObject();
                try js.objectField("peer");
                try common.writeIdHex(&js, pr.peer);
                try js.objectField("last_synced_seq");
                try js.write(pr.last_synced_seq);
                try js.objectField("pending_events");
                try js.write(pr.pending_events);
                try js.objectField("conflict_count");
                try js.write(pr.conflict_count);
                try js.endObject();
            }
            try js.endArray();
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("node={f} latest_seq={d} peers={d}\n", .{
                res.value.local_node,
                res.value.latest_seq,
                res.value.peers.len,
            });
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "revoke")) {
        var grant_arg: ?[]const u8 = null;
        var actor_arg: ?[]const u8 = null;
        var reason_opt: ?[]const u8 = null;
        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--actor")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                actor_arg = rest[i + 1];
                i += 2;
            } else if (std.mem.eql(u8, rest[i], "--reason")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                reason_opt = rest[i + 1];
                i += 2;
            } else if (grant_arg == null) {
                grant_arg = rest[i];
                i += 1;
            } else {
                return error.InvalidArgument;
            }
        }
        if ((grant_arg == null) == (actor_arg == null)) return error.InvalidArgument;
        const target: protocol.RevokeTarget = if (actor_arg) |aa|
            .{ .actor_id = try core.ActorId.fromHex(aa) }
        else
            .{ .grant_id = try core.GrantId.fromHex(grant_arg.?) };

        var res = cli.grantRevoke(target, reason_opt) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("revoked_ms");
            try js.write(res.value.revoked_ms);
            try js.objectField("reason");
            try js.write(res.value.reason);
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("revoked at {d}\n", .{res.value.revoked_ms});
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "revocations")) {
        if (rest.len != 0) return error.InvalidArgument;
        var res = cli.grantListRevocations() catch |err| return common.writeClientError(ctx, json, cli, err);
        defer res.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("revocations");
            try js.beginArray();
            for (res.value) |r| {
                try js.beginObject();
                switch (r.target) {
                    .grant_id => |gid| {
                        try js.objectField("grant_id");
                        try common.writeIdHex(&js, gid);
                    },
                    .actor_id => |aid| {
                        try js.objectField("actor_id");
                        try common.writeIdHex(&js, aid);
                    },
                }
                try js.objectField("revoked_ms");
                try js.write(r.revoked_ms);
                try js.objectField("reason");
                try js.write(r.reason);
                try js.endObject();
            }
            try js.endArray();
            try common.closeJsonLine(&js);
        } else {
            for (res.value) |r| {
                switch (r.target) {
                    .grant_id => |gid| try ctx.stdout.print("grant={f}  revoked_ms={d}\n", .{ gid, r.revoked_ms }),
                    .actor_id => |aid| try ctx.stdout.print("actor={f}  revoked_ms={d}\n", .{ aid, r.revoked_ms }),
                }
            }
        }
        return common.ExitCode.ok;
    }

    return error.InvalidArgument;
}
