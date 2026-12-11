//! User-facing OSC emitters (`status` -> OSC 7501, `reply` -> signed OSC 7901)
//! and non-polluting shell integration scripts (`shell-init` -> zsh/bash/fish).

const std = @import("std");
const common = @import("common.zig");
const osc = @import("../osc/root.zig");
const args_mod = @import("args.zig");

const open_osc = osc.open_osc;
const osc7900 = osc.osc7900;
const osc7901 = osc.osc7901;

pub fn cmdStatus(ctx: common.RunContext, json: bool, args: []const []const u8) u8 {
    return cmdStatusInner(ctx, json, args) catch |err| {
        const msg = switch (err) {
            error.MissingState => "usage: octoii status <idle|working|blocked|done|error|clear> [msg]",
            error.MissingFlagValue => "missing value for option",
            error.InvalidArgument, error.InvalidUtf8 => "invalid OSC 7501 status argument",
            error.PayloadTooLarge => "OSC 7501 payload exceeds 4096 bytes",
            else => @errorName(err),
        };
        common.writeError(ctx, json, @errorName(err), msg);
        return common.exitCodeForError(err);
    };
}

fn cmdStatusInner(ctx: common.RunContext, json: bool, args: []const []const u8) !u8 {
    var state_str: ?[]const u8 = null;
    var kind_val: ?[]const u8 = null;
    var progress_val: ?u8 = null;
    var app_val: ?[]const u8 = null;
    var id_val: ?[]const u8 = null;
    var msg_val: ?[]const u8 = null;
    var pos_msgs: std.ArrayList([]const u8) = .empty;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--kind")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            kind_val = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--progress")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            const p = std.fmt.parseInt(u8, args[i + 1], 10) catch return error.InvalidArgument;
            if (p > 100) return error.InvalidArgument;
            progress_val = p;
            i += 2;
        } else if (std.mem.eql(u8, a, "--app")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            app_val = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--id")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            id_val = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--msg")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            msg_val = args[i + 1];
            i += 2;
        } else if (std.mem.startsWith(u8, a, "-") and a.len > 1) {
            return error.InvalidArgument;
        } else if (state_str == null) {
            state_str = a;
            i += 1;
        } else {
            try pos_msgs.append(ctx.arena, a);
            i += 1;
        }
    }

    const st = state_str orelse return error.MissingState;
    if (pos_msgs.items.len > 0) {
        if (msg_val != null) return error.InvalidArgument;
        msg_val = try std.mem.join(ctx.arena, " ", pos_msgs.items);
    }

    var aw: std.Io.Writer.Allocating = .init(ctx.arena);
    try aw.writer.print("state={s}", .{st});

    if (kind_val) |k| {
        if (k.len == 0 or k.len > 64 or !open_osc.isAsciiIdent(k)) return error.InvalidArgument;
        try aw.writer.print(":kind={s}", .{k});
    }
    if (progress_val) |p| {
        try aw.writer.print(":progress={d}", .{p});
    }
    if (app_val) |app| {
        if (app.len == 0 or app.len > 64 or
            std.mem.indexOfScalar(u8, app, ':') != null or
            open_osc.hasUnsafeControl(app) or
            !std.unicode.utf8ValidateSlice(app))
        {
            return error.InvalidArgument;
        }
        try aw.writer.print(":app={s}", .{app});
    }
    if (id_val) |id_s| {
        if (id_s.len == 0 or id_s.len > 128 or
            std.mem.indexOfScalar(u8, id_s, ':') != null or
            open_osc.hasUnsafeControl(id_s) or
            !std.unicode.utf8ValidateSlice(id_s))
        {
            return error.InvalidArgument;
        }
        try aw.writer.print(":id={s}", .{id_s});
    }
    if (msg_val) |m| {
        if (!std.unicode.utf8ValidateSlice(m)) return error.InvalidUtf8;
        if (open_osc.hasUnsafeControl(m)) return error.InvalidArgument;
        if (m.len > 0) {
            const b64 = try common.encodeBase64UrlNoPad(ctx.arena, m);
            try aw.writer.print(":msg={s}", .{b64});
        }
    }

    const payload = try aw.toOwnedSlice();
    if (payload.len > open_osc.MAX_OSC7501_FIELD_BYTES) return error.PayloadTooLarge;

    var parsed = open_osc.parseOsc7501(ctx.arena, payload) catch |err| return switch (err) {
        error.PayloadTooLarge => error.PayloadTooLarge,
        error.InvalidUtf8 => error.InvalidUtf8,
        else => error.InvalidArgument,
    };
    defer parsed.deinit(ctx.arena);

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("osc");
        try js.write(@as(u16, 7501));
        try js.objectField("state");
        try js.write(st);
        try js.objectField("payload");
        try js.write(payload);
        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print("\x1b]7501;{s}\x07\n", .{payload});
    }
    return common.ExitCode.ok;
}

