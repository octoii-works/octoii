//! `octoii daemon`: Ring-0 Microkernel + UDS + optional E2EE QUIC daemon runner.

const std = @import("std");
const builtin = @import("builtin");
const args_mod = @import("args.zig");
const common = @import("common.zig");
const core = @import("../core/root.zig");
const daemon = @import("../daemon/root.zig");
const sandbox = @import("../sandbox/root.zig");
const storage = @import("../storage/root.zig");
const tunnel = @import("../tunnel/tunnel.zig");
const vault_proxy = @import("../vault_proxy/root.zig");

var g_signal_stop: std.atomic.Value(bool) = .init(false);

fn onShutdownSignal(_: std.posix.SIG) callconv(.c) void {
    g_signal_stop.store(true, .release);
}

pub fn cmdDaemon(ctx: common.RunContext, json: bool, sock_path: []const u8, args: []const []const u8) u8 {
    return cmdDaemonInner(ctx, json, sock_path, args) catch |err| {
        const msg = switch (err) {
            error.MissingFlagValue => "missing value for daemon option",
            error.InvalidArgument => "invalid daemon argument",
            error.CorruptIdentity => "identity.ed25519 has unexpected length (expected 32 bytes)",
            error.PathTooLong => "daemon socket path exceeds UNIX sun_path limit",
            else => @errorName(err),
        };
        common.writeError(ctx, json, @errorName(err), msg);
        return common.exitCodeForError(err);
    };
}

