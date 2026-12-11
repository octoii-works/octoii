//! Shared CLI execution context, exit codes, stdio/color policy, JSON envelope helpers, and clocks.

const std = @import("std");
const client = @import("../client/root.zig");
const core = @import("../core/root.zig");
const osc = @import("../osc/root.zig");

pub const SCHEMA_VERSION: u32 = 1;

pub const ExitCode = struct {
    pub const ok: u8 = 0;
    pub const runtime_error: u8 = 1;
    pub const denied: u8 = 2;
    pub const interrupted: u8 = 130;
};

pub const RunContext = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    arena: std.mem.Allocator,
    /// Arguments after argv[0] (executable path).
    args: []const []const u8,
    env: *const std.process.Environ.Map,
    stdin: *std.Io.Reader,
    stdout: *std.Io.Writer,
    stderr: *std.Io.Writer,
    stdout_is_tty: bool = false,
    stderr_is_tty: bool = false,
    /// Optional cooperative shutdown flag for in-process `daemon` tests.
    daemon_stop_flag: ?*std.atomic.Value(bool) = null,
};

pub fn allowColor(ctx: RunContext, json: bool) bool {
    if (json or !ctx.stdout_is_tty) return false;
    if (ctx.env.contains("NO_COLOR")) return false;
    return true;
}

pub fn allowStderrColor(ctx: RunContext, json: bool) bool {
    if (json or !ctx.stderr_is_tty) return false;
    if (ctx.env.contains("NO_COLOR")) return false;
    return true;
}

pub fn getEnvNonEmpty(env: *const std.process.Environ.Map, key: []const u8) ?[]const u8 {
    const val = env.get(key) orelse return null;
    if (val.len == 0) return null;
    return val;
}

pub fn resolveProcEnv(env: *const std.process.Environ.Map) ?[]const u8 {
    return getEnvNonEmpty(env, "OCTOII_PROC_ID") orelse getEnvNonEmpty(env, "OCTOII_PROC");
}

pub fn resolveSessionEnv(env: *const std.process.Environ.Map) ?[]const u8 {
    return getEnvNonEmpty(env, "OCTOII_SESSION_ID") orelse getEnvNonEmpty(env, "OCTOII_SESSION");
}

pub fn nowRealMs(io: std.Io) u64 {
    const ns = std.Io.Clock.real.now(io).nanoseconds;
    if (ns <= 0) return 0;
    return @intCast(@divTrunc(ns, std.time.ns_per_ms));
}

pub fn nowAwakeMs(io: std.Io) u64 {
    const ns = std.Io.Clock.awake.now(io).nanoseconds;
    if (ns <= 0) return 0;
    return @intCast(@divTrunc(ns, std.time.ns_per_ms));
}

pub fn exitCodeForError(err: anyerror) u8 {
    return switch (err) {
        error.Canceled => ExitCode.interrupted,
        error.PathTooLong,
        error.Eperm,
        error.Edeadlk,
        error.Etimedout,
        error.Timeout,
        error.HandshakeRejected,
        error.InvalidArgument,
        error.MissingFlagValue,
        error.MissingToken,
        error.Unauthorized,
        error.ForbiddenUriScheme,
        error.AmbiguousTarget,
        error.InvalidFormat,
        error.InvalidUtf8,
        error.InvalidHex,
        error.InvalidLength,
        => ExitCode.denied,
        else => ExitCode.runtime_error,
    };
}

pub fn writeError(ctx: RunContext, json: bool, code_name: []const u8, message: []const u8) void {
    if (json) {
        var js: std.json.Stringify = .{ .writer = ctx.stderr, .options = .{} };
        js.beginObject() catch return;
        js.objectField("schema_version") catch return;
        js.write(SCHEMA_VERSION) catch return;
        js.objectField("ok") catch return;
        js.write(false) catch return;
        js.objectField("error") catch return;
        js.beginObject() catch return;
        js.objectField("code") catch return;
        js.write(code_name) catch return;
        js.objectField("message") catch return;
        js.write(message) catch return;
        js.endObject() catch return;
        js.endObject() catch return;
        ctx.stderr.writeByte('\n') catch return;
        return;
    }

    if (allowStderrColor(ctx, false)) {
        ctx.stderr.print("\x1b[31merror[{s}]\x1b[0m: {s}\n", .{ code_name, message }) catch {};
    } else {
        ctx.stderr.print("error[{s}]: {s}\n", .{ code_name, message }) catch {};
    }
}