pub fn cmdReply(ctx: common.RunContext, json: bool, args: []const []const u8) u8 {
    return cmdReplyInner(ctx, json, args) catch |err| {
        const msg = switch (err) {
            error.MissingToken => "OSC7901_TOKEN is missing or empty; refusing unsigned OSC 7901 emission",
            error.MissingFlagValue => "missing value for option",
            error.ForbiddenUriScheme => "dangerous URI scheme is forbidden in OSC 7901 refs/body_ref",
            error.TooManyRefs => "too many --ref entries (maximum 8)",
            error.PayloadTooLarge => "OSC 7901 payload exceeds 16384 bytes",
            error.InvalidUtf8 => "OSC 7901 text must be valid UTF-8",
            error.InvalidArgument => "invalid OSC 7901 argument",
            else => @errorName(err),
        };
        common.writeError(ctx, json, @errorName(err), msg);
        return common.exitCodeForError(err);
    };
}

fn cmdReplyInner(ctx: common.RunContext, json: bool, args: []const []const u8) !u8 {
    const token = common.getEnvNonEmpty(ctx.env, "OSC7901_TOKEN") orelse return error.MissingToken;

    var op: osc7901.Osc7901Op = .upsert;
    var id_opt: ?[]const u8 = null;
    var to_opt: ?[]const u8 = null;
    var body_opt: ?[]const u8 = null;
    var body_ref_opt: ?[]const u8 = null;
    var raw_refs: std.ArrayList([]const u8) = .empty;
    var pos_words: std.ArrayList([]const u8) = .empty;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--op")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            op = osc7901.Osc7901Op.fromStr(args[i + 1]) orelse return error.InvalidArgument;
            i += 2;
        } else if (std.mem.eql(u8, a, "--delete")) {
            op = .delete;
            i += 1;
        } else if (std.mem.eql(u8, a, "--id")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            id_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--to")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            to_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--body")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            body_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--body-ref")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            body_ref_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--ref")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            if (raw_refs.items.len >= osc7901.MAX_OSC7901_REFS) return error.TooManyRefs;
            try raw_refs.append(ctx.arena, args[i + 1]);
            i += 2;
        } else if (std.mem.startsWith(u8, a, "-") and a.len > 1) {
            return error.InvalidArgument;
        } else {
            try pos_words.append(ctx.arena, a);
            i += 1;
        }
    }

    if (pos_words.items.len > 0) {
        if (body_opt != null) return error.InvalidArgument;
        body_opt = try std.mem.join(ctx.arena, " ", pos_words.items);
    }

    if (body_opt == null and body_ref_opt == null and (op == .upsert or op == .patch)) {
        const stdin_bytes = try common.readAllStdin(ctx, osc7901.MAX_OSC7901_PAYLOAD_BYTES);
        if (stdin_bytes.len > 0) {
            body_opt = stdin_bytes;
        }
    }

    const msg_id = if (id_opt) |s| blk: {
        if (s.len == 0 or s.len > 128 or !open_osc.isAsciiIdent(s) or !osc7900.isValidLexicalValue(s)) {
            return error.InvalidArgument;
        }
        break :blk s;
    } else blk: {
        var rnd: [6]u8 = undefined;
        ctx.io.random(&rnd);
        const hex = std.fmt.bytesToHex(rnd, .lower);
        break :blk try std.fmt.allocPrint(ctx.arena, "msg_{s}", .{hex});
    };

    var aw: std.Io.Writer.Allocating = .init(ctx.arena);
    try aw.writer.print("v=1:op={s}:id={s}", .{ @tagName(op), msg_id });

    if (to_opt) |to| {
        if (to.len == 0 or to.len > 128 or !open_osc.isAsciiIdent(to) or !osc7900.isValidLexicalValue(to)) {
            return error.InvalidArgument;
        }
        try aw.writer.print(":to={s}", .{to});
    }

    if (body_opt) |b| {
        if (b.len == 0) return error.InvalidArgument;
        if (!std.unicode.utf8ValidateSlice(b)) return error.InvalidUtf8;
        if (open_osc.hasUnsafeControl(b)) return error.InvalidArgument;
        const b64 = try common.encodeBase64UrlNoPad(ctx.arena, b);
        try aw.writer.print(":body={s}", .{b64});
    }

    if (body_ref_opt) |br| {
        if (br.len == 0) return error.InvalidArgument;
        if (!std.unicode.utf8ValidateSlice(br)) return error.InvalidUtf8;
        if (open_osc.hasUnsafeControl(br)) return error.InvalidArgument;
        if (open_osc.hasDangerousUriScheme(br)) return error.ForbiddenUriScheme;
        const b64 = try common.encodeBase64UrlNoPad(ctx.arena, br);
        try aw.writer.print(":body_ref={s}", .{b64});
    }

    if (raw_refs.items.len > 0) {
        try aw.writer.writeAll(":refs=");
        for (raw_refs.items, 0..) |raw, idx| {
            if (idx > 0) try aw.writer.writeByte(',');
            const parsed_ref = splitCliRef(raw);
            if (parsed_ref.uri.len == 0) return error.InvalidArgument;
            if (!std.unicode.utf8ValidateSlice(parsed_ref.uri)) return error.InvalidUtf8;
            if (open_osc.hasUnsafeControl(parsed_ref.uri)) return error.InvalidArgument;
            if (open_osc.hasDangerousUriScheme(parsed_ref.uri)) return error.ForbiddenUriScheme;

            const uri_b64 = try common.encodeBase64UrlNoPad(ctx.arena, parsed_ref.uri);
            if (parsed_ref.mime) |mime| {
                if (mime.len == 0 or mime.len > 128 or
                    !std.unicode.utf8ValidateSlice(mime) or
                    open_osc.hasUnsafeControl(mime) or
                    !osc7900.isValidLexicalValue(mime))
                {
                    return error.InvalidArgument;
                }
                try aw.writer.print("{s};{s}", .{ uri_b64, mime });
            } else {
                try aw.writer.writeAll(uri_b64);
            }
        }
    }

    const unsigned_body = aw.written();
    const mac_hex = open_osc.computeHmacHex(osc7901.OSC7901_DOMAIN, token, unsigned_body);
    try aw.writer.print(":mac={s}", .{mac_hex});

    const full_payload = try aw.toOwnedSlice();
    if (full_payload.len > osc7901.MAX_OSC7901_PAYLOAD_BYTES) return error.PayloadTooLarge;

    var verified = osc7901.parseAndVerify(ctx.arena, full_payload, token) catch |err| return switch (err) {
        error.PayloadTooLarge => error.PayloadTooLarge,
        error.TooManyRefs => error.TooManyRefs,
        error.InvalidUtf8 => error.InvalidUtf8,
        error.Unauthorized => error.Unauthorized,
        else => error.InvalidArgument,
    };
    defer verified.deinit(ctx.arena);

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("osc");
        try js.write(@as(u16, 7901));
        try js.objectField("id");
        try js.write(msg_id);
        try js.objectField("op");
        try js.write(@tagName(op));
        try js.objectField("payload");
        try js.write(full_payload);
        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print("\x1b]7901;{s}\x07\n", .{full_payload});
    }
    return common.ExitCode.ok;
}