fn cmdDaemonInner(ctx: common.RunContext, json: bool, sock_path: []const u8, args: []const []const u8) !u8 {
    if (args.len > 0) {
        if (std.mem.eql(u8, args[0], "install")) {
            return try cmdDaemonInstall(ctx, json, sock_path, args[1..]);
        }
        if (std.mem.eql(u8, args[0], "uninstall")) {
            return try cmdDaemonUninstall(ctx, json, args[1..]);
        }
    }

    var data_dir_opt: ?[]const u8 = null;
    var node_name_opt: ?[]const u8 = null;
    var enable_quic = false;
    var enable_ice = false;
    var enable_vault_proxy = false;
    var guard_ms: u64 = 500;
    var notify_only = false;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--data-dir")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            data_dir_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--name")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            node_name_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--quic")) {
            enable_quic = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--ice")) {
            enable_quic = true;
            enable_ice = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--vault-proxy")) {
            enable_vault_proxy = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--guard-ms")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            guard_ms = try args_mod.parseU64Arg(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--notify-only")) {
            notify_only = true;
            i += 1;
        } else {
            return error.InvalidArgument;
        }
    }

    const data_dir = try args_mod.resolveDataDir(ctx.arena, ctx.env, data_dir_opt);
    try ensureDirExists(ctx.io, data_dir);

    var root_dir = try std.Io.Dir.cwd().openDir(ctx.io, data_dir, .{ .iterate = true });
    defer root_dir.close(ctx.io);

    // Ensure UDS parent directory exists when nested (handles symlinked dirs like /tmp on macOS).
    if (std.mem.lastIndexOfScalar(u8, sock_path, '/')) |slash| {
        if (slash > 0) {
            try ensureDirExists(ctx.io, sock_path[0..slash]);
        }
    }

    var seed: tunnel.SecretSeed = try loadOrCreateIdentitySeed(ctx.io, ctx.gpa, root_dir);
    defer std.crypto.secureZero(u8, &seed);

    var kp = try std.crypto.sign.Ed25519.KeyPair.generateDeterministic(seed);
    defer std.crypto.secureZero(u8, &kp.secret_key.bytes);

    const node_id = core.NodeId.fromPublicKey(kp.public_key);
    const owner_actor = node_id.toActorId();

    const node_name = if (node_name_opt) |n| blk: {
        if (n.len == 0) return error.InvalidArgument;
        break :blk n;
    } else blk: {
        var hbuf: [std.posix.HOST_NAME_MAX]u8 = undefined;
        const host = std.posix.gethostname(&hbuf) catch "octoii-node";
        break :blk try ctx.arena.dupe(u8, if (host.len > 0) host else "octoii-node");
    };

    var vault_store = vault_proxy.VaultStore.init(ctx.gpa);
    defer vault_store.deinit();

    var http_client: std.http.Client = .{
        .allocator = ctx.gpa,
        .io = ctx.io,
    };
    defer http_client.deinit();
    var std_transport: vault_proxy.StdHttpTransport = .{ .client = &http_client };

    const data_dir_z = try ctx.arena.dupeSentinel(u8, data_dir, 0);
    var probe: daemon.pressure.SystemPressureProbe = .{
        .mount_path = data_dir_z,
    };

    const env_keys = ctx.env.keys();
    const env_vals = ctx.env.values();
    const host_env = try ctx.arena.alloc(sandbox.EnvPair, env_keys.len);
    for (env_keys, env_vals, 0..) |k, v, idx| {
        host_env[idx] = .{ .key = k, .value = v };
    }

    var srv = try daemon.Daemon.start(ctx.io, ctx.gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = node_name,
            .server_version = args_mod.OCTOII_VERSION,
            .root_dir = root_dir,
            .vault_store = &vault_store,
            .transport = std_transport.transport(),
            .pressure_probe = probe.probe(),
            .host_env = host_env,
        },
        .uds_path = sock_path,
        .quic_seed = if (enable_quic) seed else null,
        .enable_quic = enable_quic,
        .enable_ice = enable_ice,
        .guard_interval_ms = guard_ms,
        .guard_notify_only = notify_only,
        .enable_vault_proxy_server = enable_vault_proxy,
    });
    defer srv.deinit();

    const quic_addr = try srv.quicAddrJson(ctx.arena);
    const vault_proxy_url = try srv.vaultProxyUrlAlloc(ctx.arena);

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("node_id");
        try common.writeIdHex(&js, node_id);
        try js.objectField("node_name");
        try js.write(node_name);
        try js.objectField("uds_path");
        try js.write(sock_path);
        try js.objectField("data_dir");
        try js.write(data_dir);
        try js.objectField("quic_enabled");
        try js.write(enable_quic);
        try js.objectField("quic_addr_json");
        try js.write(quic_addr);
        try js.objectField("vault_proxy_enabled");
        try js.write(enable_vault_proxy);
        try js.objectField("vault_proxy_url");
        try js.write(vault_proxy_url);
        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print("octoii daemon listening node={f} name={s} uds={s} data={s}", .{
            node_id,
            node_name,
            sock_path,
            data_dir,
        });
        if (quic_addr) |qa| {
            try ctx.stdout.print(" quic={s}", .{qa});
        }
        if (vault_proxy_url) |vpu| {
            try ctx.stdout.print(" vault_proxy={s}", .{vpu});
        }
        try ctx.stdout.writeByte('\n');
    }
    ctx.stdout.flush() catch {};

    var installed_signals = false;
    var old_int: std.posix.Sigaction = undefined;
    var old_term: std.posix.Sigaction = undefined;
    if (ctx.daemon_stop_flag == null) {
        g_signal_stop.store(false, .release);
        const sa: std.posix.Sigaction = .{
            .handler = .{ .handler = onShutdownSignal },
            .mask = std.posix.sigemptyset(),
            .flags = 0,
        };
        std.posix.sigaction(std.posix.SIG.INT, &sa, &old_int);
        std.posix.sigaction(std.posix.SIG.TERM, &sa, &old_term);
        installed_signals = true;
    }
    defer if (installed_signals) {
        std.posix.sigaction(std.posix.SIG.INT, &old_int, null);
        std.posix.sigaction(std.posix.SIG.TERM, &old_term, null);
    };

    while (true) {
        if (ctx.daemon_stop_flag) |flag| {
            if (flag.load(.acquire)) break;
        } else if (g_signal_stop.load(.acquire)) {
            break;
        }
        std.Io.sleep(ctx.io, .{ .nanoseconds = 50 * std.time.ns_per_ms }, .awake) catch break;
    }

    return common.ExitCode.ok;
}

pub fn ensureDirExists(io: std.Io, raw_path: []const u8) !void {
    const dir_path = std.mem.trimEnd(u8, raw_path, "/");
    if (dir_path.len == 0) return;
    if (std.Io.Dir.cwd().openDir(io, dir_path, .{})) |opened| {
        var dir = opened;
        dir.close(io);
        return;
    } else |err| switch (err) {
        error.FileNotFound => {},
        else => return err,
    }
    if (std.mem.lastIndexOfScalar(u8, dir_path, '/')) |slash| {
        if (slash > 0) try ensureDirExists(io, dir_path[0..slash]);
    }
    std.Io.Dir.cwd().createDir(io, dir_path, .default_dir) catch |err| switch (err) {
        error.PathAlreadyExists => {
            var dir = try std.Io.Dir.cwd().openDir(io, dir_path, .{});
            dir.close(io);
        },
        else => return err,
    };
}