pub fn writeClientError(ctx: RunContext, json: bool, cli: ?*client.OctoiiClient, err: anyerror) u8 {
    if (cli) |c| {
        if (c.lastKernelError(ctx.arena) catch null) |kerr| {
            writeError(ctx, json, kerr.code.asStr(), kerr.message);
            return exitCodeForError(err);
        }
    }
    writeError(ctx, json, @errorName(err), @errorName(err));
    return exitCodeForError(err);
}

pub fn openJsonOk(w: *std.Io.Writer) !std.json.Stringify {
    var js: std.json.Stringify = .{ .writer = w, .options = .{} };
    try js.beginObject();
    try js.objectField("schema_version");
    try js.write(SCHEMA_VERSION);
    try js.objectField("ok");
    try js.write(true);
    return js;
}

pub fn closeJsonLine(js: *std.json.Stringify) !void {
    try js.endObject();
    try js.writer.writeByte('\n');
}

pub fn writeIdHex(js: *std.json.Stringify, id: anytype) !void {
    const hex = id.toHex();
    try js.write(@as([]const u8, &hex));
}

pub fn writeOptIdHex(js: *std.json.Stringify, id_opt: anytype) !void {
    if (id_opt) |id| {
        try writeIdHex(js, id);
    } else {
        try js.write(null);
    }
}

pub fn writeBytesHex(js: *std.json.Stringify, bytes: []const u8) !void {
    var stack: [128]u8 = undefined;
    if (bytes.len * 2 > stack.len) return error.InvalidLength;
    var n: usize = 0;
    for (bytes) |b| {
        const pair = std.fmt.bytesToHex([1]u8{b}, .lower);
        stack[n] = pair[0];
        stack[n + 1] = pair[1];
        n += 2;
    }
    try js.write(@as([]const u8, stack[0..n]));
}

pub fn writeProcInstanceJson(js: *std.json.Stringify, inst: core.ProcInstance) !void {
    var buf: [core.ProcId.hex_len + 1 + 24]u8 = undefined;
    const formatted = std.fmt.bufPrint(&buf, "{f}", .{inst}) catch unreachable;
    try js.write(formatted);
}

pub fn writeJsonSession(js: *std.json.Stringify, s: core.Session) !void {
    try js.beginObject();
    try js.objectField("session_id");
    try writeIdHex(js, s.id);
    try js.objectField("home_node");
    try writeIdHex(js, s.home_node);
    try js.objectField("title");
    try js.write(s.title);
    try js.objectField("tags");
    try js.beginArray();
    for (s.tags) |t| try js.write(t);
    try js.endArray();
    try js.objectField("status");
    try js.write(s.status.asStr());
    try js.objectField("rev");
    try js.write(s.rev);
    try js.objectField("cwd");
    try js.write(s.fs_scope.cwd);
    try js.objectField("mounts");
    try js.beginArray();
    for (s.fs_scope.mounts) |m| {
        try js.beginObject();
        try js.objectField("path");
        try js.write(m.path);
        try js.objectField("device");
        try js.write(m.device);
        try js.objectField("inode");
        try js.write(m.inode);
        try js.objectField("mode");
        try js.write(m.mode.asStr());
        try js.endObject();
    }
    try js.endArray();
    try js.objectField("created_ms");
    try js.write(s.created_ms);
    try js.objectField("updated_ms");
    try js.write(s.updated_ms);
    try js.endObject();
}