fn splitCliRef(raw: []const u8) struct { uri: []const u8, mime: ?[]const u8 } {
    if (std.mem.lastIndexOfScalar(u8, raw, ';')) |semi| {
        const suffix = raw[semi + 1 ..];
        if (suffix.len > 0 and
            std.mem.indexOfScalar(u8, suffix, '/') != null and
            std.mem.indexOfScalar(u8, suffix, ':') == null)
        {
            return .{ .uri = raw[0..semi], .mime = suffix };
        }
    }
    return .{ .uri = raw, .mime = null };
}

pub fn cmdShellInit(ctx: common.RunContext, json: bool, args: []const []const u8) u8 {
    if (args.len != 1) {
        common.writeError(ctx, json, "InvalidArgument", "usage: octoii shell-init <zsh|bash|fish>");
        return common.ExitCode.denied;
    }
    const shell = args[0];
    const script: []const u8 = if (std.mem.eql(u8, shell, "zsh"))
        ZSH_INIT_SCRIPT
    else if (std.mem.eql(u8, shell, "bash"))
        BASH_INIT_SCRIPT
    else if (std.mem.eql(u8, shell, "fish"))
        FISH_INIT_SCRIPT
    else {
        common.writeError(ctx, json, "InvalidArgument", "unsupported shell (expected zsh, bash, or fish)");
        return common.ExitCode.denied;
    };

    if (json) {
        var js = common.openJsonOk(ctx.stdout) catch return common.ExitCode.runtime_error;
        js.objectField("shell") catch return common.ExitCode.runtime_error;
        js.write(shell) catch return common.ExitCode.runtime_error;
        js.objectField("script") catch return common.ExitCode.runtime_error;
        js.write(script) catch return common.ExitCode.runtime_error;
        common.closeJsonLine(&js) catch return common.ExitCode.runtime_error;
    } else {
        ctx.stdout.writeAll(script) catch return common.ExitCode.runtime_error;
    }
    return common.ExitCode.ok;
}