pub fn loadOrCreateIdentitySeed(
    io: std.Io,
    gpa: std.mem.Allocator,
    root_dir: std.Io.Dir,
) !tunnel.SecretSeed {
    const rel_path = "identity.ed25519";
    if (storage.local.readFileAllocBounded(io, gpa, root_dir, rel_path, 64)) |buf| {
        defer {
            std.crypto.secureZero(u8, buf);
            gpa.free(buf);
        }
        if (buf.len != 32) return error.CorruptIdentity;
        return buf[0..32].*;
    } else |err| switch (err) {
        error.FileNotFound => {
            var seed: [32]u8 = undefined;
            errdefer std.crypto.secureZero(u8, &seed);
            io.random(&seed);
            try storage.writeFileAtomic0600(io, gpa, root_dir, rel_path, &seed);
            return seed;
        },
        else => return err,
    }
}

const ServicePlatform = enum {
    macos,
    linux,

    fn defaultForHost() ServicePlatform {
        return if (builtin.os.tag == .linux) .linux else .macos;
    }

    fn fromStr(s: []const u8) !ServicePlatform {
        if (std.mem.eql(u8, s, "macos") or std.mem.eql(u8, s, "darwin")) return .macos;
        if (std.mem.eql(u8, s, "linux")) return .linux;
        return error.InvalidArgument;
    }

    fn asStr(self: ServicePlatform) []const u8 {
        return switch (self) {
            .macos => "macos",
            .linux => "linux",
        };
    }
};

fn resolveServiceTargetPath(
    arena: std.mem.Allocator,
    env: *const std.process.Environ.Map,
    platform: ServicePlatform,
    output_opt: ?[]const u8,
) ![]const u8 {
    if (output_opt) |p| {
        if (p.len == 0) return error.InvalidArgument;
        return p;
    }
    switch (platform) {
        .macos => {
            const home = common.getEnvNonEmpty(env, "HOME") orelse "/tmp";
            return try std.fmt.allocPrint(arena, "{s}/Library/LaunchAgents/com.octoii.daemon.plist", .{std.mem.trimEnd(u8, home, "/")});
        },
        .linux => {
            if (common.getEnvNonEmpty(env, "XDG_CONFIG_HOME")) |xdg| {
                return try std.fmt.allocPrint(arena, "{s}/systemd/user/octoii-daemon.service", .{std.mem.trimEnd(u8, xdg, "/")});
            }
            const home = common.getEnvNonEmpty(env, "HOME") orelse "/tmp";
            return try std.fmt.allocPrint(arena, "{s}/.config/systemd/user/octoii-daemon.service", .{std.mem.trimEnd(u8, home, "/")});
        },
    }
}

fn writeXmlEscaped(w: *std.Io.Writer, raw: []const u8) !void {
    for (raw) |ch| {
        switch (ch) {
            '&' => try w.writeAll("&amp;"),
            '<' => try w.writeAll("&lt;"),
            '>' => try w.writeAll("&gt;"),
            '"' => try w.writeAll("&quot;"),
            else => try w.writeByte(ch),
        }
    }
}

fn writeSystemdArg(w: *std.Io.Writer, raw: []const u8) !void {
    const needs_quote = std.mem.indexOfAny(u8, raw, " \t\"\\") != null;
    if (!needs_quote) {
        try w.writeAll(raw);
        return;
    }
    try w.writeByte('"');
    for (raw) |ch| {
        if (ch == '"' or ch == '\\') try w.writeByte('\\');
        try w.writeByte(ch);
    }
    try w.writeByte('"');
}

