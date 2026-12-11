//! CLI argument extraction, global flag normalization, socket/data-dir path resolution, and help text.

const std = @import("std");
const common = @import("common.zig");
const core = @import("../core/root.zig");
const daemon_uds = @import("../daemon/uds.zig");

pub const OCTOII_VERSION = "0.1.0";

pub const GlobalFlags = struct {
    json: bool = false,
    no_color: bool = false,
    help: bool = false,
    version: bool = false,
    sock_override: ?[]const u8 = null,
    node_override: ?[]const u8 = null,
};

pub const ExtractedArgs = struct {
    globals: GlobalFlags,
    rest: []const []const u8,
};

pub const WaitUntil = enum {
    idle,
    cmd_done,
    blocked,
    done,
    exit,

    pub fn fromStr(s: []const u8) ?WaitUntil {
        if (std.mem.eql(u8, s, "idle")) return .idle;
        if (std.mem.eql(u8, s, "cmd-done") or std.mem.eql(u8, s, "cmd_done")) return .cmd_done;
        if (std.mem.eql(u8, s, "blocked")) return .blocked;
        if (std.mem.eql(u8, s, "done")) return .done;
        if (std.mem.eql(u8, s, "exit")) return .exit;
        return null;
    }

    pub fn asStr(self: WaitUntil) []const u8 {
        return switch (self) {
            .idle => "idle",
            .cmd_done => "cmd-done",
            .blocked => "blocked",
            .done => "done",
            .exit => "exit",
        };
    }
};

pub const MountSpec = struct {
    path: []const u8,
    mode: core.MountMode,
};

pub fn extractGlobalArgs(arena: std.mem.Allocator, args: []const []const u8) error{ MissingFlagValue, OutOfMemory }!ExtractedArgs {
    var globals: GlobalFlags = .{};
    var rest: std.ArrayList([]const u8) = .empty;

    var i: usize = 0;
    while (i < args.len) {
        const arg = args[i];
        if (std.mem.eql(u8, arg, "--")) {
            // Preserve `--` and every trailing argument untouched for child commands (e.g. `spawn -- cmd --json`).
            while (i < args.len) : (i += 1) {
                try rest.append(arena, args[i]);
            }
            break;
        }
        if (std.mem.eql(u8, arg, "--json")) {
            globals.json = true;
            i += 1;
            continue;
        }
        if (std.mem.eql(u8, arg, "--no-color")) {
            globals.no_color = true;
            i += 1;
            continue;
        }
        if (std.mem.eql(u8, arg, "-h") or std.mem.eql(u8, arg, "--help")) {
            globals.help = true;
            i += 1;
            continue;
        }
        if (std.mem.eql(u8, arg, "-V") or std.mem.eql(u8, arg, "--version")) {
            globals.version = true;
            i += 1;
            continue;
        }
        if (std.mem.eql(u8, arg, "--sock")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            globals.sock_override = args[i + 1];
            i += 2;
            continue;
        }
        if (std.mem.startsWith(u8, arg, "--sock=")) {
            globals.sock_override = arg["--sock=".len..];
            i += 1;
            continue;
        }
        if (std.mem.eql(u8, arg, "-N") or std.mem.eql(u8, arg, "--node")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            globals.node_override = args[i + 1];
            i += 2;
            continue;
        }
        if (std.mem.startsWith(u8, arg, "--node=")) {
            globals.node_override = arg["--node=".len..];
            i += 1;
            continue;
        }
        try rest.append(arena, arg);
        i += 1;
    }

    return .{
        .globals = globals,
        .rest = try rest.toOwnedSlice(arena),
    };
}

