//! `octoii grep`, `octoii top`, `octoii export` (asciicast v2), `octoii tab`,
//! and `octoii split` (with expected_rev CAS layout updates, RFC-0003 / RFC-0005).

const std = @import("std");
const args_mod = @import("args.zig");
const client = @import("../client/root.zig");
const common = @import("common.zig");
const core = @import("../core/root.zig");
const daemon = @import("../daemon/root.zig");
const layout = @import("../layout/root.zig");
const ops = @import("ops.zig");
const protocol = @import("../protocol/root.zig");
const vault_proxy = @import("../vault_proxy/root.zig");

// =============================================================================
// `octoii grep`
// =============================================================================

pub fn cmdGrep(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdGrepInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdGrepInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    var target_arg: ?[]const u8 = null;
    var pattern_arg: ?[]const u8 = null;
    var regex = false;
    var case_insensitive = false;
    var context: u8 = 0;
    var max_matches: u16 = core.GrepQuery.default_max_matches;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--regex")) {
            regex = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "-i") or std.mem.eql(u8, a, "--ignore-case")) {
            case_insensitive = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "-C")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            const val = try args_mod.parseU32Arg(args[i + 1]);
            context = @intCast(@min(val, std.math.maxInt(u8)));
            i += 2;
        } else if (std.mem.eql(u8, a, "--max")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            max_matches = try args_mod.parseU16Arg(args[i + 1]);
            if (max_matches == 0) return error.InvalidArgument;
            i += 2;
        } else if (std.mem.startsWith(u8, a, "-")) {
            return error.InvalidArgument;
        } else if (target_arg == null) {
            target_arg = a;
            i += 1;
        } else if (pattern_arg == null) {
            pattern_arg = a;
            i += 1;
        } else {
            return error.InvalidArgument;
        }
    }

    const tgt_str = target_arg orelse return error.InvalidArgument;
    const pattern = pattern_arg orelse return error.InvalidArgument;
    if (pattern.len == 0) return error.InvalidArgument;

    const cli = try ops.connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    const rp = try ops.resolveProcWithSession(ctx, cli, tgt_str);
    var res = cli.procGrep(rp.instance, .{
        .pattern = pattern,
        .regex = regex,
        .case_insensitive = case_insensitive,
        .context_before = context,
        .context_after = context,
        .max_matches = max_matches,
    }) catch |err| return common.writeClientError(ctx, json, cli, err);
    defer res.deinit();

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("proc");
        try common.writeProcInstanceJson(&js, res.value.target);
        try js.objectField("total_matches");
        try js.write(res.value.total_matches);
        try js.objectField("matches");
        try js.beginArray();
        for (res.value.matches) |m| {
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
        for (res.value.matches) |m| {
            const sep: u8 = if (m.is_match) ':' else '-';
            try ctx.stdout.print("{d}{c} {s}\n", .{ m.line, sep, m.text });
        }
    }
    return common.ExitCode.ok;
}

// =============================================================================
// `octoii top`
// =============================================================================