fn renderServiceSpec(
    arena: std.mem.Allocator,
    platform: ServicePlatform,
    bin_path: []const u8,
    sock_path: []const u8,
    data_dir: []const u8,
    enable_quic: bool,
    enable_ice: bool,
    enable_vault_proxy: bool,
) ![]u8 {
    var aw: std.Io.Writer.Allocating = .init(arena);
    const w = &aw.writer;

    switch (platform) {
        .macos => {
            try w.writeAll(
                \\<?xml version="1.0" encoding="UTF-8"?>
                \\<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
                \\<plist version="1.0">
                \\<dict>
                \\  <key>Label</key>
                \\  <string>com.octoii.daemon</string>
                \\  <key>ProgramArguments</key>
                \\  <array>
                \\
            );
            const fixed_args = [_][]const u8{ bin_path, "--sock", sock_path, "daemon", "--data-dir", data_dir };
            for (fixed_args) |arg| {
                try w.writeAll("    <string>");
                try writeXmlEscaped(w, arg);
                try w.writeAll("</string>\n");
            }
            if (enable_quic) try w.writeAll("    <string>--quic</string>\n");
            if (enable_ice) try w.writeAll("    <string>--ice</string>\n");
            if (enable_vault_proxy) try w.writeAll("    <string>--vault-proxy</string>\n");
            try w.writeAll(
                \\  </array>
                \\  <key>RunAtLoad</key>
                \\  <true/>
                \\  <key>KeepAlive</key>
                \\  <true/>
                \\</dict>
                \\</plist>
                \\
            );
        },
        .linux => {
            try w.writeAll(
                \\[Unit]
                \\Description=Octoii Ring-0 Microkernel Daemon
                \\After=network-online.target
                \\
                \\[Service]
                \\Type=simple
                \\ExecStart=
            );
            const fixed_args = [_][]const u8{ bin_path, "--sock", sock_path, "daemon", "--data-dir", data_dir };
            for (fixed_args, 0..) |arg, idx| {
                if (idx > 0) try w.writeByte(' ');
                try writeSystemdArg(w, arg);
            }
            if (enable_quic) try w.writeAll(" --quic");
            if (enable_ice) try w.writeAll(" --ice");
            if (enable_vault_proxy) try w.writeAll(" --vault-proxy");
            try w.writeAll(
                \\
                \\Restart=on-failure
                \\RestartSec=2
                \\
                \\[Install]
                \\WantedBy=default.target
                \\
            );
        },
    }

    return try aw.toOwnedSlice();
}

fn cmdDaemonInstall(ctx: common.RunContext, json: bool, sock_path: []const u8, args: []const []const u8) !u8 {
    var dry_run = false;
    var output_opt: ?[]const u8 = null;
    var platform = ServicePlatform.defaultForHost();
    var data_dir_opt: ?[]const u8 = null;
    var bin_opt: ?[]const u8 = null;
    var enable_quic = false;
    var enable_ice = false;
    var enable_vault_proxy = false;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--dry-run")) {
            dry_run = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--output")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            output_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--platform")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            platform = try ServicePlatform.fromStr(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--data-dir")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            data_dir_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--bin")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            bin_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--quic")) {
            enable_quic = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--ice")) {
            enable_quic = true;
            enable_ice = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--vault-proxy")) {
            enable_vault_proxy = true;
            i += 1;
        } else {
            return error.InvalidArgument;
        }
    }

    const data_dir = try args_mod.resolveDataDir(ctx.arena, ctx.env, data_dir_opt);
    const target_path = try resolveServiceTargetPath(ctx.arena, ctx.env, platform, output_opt);
    const bin_path = if (bin_opt) |b| b else "octoii";

    const content = try renderServiceSpec(
        ctx.arena,
        platform,
        bin_path,
        sock_path,
        data_dir,
        enable_quic,
        enable_ice,
        enable_vault_proxy,
    );

    if (!dry_run) {
        if (std.mem.lastIndexOfScalar(u8, target_path, '/')) |slash| {
            if (slash > 0) try ensureDirExists(ctx.io, target_path[0..slash]);
        }
        var f = try std.Io.Dir.cwd().createFile(ctx.io, target_path, .{ .truncate = true });
        defer f.close(ctx.io);
        try f.writeStreamingAll(ctx.io, content);
    }

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("platform");
        try js.write(platform.asStr());
        try js.objectField("path");
        try js.write(target_path);
        try js.objectField("dry_run");
        try js.write(dry_run);
        try js.objectField("written");
        try js.write(!dry_run);
        try js.objectField("content");
        try js.write(content);
        try common.closeJsonLine(&js);
    } else if (dry_run) {
        try ctx.stdout.writeAll(content);
    } else {
        try ctx.stdout.print("installed {s} service at {s}\n", .{ platform.asStr(), target_path });
    }
    return common.ExitCode.ok;
}