/// Resolves UDS socket path in strict priority:
/// 1. `--sock <path>` (fails with `PathTooLong` if empty or > `MAX_SUN_PATH_BYTES`)
/// 2. `OCTOII_SOCK` (fails with `PathTooLong` if > `MAX_SUN_PATH_BYTES`)
/// 3. `$XDG_RUNTIME_DIR/octoii.sock` (only if <= `MAX_SUN_PATH_BYTES`)
/// 4. `/tmp/octoii-<euid>.sock`
pub fn resolveSocketPath(
    arena: std.mem.Allocator,
    env: *const std.process.Environ.Map,
    sock_override: ?[]const u8,
) error{ PathTooLong, OutOfMemory }![]const u8 {
    if (sock_override) |s| {
        if (s.len == 0 or s.len > daemon_uds.MAX_SUN_PATH_BYTES) return error.PathTooLong;
        return try arena.dupe(u8, s);
    }
    if (common.getEnvNonEmpty(env, "OCTOII_SOCK")) |s| {
        if (s.len > daemon_uds.MAX_SUN_PATH_BYTES) return error.PathTooLong;
        return try arena.dupe(u8, s);
    }
    if (common.getEnvNonEmpty(env, "XDG_RUNTIME_DIR")) |xdg_raw| {
        const xdg = std.mem.trimEnd(u8, xdg_raw, "/");
        if (xdg.len > 0) {
            const cand = try std.fmt.allocPrint(arena, "{s}/octoii.sock", .{xdg});
            if (cand.len <= daemon_uds.MAX_SUN_PATH_BYTES) {
                return cand;
            }
        }
    }
    const uid = std.c.geteuid();
    const fallback = try std.fmt.allocPrint(arena, "/tmp/octoii-{d}.sock", .{uid});
    if (fallback.len > daemon_uds.MAX_SUN_PATH_BYTES) return error.PathTooLong;
    return fallback;
}

pub fn resolveDataDir(
    arena: std.mem.Allocator,
    env: *const std.process.Environ.Map,
    override: ?[]const u8,
) error{ InvalidArgument, OutOfMemory }![]const u8 {
    if (override) |d| {
        if (d.len == 0) return error.InvalidArgument;
        return try arena.dupe(u8, d);
    }
    if (common.getEnvNonEmpty(env, "OCTOII_DATA_DIR")) |d| {
        return try arena.dupe(u8, d);
    }
    if (common.getEnvNonEmpty(env, "XDG_DATA_HOME")) |xdg| {
        const trimmed = std.mem.trimEnd(u8, xdg, "/");
        if (trimmed.len > 0) {
            return try std.fmt.allocPrint(arena, "{s}/octoii", .{trimmed});
        }
    }
    if (common.getEnvNonEmpty(env, "HOME")) |home| {
        const trimmed = std.mem.trimEnd(u8, home, "/");
        if (trimmed.len > 0) {
            return try std.fmt.allocPrint(arena, "{s}/.local/share/octoii", .{trimmed});
        }
    }
    const uid = std.c.geteuid();
    return try std.fmt.allocPrint(arena, "/tmp/octoii-{d}-data", .{uid});
}

pub fn parseAccessMode(s: []const u8) error{InvalidArgument}!core.AccessMode {
    if (std.mem.eql(u8, s, "read-only") or std.mem.eql(u8, s, "read_only")) return .read_only;
    if (std.mem.eql(u8, s, "ask")) return .ask;
    if (std.mem.eql(u8, s, "auto")) return .auto;
    if (std.mem.eql(u8, s, "full")) return .full;
    return error.InvalidArgument;
}

pub fn parseNetScope(s: []const u8) error{InvalidArgument}!core.NetScope {
    if (std.mem.eql(u8, s, "none")) return .none;
    if (std.mem.eql(u8, s, "proxy-only") or std.mem.eql(u8, s, "proxy_only")) return .proxy_only;
    if (std.mem.eql(u8, s, "full")) return .full;
    return error.InvalidArgument;
}

pub fn parseProcIo(s: []const u8) error{InvalidArgument}!core.ProcIo {
    return core.ProcIo.fromStr(s) orelse error.InvalidArgument;
}

pub fn parseStopSignal(s: []const u8) error{InvalidArgument}!core.StopSignal {
    if (std.mem.eql(u8, s, "interrupt") or std.mem.eql(u8, s, "int") or std.ascii.eqlIgnoreCase(s, "SIGINT")) return .interrupt;
    if (std.mem.eql(u8, s, "terminate") or std.mem.eql(u8, s, "term") or std.ascii.eqlIgnoreCase(s, "SIGTERM")) return .terminate;
    if (std.mem.eql(u8, s, "kill") or std.ascii.eqlIgnoreCase(s, "SIGKILL")) return .kill;
    return error.InvalidArgument;
}

pub fn parseMountSpec(spec: []const u8) error{InvalidArgument}!MountSpec {
    const colon = std.mem.lastIndexOfScalar(u8, spec, ':') orelse return error.InvalidArgument;
    const raw_path = spec[0..colon];
    const raw_mode = spec[colon + 1 ..];
    if (raw_path.len == 0) return error.InvalidArgument;

    const mode: core.MountMode = if (std.mem.eql(u8, raw_mode, "ro") or
        std.mem.eql(u8, raw_mode, "read-only") or
        std.mem.eql(u8, raw_mode, "read_only"))
        .read_only
    else if (std.mem.eql(u8, raw_mode, "rw") or
        std.mem.eql(u8, raw_mode, "read-write") or
        std.mem.eql(u8, raw_mode, "read_write"))
        .read_write
    else
        return error.InvalidArgument;

    return .{ .path = raw_path, .mode = mode };
}