const ZSH_INIT_SCRIPT =
    \\# Octoii zero-pollution zsh integration (RFC-0003 §4)
    \\if [[ -z "${__OCTOII_SHELL_INIT:-}" ]]; then
    \\  typeset -g __OCTOII_SHELL_INIT=1
    \\  typeset -g __OCTOII_CMD_ACTIVE=0
    \\  autoload -Uz add-zsh-hook 2>/dev/null || true
    \\  __octoii_osc7_pwd() {
    \\    local p="$PWD"
    \\    printf '\033]7;file://%s%s\007' "${HOST:-localhost}" "${p// /%20}"
    \\  }
    \\  __octoii_preexec() {
    \\    __OCTOII_CMD_ACTIVE=1
    \\    printf '\033]133;C\007'
    \\  }
    \\  __octoii_precmd() {
    \\    local rc=$?
    \\    if [[ "$__OCTOII_CMD_ACTIVE" == "1" ]]; then
    \\      __OCTOII_CMD_ACTIVE=0
    \\      printf '\033]133;D;%d\007' "$rc"
    \\    fi
    \\    __octoii_osc7_pwd
    \\    printf '\033]133;A\007'
    \\  }
    \\  if typeset -f add-zsh-hook >/dev/null 2>&1; then
    \\    add-zsh-hook preexec __octoii_preexec
    \\    add-zsh-hook precmd __octoii_precmd
    \\  fi
    \\fi
    \\
;

const BASH_INIT_SCRIPT =
    \\# Octoii zero-pollution bash integration (RFC-0003 §4)
    \\if [ -z "${__OCTOII_SHELL_INIT:-}" ]; then
    \\  __OCTOII_SHELL_INIT=1
    \\  __OCTOII_CMD_ACTIVE=0
    \\  __octoii_preexec() {
    \\    case "$BASH_COMMAND" in
    \\      __octoii_precmd*) return ;;
    \\    esac
    \\    if [ "$__OCTOII_CMD_ACTIVE" = "0" ]; then
    \\      __OCTOII_CMD_ACTIVE=1
    \\      printf '\033]133;C\007'
    \\    fi
    \\  }
    \\  __octoii_precmd() {
    \\    local rc=$?
    \\    if [ "$__OCTOII_CMD_ACTIVE" = "1" ]; then
    \\      __OCTOII_CMD_ACTIVE=0
    \\      printf '\033]133;D;%d\007' "$rc"
    \\    fi
    \\    printf '\033]7;file://%s%s\007' "${HOSTNAME:-localhost}" "${PWD// /%20}"
    \\    printf '\033]133;A\007'
    \\  }
    \\  trap '__octoii_preexec' DEBUG
    \\  PROMPT_COMMAND="__octoii_precmd${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
    \\fi
    \\
;

