//! `octoii daemon`: Ring-0 Microkernel + UDS + optional E2EE QUIC daemon runner.

const std = @import("std");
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
    var data_dir_opt: ?[]const u8 = null;
    var node_name_opt: ?[]const u8 = null;
    var enable_quic = false;
    var enable_ice = false;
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
    });
    defer srv.deinit();

    const quic_addr = try srv.quicAddrJson(ctx.arena);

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

fn ensureDirExists(io: std.Io, raw_path: []const u8) !void {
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

fn loadOrCreateIdentitySeed(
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