pub fn parseWaitUntil(s: []const u8) error{InvalidArgument}!WaitUntil {
    return WaitUntil.fromStr(s) orelse error.InvalidArgument;
}

pub fn parseEnvPairSpec(spec: []const u8) error{InvalidArgument}!struct { key: []const u8, value: []const u8 } {
    const eq = std.mem.indexOfScalar(u8, spec, '=') orelse return error.InvalidArgument;
    const k = spec[0..eq];
    if (k.len == 0) return error.InvalidArgument;
    return .{ .key = k, .value = spec[eq + 1 ..] };
}

pub fn parseU64Arg(s: []const u8) error{InvalidArgument}!u64 {
    return std.fmt.parseInt(u64, s, 10) catch return error.InvalidArgument;
}

pub fn parseU32Arg(s: []const u8) error{InvalidArgument}!u32 {
    return std.fmt.parseInt(u32, s, 10) catch return error.InvalidArgument;
}

pub fn parseU16Arg(s: []const u8) error{InvalidArgument}!u16 {
    return std.fmt.parseInt(u16, s, 10) catch return error.InvalidArgument;
}

pub const MAIN_HELP =
    \\octoii - RFC-0002/0003 pipeline-friendly control surface for Octoii microkernel
    \\
    \\Usage:
    \\  octoii [global-flags] <command> [command-flags] [args...]
    \\
    \\Global Flags:
    \\  --json                 Structured JSON output (schema_version=1)
    \\  --no-color             Disable ANSI color output on TTY streams
    \\  --sock <path>          Override daemon UNIX socket path
    \\  -N, --node <addr>      Target remote node (QUIC addr JSON or UDS)
    \\  -V, --version          Print version
    \\  -h, --help             Show help
    \\
    \\Commands:
    \\  daemon                 Run the Ring-0 microkernel + UDS/QUIC daemon
    \\  doctor                 Run read-only environment & daemon diagnostics
    \\  ls                     List sessions and processes
    \\  inbox                  Prioritized attention radar (asks/blocked/error/done)
    \\  session <subcmd>       Manage sessions (open|ls|get|archive|reopen|delete)
    \\  spawn                  Spawn a sandboxed PTY or pipe process
    \\  read <target>          Read terminal screen, tail, grep, or semantic slices
    \\  send <target> [text]   Queue or steer attributed input to a proc or session
    \\  queue <subcmd>         Inspect or cancel queued messages (ls|rm|clear)
    \\  wait <target>          Event-driven wait (idle|cmd-done|blocked|done|exit)
    \\  pause <target>         Freeze process subtree
    \\  resume <target>        Unfreeze process subtree
    \\  stop <target>          Send interrupt/terminate/kill signal to process
    \\  ask <subcmd>           List or reply to AskRequests (ls|reply|cancel)
    \\  artifact <subcmd>      Content-addressed BLAKE3 artifacts (put|get|stat|ls)
    \\  events                 Stream kernel events as NDJSON
    \\  node <subcmd>          Node info, metrics, sync, and grant revocation
    \\  status <state> [msg]   Emit OSC 7501 program status escape sequence
    \\  reply [text]           Emit HMAC-signed OSC 7901 message sequence
    \\  shell-init <shell>     Emit non-polluting shell integration (zsh|bash|fish)
    \\
    \\Run `octoii <command> --help` for command-specific usage.
    \\
;