pub fn cmdTop(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdTopInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdTopInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    if (args.len != 0) return error.InvalidArgument;

    const cli = try ops.connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    var metrics = cli.nodeMetrics() catch |err| return common.writeClientError(ctx, json, cli, err);
    defer metrics.deinit();
    var sessions = cli.sessionList(false, false) catch |err| return common.writeClientError(ctx, json, cli, err);
    defer sessions.deinit();
    var procs = cli.procList(null, false) catch |err| return common.writeClientError(ctx, json, cli, err);
    defer procs.deinit();

    const m = metrics.value;
    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("metrics");
        try js.beginObject();
        try js.objectField("cpu_permille");
        try js.write(m.cpu_permille);
        try js.objectField("ram_used_bytes");
        try js.write(m.ram_used_bytes);
        try js.objectField("ram_total_bytes");
        try js.write(m.ram_total_bytes);
        try js.objectField("swap_used_bytes");
        try js.write(m.swap_used_bytes);
        try js.objectField("swap_total_bytes");
        try js.write(m.swap_total_bytes);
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
        try js.endObject();

        try js.objectField("active_session_count");
        try js.write(sessions.value.len);
        try js.objectField("active_proc_count");
        try js.write(procs.value.len);

        try js.objectField("sessions");
        try js.beginArray();
        for (sessions.value) |s| try common.writeJsonSession(&js, s);
        try js.endArray();

        try js.objectField("procs");
        try js.beginArray();
        for (procs.value) |p| try common.writeJsonProc(&js, p);
        try js.endArray();

        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print(
            "CPU: {d}‰  RAM: {d}/{d} MiB  Swap: {d}/{d} MiB  DiskFree: {d}/{d} MiB\n",
            .{
                m.cpu_permille,
                m.ram_used_bytes / (1024 * 1024),
                m.ram_total_bytes / (1024 * 1024),
                m.swap_used_bytes / (1024 * 1024),
                m.swap_total_bytes / (1024 * 1024),
                m.disk_free_bytes / (1024 * 1024),
                m.disk_total_bytes / (1024 * 1024),
            },
        );
        try ctx.stdout.print(
            "Pressure: cpu_io={s} memory={s} disk={s}  Tunnel: path={s}",
            .{
                @tagName(m.pressure_cpu_io),
                @tagName(m.pressure_memory),
                @tagName(m.pressure_disk),
                @tagName(m.tunnel_path),
            },
        );
        if (m.tunnel_rtt_ms) |rtt| {
            try ctx.stdout.print(" rtt={d}ms", .{rtt});
        }
        try ctx.stdout.print("\nActive: {d} session(s), {d} proc(s)\n", .{ sessions.value.len, procs.value.len });
        for (procs.value) |p| {
            try ctx.stdout.print("  proc={f}  session={f}  cmd={s}\n", .{
                p.instance,
                p.session_id,
                p.program,
            });
        }
    }
    return common.ExitCode.ok;
}

// =============================================================================
// `octoii export` (asciicast v2)
// =============================================================================

pub fn cmdExport(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdExportInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdExportInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    _ = json;
    var target_arg: ?[]const u8 = null;
    var lines: u32 = 1000;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--lines") or std.mem.eql(u8, a, "-n")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            lines = try args_mod.parseU32Arg(args[i + 1]);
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
    var res = cli.procRead(rp.instance, lines > 0, lines) catch |err| return common.writeClientError(ctx, false, cli, err);
    defer res.deinit();

    const snap = res.value;
    const width: u16 = if (snap.cols > 0) snap.cols else 80;
    const height: u16 = if (snap.rows > 0) snap.rows else 24;
    const timestamp_secs: u64 = common.nowRealMs(ctx.io) / 1000;

    // Header line (asciicast v2)
    var js: std.json.Stringify = .{ .writer = ctx.stdout, .options = .{} };
    try js.beginObject();
    try js.objectField("version");
    try js.write(@as(u8, 2));
    try js.objectField("width");
    try js.write(width);
    try js.objectField("height");
    try js.write(height);
    try js.objectField("timestamp");
    try js.write(timestamp_secs);
    try js.endObject();
    try ctx.stdout.writeByte('\n');

    if (snap.history_tail) |ht| {
        if (ht.len > 0) try writeAsciicastEvent(ctx.stdout, 0.0, ht);
    }
    if (snap.visible_text.len > 0) {
        try writeAsciicastEvent(ctx.stdout, 0.0, snap.visible_text);
    }
    return common.ExitCode.ok;
}

fn writeAsciicastEvent(w: *std.Io.Writer, ts: f64, data: []const u8) !void {
    var js: std.json.Stringify = .{ .writer = w, .options = .{} };
    try js.beginArray();
    try js.write(ts);
    try js.write("o");
    try js.write(data);
    try js.endArray();
    try w.writeByte('\n');
}

// =============================================================================
// `octoii tab` & `octoii split`
// =============================================================================

fn parseTabIdArg(raw: []const u8) error{InvalidArgument}!layout.TabId {
    const trimmed = if (std.mem.startsWith(u8, raw, "tab-")) raw["tab-".len..] else raw;
    const num = try args_mod.parseU64Arg(trimmed);
    if (num == 0) return error.InvalidArgument;
    return layout.TabId.init(num);
}