const FISH_INIT_SCRIPT =
    \\# Octoii zero-pollution fish integration (RFC-0003 §4)
    \\if not set -q __OCTOII_SHELL_INIT
    \\  set -g __OCTOII_SHELL_INIT 1
    \\  function __octoii_preexec --on-event fish_preexec
    \\    printf '\033]133;C\007'
    \\  end
    \\  function __octoii_postexec --on-event fish_postexec
    \\    printf '\033]133;D;%d\007' $status
    \\  end
    \\  function __octoii_prompt --on-event fish_prompt
    \\    printf '\033]7;file://%s%s\007' (hostname) (string replace -a ' ' '%20' -- "$PWD")
    \\    printf '\033]133;A\007'
    \\  end
    \\end
    \\
;

test "osc_cmd status and reply emit parser-verified OSC 7501/7901 and fail safely on bad flags or missing token" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var env: std.process.Environ.Map = .init(gpa);
    defer env.deinit();

    var arena_state = std.heap.ArenaAllocator.init(gpa);
    defer arena_state.deinit();
    const arena = arena_state.allocator();

    // 1. status emits OSC 7501 without reading stdin
    {
        var in_r: std.Io.Reader = .fixed("ignored stdin");
        var out_w: std.Io.Writer.Allocating = .init(gpa);
        defer out_w.deinit();
        var err_w: std.Io.Writer.Allocating = .init(gpa);
        defer err_w.deinit();

        const ctx: common.RunContext = .{
            .io = io,
            .gpa = gpa,
            .arena = arena,
            .args = &.{},
            .env = &env,
            .stdin = &in_r,
            .stdout = &out_w.writer,
            .stderr = &err_w.writer,
        };

        const rc = cmdStatus(ctx, false, &.{ "working", "--kind", "build", "--progress", "42", "--app", "zig", "compiling kernel" });
        try std.testing.expectEqual(@as(u8, 0), rc);

        const raw = out_w.written();
        try std.testing.expect(std.mem.startsWith(u8, raw, "\x1b]7501;"));
        const payload_start = "\x1b]7501;".len;
        const bel_idx = std.mem.indexOfScalarPos(u8, raw, payload_start, '\x07').?;
        var parsed = try open_osc.parseOsc7501(gpa, raw[payload_start..bel_idx]);
        defer parsed.deinit(gpa);
        try std.testing.expectEqual(open_osc.ProgramState.working, parsed.state);
        try std.testing.expectEqualStrings("build", parsed.kind.?);
        try std.testing.expectEqual(@as(?u8, 42), parsed.progress);
        try std.testing.expectEqualStrings("zig", parsed.app.?);
        try std.testing.expectEqualStrings("compiling kernel", parsed.message.?);
    }

    // 2. status invalid progress exits 2
    {
        var in_r: std.Io.Reader = .fixed("");
        var out_w: std.Io.Writer.Allocating = .init(gpa);
        defer out_w.deinit();
        var err_w: std.Io.Writer.Allocating = .init(gpa);
        defer err_w.deinit();
        const ctx: common.RunContext = .{
            .io = io,
            .gpa = gpa,
            .arena = arena,
            .args = &.{},
            .env = &env,
            .stdin = &in_r,
            .stdout = &out_w.writer,
            .stderr = &err_w.writer,
        };
        try std.testing.expectEqual(@as(u8, 2), cmdStatus(ctx, false, &.{ "working", "--progress", "101" }));
    }

    // 3. reply without OSC7901_TOKEN exits 2 without printing a token
    {
        var in_r: std.Io.Reader = .fixed("");
        var out_w: std.Io.Writer.Allocating = .init(gpa);
        defer out_w.deinit();
        var err_w: std.Io.Writer.Allocating = .init(gpa);
        defer err_w.deinit();
        const ctx: common.RunContext = .{
            .io = io,
            .gpa = gpa,
            .arena = arena,
            .args = &.{},
            .env = &env,
            .stdin = &in_r,
            .stdout = &out_w.writer,
            .stderr = &err_w.writer,
        };
        try std.testing.expectEqual(@as(u8, 2), cmdReply(ctx, false, &.{"hello"}));
        try std.testing.expectEqual(@as(usize, 0), out_w.written().len);
    }

    // 4. reply with OSC7901_TOKEN signs valid OSC 7901 verified by osc7901.parseAndVerify
    {
        const tok = "secret-hmac-test-token-do-not-print";
        try env.put("OSC7901_TOKEN", tok);

        var in_r: std.Io.Reader = .fixed("");
        var out_w: std.Io.Writer.Allocating = .init(gpa);
        defer out_w.deinit();
        var err_w: std.Io.Writer.Allocating = .init(gpa);
        defer err_w.deinit();
        const ctx: common.RunContext = .{
            .io = io,
            .gpa = gpa,
            .arena = arena,
            .args = &.{},
            .env = &env,
            .stdin = &in_r,
            .stdout = &out_w.writer,
            .stderr = &err_w.writer,
        };

        const rc = cmdReply(ctx, false, &.{
            "--op",
            "upsert",
            "--id",
            "m_cli_1",
            "--to",
            "parent",
            "--ref",
            "file:///tmp/chart.png;image/png",
            "--ref",
            "octoii://artifact/abcd",
            "Hello signed CLI!",
        });
        try std.testing.expectEqual(@as(u8, 0), rc);

        const raw = out_w.written();
        try std.testing.expect(std.mem.indexOf(u8, raw, tok) == null);
        try std.testing.expect(std.mem.indexOf(u8, err_w.written(), tok) == null);

        const start = "\x1b]7901;".len;
        const bel = std.mem.indexOfScalarPos(u8, raw, start, '\x07').?;
        var verified = try osc7901.parseAndVerify(gpa, raw[start..bel], tok);
        defer verified.deinit(gpa);
        try std.testing.expect(verified.authenticated);
        try std.testing.expectEqual(osc7901.Osc7901Op.upsert, verified.op);
        try std.testing.expectEqualStrings("m_cli_1", verified.id);
        try std.testing.expectEqualStrings("parent", verified.to.?);
        try std.testing.expectEqualStrings("Hello signed CLI!", verified.body.?);
        try std.testing.expectEqual(@as(usize, 2), verified.refs.len);
        try std.testing.expectEqualStrings("file:///tmp/chart.png", verified.refs[0].uri);
        try std.testing.expectEqualStrings("image/png", verified.refs[0].mime.?);
        try std.testing.expectEqualStrings("octoii://artifact/abcd", verified.refs[1].uri);
        try std.testing.expectEqual(@as(?[]const u8, null), verified.refs[1].mime);

        // --delete alias emits op=delete verified by osc7901.parseAndVerify
        out_w.shrinkRetainingCapacity(0);
        try std.testing.expectEqual(@as(u8, 0), cmdReply(ctx, false, &.{ "--delete", "--id", "m_cli_1" }));
        {
            const del_raw = out_w.written();
            const d_start = "\x1b]7901;".len;
            const d_bel = std.mem.indexOfScalarPos(u8, del_raw, d_start, '\x07').?;
            var del_verified = try osc7901.parseAndVerify(gpa, del_raw[d_start..d_bel], tok);
            defer del_verified.deinit(gpa);
            try std.testing.expectEqual(osc7901.Osc7901Op.delete, del_verified.op);
            try std.testing.expectEqualStrings("m_cli_1", del_verified.id);
        }

        // Dangerous URI scheme rejected with exit 2
        out_w.shrinkRetainingCapacity(0);
        try std.testing.expectEqual(@as(u8, 2), cmdReply(ctx, false, &.{ "--ref", "javascript:alert(1)", "x" }));
    }

    // 5. shell-init covers zsh/bash/fish cleanly
    for ([_][]const u8{ "zsh", "bash", "fish" }) |sh| {
        var in_r: std.Io.Reader = .fixed("");
        var out_w: std.Io.Writer.Allocating = .init(gpa);
        defer out_w.deinit();
        var err_w: std.Io.Writer.Allocating = .init(gpa);
        defer err_w.deinit();
        const ctx: common.RunContext = .{
            .io = io,
            .gpa = gpa,
            .arena = arena,
            .args = &.{},
            .env = &env,
            .stdin = &in_r,
            .stdout = &out_w.writer,
            .stderr = &err_w.writer,
        };
        try std.testing.expectEqual(@as(u8, 0), cmdShellInit(ctx, false, &.{sh}));
        try std.testing.expect(std.mem.indexOf(u8, out_w.written(), "133") != null);
    }
    _ = args_mod;
}