fn cmdDaemonUninstall(ctx: common.RunContext, json: bool, args: []const []const u8) !u8 {
    var dry_run = false;
    var output_opt: ?[]const u8 = null;
    var platform = ServicePlatform.defaultForHost();

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--dry-run")) {
            dry_run = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--output")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            output_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--platform")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            platform = try ServicePlatform.fromStr(args[i + 1]);
            i += 2;
        } else {
            return error.InvalidArgument;
        }
    }

    const target_path = try resolveServiceTargetPath(ctx.arena, ctx.env, platform, output_opt);
    var removed = false;
    if (!dry_run) {
        if (std.Io.Dir.cwd().deleteFile(ctx.io, target_path)) |_| {
            removed = true;
        } else |err| switch (err) {
            error.FileNotFound => {},
            else => return err,
        }
    }

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("platform");
        try js.write(platform.asStr());
        try js.objectField("path");
        try js.write(target_path);
        try js.objectField("dry_run");
        try js.write(dry_run);
        try js.objectField("removed");
        try js.write(removed);
        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print("uninstall {s} ({s}) removed={}\n", .{ platform.asStr(), target_path, removed });
    }
    return common.ExitCode.ok;
}

// =============================================================================
// Tests
// =============================================================================

test "octoii daemon install/uninstall supports macOS launchd plist, Linux systemd unit, and --output" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;
    const cli_root = @import("root.zig");

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    const tmp_abs = try tmp.dir.realPathFileAlloc(io, ".", gpa);
    defer gpa.free(tmp_abs);

    var env: std.process.Environ.Map = .init(gpa);
    defer env.deinit();
    try env.put("HOME", tmp_abs);
    try env.put("OCTOII_DATA_DIR", tmp_abs);

    // 1. `--dry-run --platform macos`
    const mac = try cli_root.runCliCapture(io, gpa, &env, &.{
        "daemon",
        "install",
        "--dry-run",
        "--platform",
        "macos",
        "--vault-proxy",
    }, "");
    defer gpa.free(mac.stdout);
    defer gpa.free(mac.stderr);
    try std.testing.expectEqual(@as(u8, 0), mac.code);
    try std.testing.expect(std.mem.indexOf(u8, mac.stdout, "<string>com.octoii.daemon</string>") != null);
    try std.testing.expect(std.mem.indexOf(u8, mac.stdout, "<string>--vault-proxy</string>") != null);
    try std.testing.expect(std.mem.indexOf(u8, mac.stdout, "<key>RunAtLoad</key>") != null);

    // 2. `--dry-run --platform linux`
    const lin = try cli_root.runCliCapture(io, gpa, &env, &.{
        "daemon",
        "install",
        "--dry-run",
        "--platform",
        "linux",
        "--quic",
    }, "");
    defer gpa.free(lin.stdout);
    defer gpa.free(lin.stderr);
    try std.testing.expectEqual(@as(u8, 0), lin.code);
    try std.testing.expect(std.mem.indexOf(u8, lin.stdout, "[Unit]") != null);
    try std.testing.expect(std.mem.indexOf(u8, lin.stdout, "ExecStart=") != null);
    try std.testing.expect(std.mem.indexOf(u8, lin.stdout, "--quic") != null);
    try std.testing.expect(std.mem.indexOf(u8, lin.stdout, "WantedBy=default.target") != null);

    // 3. `--output <tmp>` install & uninstall
    const out_plist = try std.fmt.allocPrint(gpa, "{s}/LaunchAgents/com.octoii.daemon.plist", .{tmp_abs});
    defer gpa.free(out_plist);

    const inst = try cli_root.runCliCapture(io, gpa, &env, &.{
        "--json",
        "daemon",
        "install",
        "--platform",
        "macos",
        "--output",
        out_plist,
    }, "");
    defer gpa.free(inst.stdout);
    defer gpa.free(inst.stderr);
    try std.testing.expectEqual(@as(u8, 0), inst.code);
    try std.testing.expect(std.mem.indexOf(u8, inst.stdout, "\"written\":true") != null);

    const disk_bytes = try tmp.dir.readFileAlloc(io, "LaunchAgents/com.octoii.daemon.plist", gpa, .limited(16 * 1024));
    defer gpa.free(disk_bytes);
    try std.testing.expect(std.mem.indexOf(u8, disk_bytes, "<plist version=\"1.0\">") != null);

    const uninst = try cli_root.runCliCapture(io, gpa, &env, &.{
        "--json",
        "daemon",
        "uninstall",
        "--platform",
        "macos",
        "--output",
        out_plist,
    }, "");
    defer gpa.free(uninst.stdout);
    defer gpa.free(uninst.stderr);
    try std.testing.expectEqual(@as(u8, 0), uninst.code);
    try std.testing.expect(std.mem.indexOf(u8, uninst.stdout, "\"removed\":true") != null);
}