fn parsePaneIdArg(raw: []const u8) error{InvalidArgument}!layout.PaneId {
    const trimmed = if (std.mem.startsWith(u8, raw, "pane-")) raw["pane-".len..] else raw;
    const num = try args_mod.parseU64Arg(trimmed);
    if (num == 0) return error.InvalidArgument;
    return layout.PaneId.init(num);
}

fn loadSessionLayout(gpa: std.mem.Allocator, sess: core.Session) !layout.SessionLayout {
    if (sess.metadata.len == 0) {
        return layout.SessionLayout.init(sess.id);
    }
    return try layout.SessionLayout.fromMetadataBytes(gpa, sess.metadata);
}

fn commitSessionLayout(
    cli: *client.OctoiiClient,
    gpa: std.mem.Allocator,
    sess: core.Session,
    sl: *const layout.SessionLayout,
) !client.Owned(core.Session) {
    try sl.validate(gpa);
    const meta = try sl.toMetadataBytes(gpa);
    defer gpa.free(meta);

    return try cli.sessionUpdateMetadata(.{
        .session_id = sess.id,
        .expected_rev = sess.rev,
        .metadata = protocol.Bytes.init(meta),
    });
}

fn findTabById(sl: *const layout.SessionLayout, tab_id: layout.TabId) ?*const layout.TabLayout {
    for (sl.tabs.items) |*t| {
        if (t.id == tab_id) return t;
    }
    return null;
}