pub fn helpForCommand(cmd: []const u8) ?[]const u8 {
    if (std.mem.eql(u8, cmd, "daemon")) return
    \\Usage: octoii [--sock <path>] daemon [options]
    \\Options:
    \\  --data-dir <dir>       Persistent Ring-0 data directory
    \\  --name <node-name>     Human node name (default: hostname)
    \\  --quic                 Enable E2EE QUIC server (octoii-tunnel)
    \\  --ice                  Enable ICE/relay with QUIC
    \\  --guard-ms <ms>        Pressure guard interval in ms (default: 500, 0=off)
    \\  --notify-only          Emit pressure events without throttling/killing
    \\
    ;
    if (std.mem.eql(u8, cmd, "doctor")) return
    \\Usage: octoii doctor [--json]
    \\Inspects socket path, daemon reachability, OS sandbox support, and env vars.
    \\
    ;
    if (std.mem.eql(u8, cmd, "ls")) return
    \\Usage: octoii ls [--session <sid>] [--all] [--attention]
    \\Lists sessions and processes (`--all` includes archived/exited; `--attention` aliases `inbox`).
    \\
    ;
    if (std.mem.eql(u8, cmd, "inbox")) return
    \\Usage: octoii inbox [--session <sid>]
    \\Shows pending asks and attention-requiring processes ordered by RFC priority.
    \\
    ;
    if (std.mem.eql(u8, cmd, "session")) return
    \\Usage: octoii session <open|ls|get|archive|reopen|delete> ...
    \\  open [--title <t>] [--cwd <dir>] [--mount <path:ro|rw>] [--tag <tag>]
    \\  ls [--archived] [--deleted]
    \\  get <sid>
    \\  archive <sid> [--expected-rev <n>]
    \\  reopen <sid> [--expected-rev <n>]
    \\  delete <sid> [--expected-rev <n>]
    \\
    ;
    if (std.mem.eql(u8, cmd, "spawn")) return
    \\Usage: octoii spawn [options] -- <program> [args...]
    \\Options:
    \\  --session <sid>        Target session (defaults to env or single active)
    \\  --io <pty|pipe>        Backend I/O mode (default: pty)
    \\  --access <mode>        read-only | ask | auto | full (default: auto)
    \\  --net <scope>          none | proxy-only | full (default: full)
    \\  --cwd <dir>            Initial working directory (monotonic within session)
    \\  --mount <path:ro|rw>   Additional mount filter (repeatable)
    \\  --secret <ref>         Vault secret reference (repeatable)
    \\  --env <K=V>            Extra child environment variable (repeatable)
    \\  --task <text|->        Queue initial task after spawn (`-` reads stdin)
    \\  --parent-proc <proc>   Explicit parent proc instance
    \\  --detach               Detach child from parent cascade-stop
    \\  --cols <n> --rows <n>  Initial PTY geometry
    \\  --dry-run              Validate flags and print spawn plan without running
    \\
    ;
    if (std.mem.eql(u8, cmd, "read")) return
    \\Usage: octoii read <target> [options]
    \\  --lines <n>            Include trailing N scrollback lines
    \\  --grep <pattern>       Server-side scrollback search
    \\  --regex                Interpret --grep pattern as regex
    \\  -i, --ignore-case      Case-insensitive --grep
    \\  --last-cmd             Print OSC 133 last finished command slice & exit code
    \\  --last-block           Print OSC 7900 last region slice
    \\  --format <plain|vt>    Output format (default: plain)
    \\
    ;
    if (std.mem.eql(u8, cmd, "send")) return
    \\Usage: octoii send <target|@session> [text...] [options]
    \\  --session <sid>        Target session (optional when <target> identifies proc)
    \\  --steer                Interrupt/steer active turn
    \\  --coalesce             Merge with queued message from same sender
    \\  --wait                 Wait for delivery / detect EDEADLK cycles
    \\  --no-attribute         Omit [from: ...] attribution prefix
    \\Omitting [text...] reads stdin; payloads >64 KiB auto-store as a session Artifact.
    \\
    ;
    if (std.mem.eql(u8, cmd, "queue")) return
    \\Usage: octoii queue <ls|rm|clear> ...
    \\  ls [--session <sid>] [--target <proc>] [--status queued|delivered|cancelled]
    \\  rm [--session <sid>] <item_id>
    \\  clear [--session <sid>] [--target <proc>]
    \\
    ;
    if (std.mem.eql(u8, cmd, "wait")) return
    \\Usage: octoii wait <target> [--until idle|cmd-done|blocked|done|exit] [--timeout-ms <ms>]
    \\Event-driven zero-polling wait (`exit code 2` on timeout or deadlock cycle).
    \\
    ;
    if (std.mem.eql(u8, cmd, "pause")) return "Usage: octoii pause <target> [--no-cascade]\n";
    if (std.mem.eql(u8, cmd, "resume")) return "Usage: octoii resume <target> [--no-cascade]\n";
    if (std.mem.eql(u8, cmd, "stop")) return "Usage: octoii stop <target> [--signal interrupt|terminate|kill] [--no-cascade]\n";
    if (std.mem.eql(u8, cmd, "ask")) return
    \\Usage: octoii ask <ls|reply|cancel> ...
    \\  ls [--session <sid>] [--status pending|replied|cancelled]
    \\  reply <ask_id> <answer> [--digest <64hex>]
    \\  cancel <ask_id> [--reason <text>]
    \\
    ;
    if (std.mem.eql(u8, cmd, "artifact")) return
    \\Usage: octoii artifact <put|get|stat|ls> ...
    \\  put [--session <sid>] [--mime <mime>] [--name <name>] [<file>|-]
    \\  get [--session <sid>] <hash_or_blake3_uri> [-o <out_file>]
    \\  stat [--session <sid>] <hash_or_blake3_uri>
    \\  ls [--session <sid>]
    \\
    ;
    if (std.mem.eql(u8, cmd, "events")) return
    \\Usage: octoii events [--session <sid>] [--after-seq <n>] [--count <n>] [--timeout-ms <ms>]
    \\Streams monotonic KernelEvents as NDJSON lines.
    \\
    ;
    if (std.mem.eql(u8, cmd, "node")) return
    \\Usage: octoii node <info|metrics|sync|revoke|revocations> ...
    \\  info
    \\  metrics
    \\  sync [--peer <node_id>] [--session <sid>]
    \\  revoke <grant_id> | --actor <actor_id> [--reason <text>]
    \\  revocations
    \\
    ;
    if (std.mem.eql(u8, cmd, "status")) return
    \\Usage: octoii status <idle|working|blocked|done|error|clear> [msg]
    \\  [--kind <ident>] [--progress <0..100>] [--app <name>] [--id <id>] [--msg <text>]
    \\Emits a single OSC 7501 escape sequence to stdout (no stdin read).
    \\
    ;
    if (std.mem.eql(u8, cmd, "reply")) return
    \\Usage: octoii reply [text] [--op upsert|delete|patch|done|cancel|error] [--delete]
    \\  [--id <ident>] [--to <ident>] [--body <text>] [--body-ref <uri>] [--ref <uri[;mime]>]
    \\Signs payload using OSC7901_TOKEN (HMAC-SHA256) and emits OSC 7901 to stdout.
    \\
    ;
    if (std.mem.eql(u8, cmd, "shell-init")) return
    \\Usage: octoii shell-init <zsh|bash|fish>
    \\Outputs non-polluting shell integration hooks emitting OSC 133 + OSC 7.
    \\
    ;
    return null;
}