test "octoii daemon --vault-proxy exposes loopback vault_proxy_url in JSON startup banner" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;
    const cli_root = @import("root.zig");

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "data");
    const data_abs = try tmp.dir.realPathFileAlloc(io, "data", gpa);
    defer gpa.free(data_abs);

    var sock_rnd: [8]u8 = undefined;
    io.random(&sock_rnd);
    const sock_hex = std.fmt.bytesToHex(sock_rnd, .lower);
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-vp-{s}.sock", .{sock_hex});
    defer {
        std.Io.Dir.cwd().deleteFile(io, sock_path) catch {};
        gpa.free(sock_path);
    }

    var env: std.process.Environ.Map = .init(gpa);
    defer env.deinit();

    var stop_flag: std.atomic.Value(bool) = .init(false);
    var out_w: std.Io.Writer.Allocating = .init(gpa);
    defer out_w.deinit();
    var out_mutex: std.Io.Mutex = .init;

    const Runner = struct {
        io: std.Io,
        gpa: std.mem.Allocator,
        sock: []const u8,
        data: []const u8,
        env: *const std.process.Environ.Map,
        stop: *std.atomic.Value(bool),
        out_w: *std.Io.Writer.Allocating,
        out_mutex: *std.Io.Mutex,
        done: std.atomic.Value(bool) = .init(false),
        exit_code: u8 = 255,

        fn mainFn(self: *@This()) void {
            var arena_st = std.heap.ArenaAllocator.init(self.gpa);
            defer arena_st.deinit();
            var in_r: std.Io.Reader = .fixed("");
            var local_out: std.Io.Writer.Allocating = .init(self.gpa);
            defer local_out.deinit();
            var err_w: std.Io.Writer.Allocating = .init(self.gpa);
            defer err_w.deinit();

            self.exit_code = cli_root.run(.{
                .io = self.io,
                .gpa = self.gpa,
                .arena = arena_st.allocator(),
                .args = &.{
                    "--json",
                    "--sock",
                    self.sock,
                    "daemon",
                    "--data-dir",
                    self.data,
                    "--vault-proxy",
                    "--guard-ms",
                    "0",
                },
                .env = self.env,
                .stdin = &in_r,
                .stdout = &local_out.writer,
                .stderr = &err_w.writer,
                .daemon_stop_flag = self.stop,
            });
            self.out_mutex.lockUncancelable(self.io);
            self.out_w.writer.writeAll(local_out.written()) catch {};
            self.out_mutex.unlock(self.io);
            self.done.store(true, .release);
        }
    };

    var runner: Runner = .{
        .io = io,
        .gpa = gpa,
        .sock = sock_path,
        .data = data_abs,
        .env = &env,
        .stop = &stop_flag,
        .out_w = &out_w,
        .out_mutex = &out_mutex,
    };
    const th = try std.Thread.spawn(.{}, Runner.mainFn, .{&runner});

    // Wait briefly until UDS socket is ready, then stop daemon cooperatively.
    const client = @import("../client/root.zig");
    var connected = false;
    for (0..100) |_| {
        if (client.OctoiiClient.connectUnix(io, gpa, sock_path, .{ .connect_timeout_ms = 500 })) |c| {
            c.deinit();
            connected = true;
            break;
        } else |_| {}
        if (runner.done.load(.acquire)) break;
        std.Io.sleep(io, .{ .nanoseconds = 15 * std.time.ns_per_ms }, .awake) catch {};
    }
    try std.testing.expect(connected);

    stop_flag.store(true, .release);
    th.join();

    try std.testing.expectEqual(@as(u8, 0), runner.exit_code);
    out_mutex.lockUncancelable(io);
    defer out_mutex.unlock(io);
    try std.testing.expect(std.mem.indexOf(u8, out_w.written(), "\"vault_proxy_enabled\":true") != null);
    try std.testing.expect(std.mem.indexOf(u8, out_w.written(), "\"vault_proxy_url\":\"http://127.0.0.1:") != null);
}