pub fn cmdTab(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdTabInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdTabInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    if (args.len == 0) return error.InvalidArgument;
    const sub = args[0];
    const rest = args[1..];

    const cli = try ops.connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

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

        const sid = try ops.resolveSessionId(ctx, cli, session_arg);
        var sess_owned = cli.sessionGet(sid) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer sess_owned.deinit();

        var sl = try loadSessionLayout(ctx.gpa, sess_owned.value);
        defer sl.deinit(ctx.gpa);

        if (json) {
            const raw_meta = try sl.toMetadataBytes(ctx.gpa);
            defer ctx.gpa.free(raw_meta);
            const parsed_meta = try std.json.parseFromSlice(std.json.Value, ctx.gpa, raw_meta, .{});
            defer parsed_meta.deinit();

            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("session_id");
            try common.writeIdHex(&js, sid);
            try js.objectField("rev");
            try js.write(sess_owned.value.rev);
            try js.objectField("active_tab");
            if (sl.active_tab) |t| try js.write(t.raw()) else try js.write(null);
            try js.objectField("layout");
            try js.write(parsed_meta.value);
            try js.objectField("tabs");
            try js.beginArray();
            for (sl.tabs.items) |tab| {
                const panes = try tab.flattenPanes(ctx.gpa);
                defer ctx.gpa.free(panes);

                try js.beginObject();
                try js.objectField("id");
                try js.write(tab.id.raw());
                try js.objectField("title");
                try js.write(tab.title);
                try js.objectField("active_pane");
                try js.write(tab.active_pane.raw());
                try js.objectField("pane_count");
                try js.write(panes.len);
                try js.objectField("panes");
                try js.beginArray();
                for (panes) |pn| {
                    try js.beginObject();
                    try js.objectField("pane_id");
                    try js.write(pn.pane_id.raw());
                    try js.objectField("proc_id");
                    try common.writeIdHex(&js, pn.proc_id);
                    try js.endObject();
                }
                try js.endArray();
                try js.endObject();
            }
            try js.endArray();
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("session={f} rev={d} tabs={d}\n", .{ sid, sess_owned.value.rev, sl.tabs.items.len });
            for (sl.tabs.items) |tab| {
                const panes = try tab.flattenPanes(ctx.gpa);
                defer ctx.gpa.free(panes);
                const active_mark: []const u8 = if (sl.active_tab != null and sl.active_tab.? == tab.id) "*" else " ";
                try ctx.stdout.print("{s} tab-{d} title={s} active=pane-{d} panes={d}\n", .{
                    active_mark,
                    tab.id.raw(),
                    tab.title,
                    tab.active_pane.raw(),
                    panes.len,
                });
            }
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "new")) {
        var session_arg: ?[]const u8 = null;
        var title: []const u8 = "tab";
        var proc_arg: ?[]const u8 = null;

        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--session")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                session_arg = rest[i + 1];
                i += 2;
            } else if (std.mem.eql(u8, rest[i], "--title")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                title = rest[i + 1];
                i += 2;
            } else if (std.mem.eql(u8, rest[i], "--proc")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                proc_arg = rest[i + 1];
                i += 2;
            } else {
                return error.InvalidArgument;
            }
        }

        const sid = try ops.resolveSessionId(ctx, cli, session_arg);
        var sess_owned = cli.sessionGet(sid) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer sess_owned.deinit();

        var sl = try loadSessionLayout(ctx.gpa, sess_owned.value);
        defer sl.deinit(ctx.gpa);

        var spawned_inst: ?core.ProcInstance = null;
        const proc_id: core.ProcId = if (proc_arg) |pa| blk: {
            const rp = try ops.resolveProcWithSession(ctx, cli, pa);
            if (!rp.session_id.eql(sid)) return error.InvalidArgument;
            break :blk rp.instance.proc_id;
        } else blk: {
            const inst = cli.procSpawn(.{
                .session_id = sid,
                .io = .pty,
                .program = "/bin/sh",
                .args = &.{"-i"},
            }, null) catch |err| return common.writeClientError(ctx, json, cli, err);
            spawned_inst = inst;
            break :blk inst.proc_id;
        };

        const opened = try sl.openTab(ctx.gpa, title, proc_id);
        var updated = commitSessionLayout(cli, ctx.gpa, sess_owned.value, &sl) catch |err| {
            if (spawned_inst) |si| cli.procStop(si, .kill, true) catch {};
            return common.writeClientError(ctx, json, cli, err);
        };
        defer updated.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("session_id");
            try common.writeIdHex(&js, sid);
            try js.objectField("rev");
            try js.write(updated.value.rev);
            try js.objectField("tab_id");
            try js.write(opened.tab_id.raw());
            try js.objectField("pane_id");
            try js.write(opened.pane_id.raw());
            try js.objectField("proc_id");
            try common.writeIdHex(&js, proc_id);
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("tab-{d} pane-{d} rev={d}\n", .{
                opened.tab_id.raw(),
                opened.pane_id.raw(),
                updated.value.rev,
            });
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "focus") or std.mem.eql(u8, sub, "rm")) {
        const is_focus = std.mem.eql(u8, sub, "focus");
        var session_arg: ?[]const u8 = null;
        var tab_arg: ?[]const u8 = null;

        var i: usize = 0;
        while (i < rest.len) {
            if (std.mem.eql(u8, rest[i], "--session")) {
                if (i + 1 >= rest.len) return error.MissingFlagValue;
                session_arg = rest[i + 1];
                i += 2;
            } else if (std.mem.startsWith(u8, rest[i], "-")) {
                return error.InvalidArgument;
            } else if (tab_arg == null) {
                tab_arg = rest[i];
                i += 1;
            } else {
                return error.InvalidArgument;
            }
        }

        const tab_id = try parseTabIdArg(tab_arg orelse return error.InvalidArgument);
        const sid = try ops.resolveSessionId(ctx, cli, session_arg);
        var sess_owned = cli.sessionGet(sid) catch |err| return common.writeClientError(ctx, json, cli, err);
        defer sess_owned.deinit();

        var sl = try loadSessionLayout(ctx.gpa, sess_owned.value);
        defer sl.deinit(ctx.gpa);

        if (is_focus) {
            try sl.focusTab(tab_id);
        } else {
            try sl.closeTab(ctx.gpa, tab_id);
        }

        var updated = commitSessionLayout(cli, ctx.gpa, sess_owned.value, &sl) catch |err| {
            return common.writeClientError(ctx, json, cli, err);
        };
        defer updated.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("session_id");
            try common.writeIdHex(&js, sid);
            try js.objectField("tab_id");
            try js.write(tab_id.raw());
            try js.objectField("rev");
            try js.write(updated.value.rev);
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("{s} tab-{d} rev={d}\n", .{ sub, tab_id.raw(), updated.value.rev });
        }
        return common.ExitCode.ok;
    }

    return error.InvalidArgument;
}