test "extractGlobalArgs stops at double-dash and socket resolution follows priority + bounds" {
    const gpa = std.testing.allocator;
    var arena_state = std.heap.ArenaAllocator.init(gpa);
    defer arena_state.deinit();
    const arena = arena_state.allocator();

    const argv = [_][]const u8{ "--no-color", "--sock", "/tmp/a.sock", "spawn", "--cwd", "/tmp", "--", "/bin/echo", "--json", "-h" };
    const ext = try extractGlobalArgs(arena, &argv);
    try std.testing.expect(!ext.globals.json);
    try std.testing.expect(ext.globals.no_color);
    try std.testing.expect(!ext.globals.help);
    try std.testing.expectEqualStrings("/tmp/a.sock", ext.globals.sock_override.?);
    try std.testing.expectEqualSlices([]const u8, &.{ "spawn", "--cwd", "/tmp", "--", "/bin/echo", "--json", "-h" }, ext.rest);

    var env: std.process.Environ.Map = .init(gpa);
    defer env.deinit();
    const long_path: [daemon_uds.MAX_SUN_PATH_BYTES + 8]u8 = @splat('x');
    try std.testing.expectError(error.PathTooLong, resolveSocketPath(arena, &env, &long_path));

    try env.put("OCTOII_SOCK", &long_path);
    try std.testing.expectError(error.PathTooLong, resolveSocketPath(arena, &env, null));

    // Overlong XDG_RUNTIME_DIR gracefully falls back to /tmp/octoii-<uid>.sock
    try env.put("OCTOII_SOCK", "");
    try env.put("XDG_RUNTIME_DIR", &long_path);
    const fb = try resolveSocketPath(arena, &env, null);
    try std.testing.expect(std.mem.startsWith(u8, fb, "/tmp/octoii-"));
    try std.testing.expect(fb.len <= daemon_uds.MAX_SUN_PATH_BYTES);

    // Parsers accept CLI aliases
    try std.testing.expectEqual(core.AccessMode.read_only, try parseAccessMode("read-only"));
    try std.testing.expectEqual(core.NetScope.proxy_only, try parseNetScope("proxy-only"));
    const m = try parseMountSpec("/tmp/foo:ro");
    try std.testing.expectEqualStrings("/tmp/foo", m.path);
    try std.testing.expectEqual(core.MountMode.read_only, m.mode);
    const wm = try parseMountSpec("/Users/dev:rw");
    try std.testing.expectEqual(core.MountMode.read_write, wm.mode);
}