pub fn writeJsonProc(js: *std.json.Stringify, p: anytype) !void {
    try js.beginObject();
    try js.objectField("proc");
    try writeProcInstanceJson(js, p.instance);
    try js.objectField("proc_id");
    try writeIdHex(js, p.instance.proc_id);
    try js.objectField("instance_gen");
    try js.write(p.instance.instance_gen);
    try js.objectField("session_id");
    try writeIdHex(js, p.session_id);
    try js.objectField("io");
    try js.write(p.io.asStr());
    try js.objectField("program");
    try js.write(p.program);
    try js.objectField("lifecycle");
    switch (p.lifecycle) {
        .starting => try js.write("starting"),
        .running => try js.write("running"),
        .lost => try js.write("lost"),
        .exited => |ex| {
            try js.beginObject();
            try js.objectField("state");
            try js.write("exited");
            try js.objectField("code");
            try js.write(ex.code);
            try js.objectField("reason");
            try js.write(@tagName(ex.reason));
            try js.endObject();
        },
    }
    try js.objectField("activity");
    switch (p.activity) {
        .idle => try js.write("idle"),
        .done => try js.write("done"),
        .working => |w| {
            try js.beginObject();
            try js.objectField("state");
            try js.write("working");
            try js.objectField("progress");
            try js.write(w.progress);
            try js.endObject();
        },
        .blocked => |b| {
            try js.beginObject();
            try js.objectField("state");
            try js.write("blocked");
            try js.objectField("kind");
            try js.write(b.kind.asStr());
            try js.objectField("summary");
            try js.write(b.summary);
            try js.endObject();
        },
        .@"error" => |e| {
            try js.beginObject();
            try js.objectField("state");
            try js.write("error");
            try js.objectField("summary");
            try js.write(e.summary);
            try js.endObject();
        },
    }
    try js.objectField("created_ms");
    try js.write(p.created_ms);
    try js.objectField("exited_ms");
    try js.write(p.exited_ms);
    try js.endObject();
}

pub fn writeJsonQueueItem(js: *std.json.Stringify, q: core.QueueItem) !void {
    try js.beginObject();
    try js.objectField("item_id");
    try writeIdHex(js, q.id);
    try js.objectField("session_id");
    try writeIdHex(js, q.session_id);
    try js.objectField("target");
    if (q.target) |t| try writeProcInstanceJson(js, t) else try js.write(null);
    try js.objectField("sender");
    try writeIdHex(js, q.sender);
    try js.objectField("mode");
    try js.write(q.mode.asStr());
    try js.objectField("status");
    try js.write(q.status.asStr());
    try js.objectField("text");
    try js.write(q.text);
    try js.objectField("created_ms");
    try js.write(q.created_ms);
    try js.objectField("delivered_ms");
    try js.write(q.delivered_ms);
    try js.objectField("attribute_sender");
    try js.write(q.attribute_sender);
    try js.endObject();
}

pub fn writeJsonAskRecord(js: *std.json.Stringify, rec: core.AskRecord) !void {
    try js.beginObject();
    try js.objectField("ask_id");
    try writeIdHex(js, rec.request.id);
    try js.objectField("session_id");
    try writeIdHex(js, rec.request.session_id);
    try js.objectField("proc");
    if (rec.request.proc) |p| try writeProcInstanceJson(js, p) else try js.write(null);
    try js.objectField("kind");
    try js.write(rec.request.kind.asStr());
    try js.objectField("status");
    try js.write(rec.status.asStr());
    try js.objectField("summary");
    try js.write(rec.request.summary);
    try js.objectField("choices");
    try js.beginArray();
    for (rec.request.choices) |c| try js.write(c);
    try js.endArray();
    try js.objectField("digest");
    try writeBytesHex(js, &rec.request.digest);
    try js.objectField("created_ms");
    try js.write(rec.request.created_ms);
    if (rec.resolution) |res| {
        try js.objectField("resolution");
        try js.beginObject();
        try js.objectField("approver");
        try writeIdHex(js, res.approver);
        try js.objectField("replied_ms");
        try js.write(res.replied_ms);
        // Never leak secret answers even if a custom struct populated it.
        try js.objectField("answer");
        if (rec.request.kind == .secret) {
            try js.write(null);
        } else {
            try js.write(res.answer);
        }
        try js.endObject();
    } else {
        try js.objectField("resolution");
        try js.write(null);
    }
    try js.endObject();
}