pub fn cmdSplit(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) u8 {
    return cmdSplitInner(ctx, json, sock_path, node_override, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdSplitInner(
    ctx: common.RunContext,
    json: bool,
    sock_path: []const u8,
    node_override: ?[]const u8,
    args: []const []const u8,
) !u8 {
    var axis_opt: ?layout.SplitAxis = null;
    var session_arg: ?[]const u8 = null;
    var tab_arg: ?[]const u8 = null;
    var pane_arg: ?[]const u8 = null;
    var no_focus = false;
    var ratio_permille: u16 = layout.DEFAULT_RATIO_PERMILLE;
    var cmd_argv: []const []const u8 = &.{};

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--")) {
            cmd_argv = args[i + 1 ..];
            break;
        } else if (std.mem.eql(u8, a, "--right")) {
            if (axis_opt != null and axis_opt.? != .horizontal) return error.InvalidArgument;
            axis_opt = .horizontal;
            i += 1;
        } else if (std.mem.eql(u8, a, "--below")) {
            if (axis_opt != null and axis_opt.? != .vertical) return error.InvalidArgument;
            axis_opt = .vertical;
            i += 1;
        } else if (std.mem.eql(u8, a, "--session")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            session_arg = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--tab")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            tab_arg = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--pane")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            pane_arg = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--no-focus")) {
            no_focus = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--ratio")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            ratio_permille = try args_mod.parseU16Arg(args[i + 1]);
            i += 2;
        } else {
            return error.InvalidArgument;
        }
    }

    const axis = axis_opt orelse return error.InvalidArgument;
    if (ratio_permille < layout.MIN_RATIO_PERMILLE or ratio_permille > layout.MAX_RATIO_PERMILLE) {
        return error.InvalidRatio;
    }
    if (cmd_argv.len == 0 or cmd_argv[0].len == 0) return error.InvalidArgument;

    const cli = try ops.connectClient(ctx, sock_path, node_override);
    defer cli.deinit();

    const sid = try ops.resolveSessionId(ctx, cli, session_arg);
    var sess_owned = cli.sessionGet(sid) catch |err| return common.writeClientError(ctx, json, cli, err);
    defer sess_owned.deinit();

    var sl = try loadSessionLayout(ctx.gpa, sess_owned.value);
    defer sl.deinit(ctx.gpa);

    const target_pane: ?layout.PaneId = if (pane_arg) |p_raw| blk: {
        break :blk try parsePaneIdArg(p_raw);
    } else if (tab_arg) |t_raw| blk: {
        const tid = try parseTabIdArg(t_raw);
        const tab = findTabById(&sl, tid) orelse return error.TabNotFound;
        break :blk tab.active_pane;
    } else if (sl.active_tab) |tid| blk: {
        const tab = findTabById(&sl, tid) orelse return error.TabNotFound;
        break :blk tab.active_pane;
    } else null;

    // Validate explicit target pane BEFORE spawning child proc.
    var prev_active_pane: ?layout.PaneId = null;
    const prev_active_tab = sl.active_tab;
    if (target_pane) |tp| {
        var found = false;
        for (sl.tabs.items) |t| {
            if (t.root.containsPane(tp)) {
                found = true;
                prev_active_pane = t.active_pane;
                break;
            }
        }
        if (!found) return error.PaneNotFound;
    }

    const inst = cli.procSpawn(.{
        .session_id = sid,
        .io = .pty,
        .program = cmd_argv[0],
        .args = cmd_argv[1..],
    }, null) catch |err| return common.writeClientError(ctx, json, cli, err);

    const new_pane_id: layout.PaneId = if (target_pane) |tp| blk: {
        const p = sl.splitPane(ctx.gpa, tp, axis, ratio_permille, inst.proc_id) catch |err| {
            cli.procStop(inst, .kill, true) catch {};
            return err;
        };
        if (no_focus) {
            if (prev_active_pane) |pp| sl.focusPane(pp) catch {};
            if (prev_active_tab) |pt| sl.focusTab(pt) catch {};
        }
        break :blk p;
    } else blk: {
        const opened = sl.openTab(ctx.gpa, "main", inst.proc_id) catch |err| {
            cli.procStop(inst, .kill, true) catch {};
            return err;
        };
        break :blk opened.pane_id;
    };

    var updated = commitSessionLayout(cli, ctx.gpa, sess_owned.value, &sl) catch |err| {
        cli.procStop(inst, .kill, true) catch {};
        return common.writeClientError(ctx, json, cli, err);
    };
    defer updated.deinit();

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("session_id");
        try common.writeIdHex(&js, sid);
        try js.objectField("rev");
        try js.write(updated.value.rev);
        try js.objectField("pane_id");
        try js.write(new_pane_id.raw());
        try js.objectField("axis");
        try js.write(axis.asStr());
        try js.objectField("ratio_permille");
        try js.write(ratio_permille);
        try js.objectField("focused");
        try js.write(!no_focus);
        try js.objectField("proc");
        try common.writeProcInstanceJson(&js, inst);
        try js.objectField("proc_id");
        try common.writeIdHex(&js, inst.proc_id);
        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print("split {s} pane-{d} proc={f} rev={d}\n", .{
            axis.asStr(),
            new_pane_id.raw(),
            inst,
            updated.value.rev,
        });
    }
    return common.ExitCode.ok;
}

// =============================================================================
// Tests
// =============================================================================

test "grep, top, export (asciicast v2), tab new/ls, and split CAS E2E over UDS daemon" {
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
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-lay-{s}.sock", .{sock_hex});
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
            .node_name = "layout-cli-node",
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

    // Open session
    const sess_hex = blk: {
        const res = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "session", "open", "--title", "layout-cli", "--cwd", work_abs }, "");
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

    // Spawn PTY emitting searchable lines
    const proc_hex = blk: {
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
            "printf 'alpha line\\nHIT_PATTERN_99 here\\nomega line\\n'; sleep 0.1; exit 0",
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
    defer gpa.free(proc_hex);

    // Wait for exit so scrollback is complete
    const wait_res = try cli_root.runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "wait", proc_hex[0..12], "--until", "exit", "--timeout-ms", "4000" }, "");
    defer gpa.free(wait_res.stdout);
    defer gpa.free(wait_res.stderr);
    try std.testing.expectEqual(@as(u8, 0), wait_res.code);

    // 1. `grep`
    {
        const gr = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "grep", proc_hex[0..12], "hit_pattern_[0-9]+", "--regex", "-i", "-C", "1" }, "");
        defer gpa.free(gr.stdout);
        defer gpa.free(gr.stderr);
        try std.testing.expectEqual(@as(u8, 0), gr.code);
        try std.testing.expect(std.mem.indexOf(u8, gr.stdout, "HIT_PATTERN_99") != null);
        try std.testing.expect(std.mem.indexOf(u8, gr.stdout, "alpha line") != null);
    }

    // 2. `top --json`
    {
        const tr = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "top" }, "");
        defer gpa.free(tr.stdout);
        defer gpa.free(tr.stderr);
        try std.testing.expectEqual(@as(u8, 0), tr.code);
        try std.testing.expect(std.mem.indexOf(u8, tr.stdout, "\"pressure_memory\":") != null);
        try std.testing.expect(std.mem.indexOf(u8, tr.stdout, "\"active_session_count\":1") != null);
    }

    // 3. `export` -> verify every NDJSON line is valid asciicast v2 JSON
    {
        const ex = try cli_root.runCliCapture(io, gpa, &env, &.{ "--sock", sock_path, "export", proc_hex[0..12], "--lines", "100" }, "");
        defer gpa.free(ex.stdout);
        defer gpa.free(ex.stderr);
        try std.testing.expectEqual(@as(u8, 0), ex.code);

        var line_it = std.mem.splitScalar(u8, std.mem.trimEnd(u8, ex.stdout, "\r\n"), '\n');
        const header_line = line_it.next().?;
        const hdr_parsed = try std.json.parseFromSlice(std.json.Value, gpa, header_line, .{});
        defer hdr_parsed.deinit();
        try std.testing.expectEqual(@as(i64, 2), hdr_parsed.value.object.get("version").?.integer);
        try std.testing.expect(hdr_parsed.value.object.get("width").?.integer > 0);
        try std.testing.expect(hdr_parsed.value.object.get("height").?.integer > 0);

        var saw_event = false;
        while (line_it.next()) |ev_line| {
            if (ev_line.len == 0) continue;
            const ev_parsed = try std.json.parseFromSlice(std.json.Value, gpa, ev_line, .{});
            defer ev_parsed.deinit();
            try std.testing.expect(ev_parsed.value == .array);
            try std.testing.expectEqual(@as(usize, 3), ev_parsed.value.array.items.len);
            try std.testing.expectEqualStrings("o", ev_parsed.value.array.items[1].string);
            saw_event = true;
        }
        try std.testing.expect(saw_event);
        try std.testing.expect(std.mem.indexOf(u8, ex.stdout, "HIT_PATTERN_99") != null);
    }

    // 4. `tab new` + `split --right -- /bin/sh -c "sleep 2"` + `tab ls --json` -> CAS rev & SplitTree validation
    {
        const tnew = try cli_root.runCliCapture(io, gpa, &env, &.{
            "--json",
            "--sock",
            sock_path,
            "tab",
            "new",
            "--session",
            sess_hex,
            "--title",
            "work-tab",
            "--proc",
            proc_hex[0..12],
        }, "");
        defer gpa.free(tnew.stdout);
        defer gpa.free(tnew.stderr);
        try std.testing.expectEqual(@as(u8, 0), tnew.code);
        try std.testing.expect(std.mem.indexOf(u8, tnew.stdout, "\"rev\":2") != null);

        const sp = try cli_root.runCliCapture(io, gpa, &env, &.{
            "--json",
            "--sock",
            sock_path,
            "split",
            "--right",
            "--session",
            sess_hex,
            "--ratio",
            "600",
            "--",
            "/bin/sh",
            "-c",
            "sleep 2",
        }, "");
        defer gpa.free(sp.stdout);
        defer gpa.free(sp.stderr);
        try std.testing.expectEqual(@as(u8, 0), sp.code);
        try std.testing.expect(std.mem.indexOf(u8, sp.stdout, "\"rev\":3") != null);
        try std.testing.expect(std.mem.indexOf(u8, sp.stdout, "\"axis\":\"horizontal\"") != null);

        const tls = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "--sock", sock_path, "tab", "ls", "--session", sess_hex }, "");
        defer gpa.free(tls.stdout);
        defer gpa.free(tls.stderr);
        try std.testing.expectEqual(@as(u8, 0), tls.code);
        try std.testing.expect(std.mem.indexOf(u8, tls.stdout, "\"rev\":3") != null);
        try std.testing.expect(std.mem.indexOf(u8, tls.stdout, "\"pane_count\":2") != null);

        // Parse and validate persisted SessionLayout metadata via `layout.SessionLayout`
        var cli = try client.OctoiiClient.connectUnix(io, gpa, sock_path, .{});
        defer cli.deinit();
        const sid = try core.SessionId.fromHex(sess_hex);
        var s_get = try cli.sessionGet(sid);
        defer s_get.deinit();
        try std.testing.expectEqual(@as(u64, 3), s_get.value.rev);
        var sl = try layout.SessionLayout.fromMetadataBytes(gpa, s_get.value.metadata);
        defer sl.deinit(gpa);
        try std.testing.expectEqual(@as(usize, 1), sl.tabs.items.len);
        const panes = try sl.tabs.items[0].flattenPanes(gpa);
        defer gpa.free(panes);
        try std.testing.expectEqual(@as(usize, 2), panes.len);
    }
}