pub fn writeJsonArtifactMeta(js: *std.json.Stringify, m: core.ArtifactMeta) !void {
    var uri_buf: [core.artifact.URI_PREFIX.len + 64]u8 = undefined;
    const uri = m.uriBuf(&uri_buf) catch m.hash_hex;
    try js.beginObject();
    try js.objectField("hash");
    try js.write(m.hash_hex);
    try js.objectField("uri");
    try js.write(uri);
    try js.objectField("session_id");
    try writeIdHex(js, m.session_id);
    try js.objectField("size_bytes");
    try js.write(m.size_bytes);
    try js.objectField("mime");
    try js.write(m.mime);
    try js.objectField("name");
    try js.write(m.name);
    try js.objectField("created_ms");
    try js.write(m.created_ms);
    try js.endObject();
}

pub fn readAllStdin(ctx: RunContext, max_bytes: usize) ![]u8 {
    return ctx.stdin.allocRemaining(ctx.arena, .limited(max_bytes)) catch |err| switch (err) {
        error.StreamTooLong => return error.PayloadTooLarge,
        error.OutOfMemory => return error.OutOfMemory,
        error.ReadFailed => return error.IoError,
    };
}

pub fn encodeBase64UrlNoPad(arena: std.mem.Allocator, bytes: []const u8) ![]u8 {
    const enc_len = std.base64.url_safe_no_pad.Encoder.calcSize(bytes.len);
    const out = try arena.alloc(u8, enc_len);
    _ = std.base64.url_safe_no_pad.Encoder.encode(out, bytes);
    return out;
}

test "common error codes, colors, and JSON hex helpers" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var env: std.process.Environ.Map = .init(gpa);
    defer env.deinit();
    try env.put("OCTOII_PROC", "proc-alias");
    try env.put("OCTOII_SESSION_ID", "sess-primary");
    try env.put("NO_COLOR", "");

    var in_reader: std.Io.Reader = .fixed("");
    var out_w: std.Io.Writer.Allocating = .init(gpa);
    defer out_w.deinit();
    var err_w: std.Io.Writer.Allocating = .init(gpa);
    defer err_w.deinit();

    var arena_state = std.heap.ArenaAllocator.init(gpa);
    defer arena_state.deinit();

    const ctx: RunContext = .{
        .io = io,
        .gpa = gpa,
        .arena = arena_state.allocator(),
        .args = &.{},
        .env = &env,
        .stdin = &in_reader,
        .stdout = &out_w.writer,
        .stderr = &err_w.writer,
        .stdout_is_tty = true,
        .stderr_is_tty = true,
    };

    try std.testing.expect(!allowColor(ctx, false));
    try std.testing.expectEqualStrings("proc-alias", resolveProcEnv(&env).?);
    try std.testing.expectEqualStrings("sess-primary", resolveSessionEnv(&env).?);
    try std.testing.expectEqual(ExitCode.denied, exitCodeForError(error.PathTooLong));
    try std.testing.expectEqual(ExitCode.denied, exitCodeForError(error.Edeadlk));
    try std.testing.expectEqual(ExitCode.interrupted, exitCodeForError(error.Canceled));
    try std.testing.expectEqual(ExitCode.runtime_error, exitCodeForError(error.ConnectFailed));

    var js = try openJsonOk(&out_w.writer);
    try js.objectField("digest");
    const dig: [32]u8 = @splat(0xab);
    try writeBytesHex(&js, &dig);
    try closeJsonLine(&js);
    try std.testing.expect(std.mem.indexOf(u8, out_w.written(), "\"schema_version\":1") != null);
    try std.testing.expect(std.mem.indexOf(u8, out_w.written(), "ababab") != null);
    _ = osc;
}
