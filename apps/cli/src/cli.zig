const std = @import("std");
const oct = @import("octoii_core");
const Display = @import("tool_report.zig").Display;
const Text = []const u8;
const A = std.mem.Allocator;
const Io = std.Io;
const eq = std.mem.eql;
pub const help =
    \\Octoii — coding agent
    \\
    \\Usage: octoii [-p [--json]] [-m provider/model] [-c | -r [id]] [--shell] [--project-mcp] [--skills] [--heuristics] [prompt]
    \\       octoii --acp [--approval] [-m provider/model] [--shell] [--skills] [--heuristics]
    \\       octoii --connect [-p [prompt]] [-r session-id] [--] <agent-cmd> [agent-args...]
    \\       octoii --list-providers | --check-config | --help | --version
    \\
    \\  --acp        Run as a stdio ACP v2 agent (NDJSON on stdin/stdout).
    \\  --approval   Require ACP permission approval before write/exec tools (with --acp).
    \\  --connect    Connect as a terminal ACP v2 client to an external agent subprocess.
    \\  --list-providers  List built-in connection presets offline.
    \\  --check-config  Validate user and project JSON files offline, including MCP.
    \\
    \\  -p           Run one task and print the final answer. Accepts piped input.
    \\  --json       Emit JSONL with -p.
    \\  -m MODEL     Select a configured model for this invocation.
    \\  -c           Continue the latest thread in this working directory.
    \\  -r [ID]      Resume an exact thread/session or select one interactively.
    \\  --shell      Allow shell commands with your environment and permissions.
    \\  --project-mcp  Use the current project's trusted .octoii/mcp.json for this run.
    \\  --skills     Enable the optional SKILL.md discovery extension for this run.
    \\  --heuristics Enable the optional workspace heuristics extension for this run.
    \\  --verbose    Expand tool details on stderr. Toggle with Ctrl+O in the terminal.
    \\
    \\File tools can read and modify files with your user permissions.
    \\Configure a model in ~/.octoii/config.json and credentials in ~/.octoii/auth.json.
    \\
;

pub const Options = struct {
    acp: bool = false,
    approval: bool = false,
    connect: bool = false,
    connect_argv: []const Text = &.{},
    connect_session: ?Text = null,
    print: bool = false,
    json: bool = false,
    verbose: bool = false,
    shell: bool = false,
    project_mcp: bool = false,
    skills: bool = false,
    heuristics: bool = false,
    latest: bool = false,
    pick: bool = false,
    id: ?oct.ThreadId = null,
    model: ?Text = null,
    task: ?Text = null,
};
pub fn parse(args: []const Text) !Options {
    var opts: Options = .{};
    var literal = false;
    var i: usize = 0;
    while (i < args.len) : (i += 1) {
        const arg = args[i];
        if (opts.connect) {
            if (eq(u8, arg, "--")) {
                opts.connect_argv = args[i + 1 ..];
                break;
            }
            if (!std.mem.startsWith(u8, arg, "-")) {
                // If a `--` separator appears later, this positional is the `-p` prompt;
                // otherwise it starts the shorthand `<agent-cmd> [agent-args...]`.
                var has_sep = false;
                for (args[i + 1 ..]) |later| {
                    if (eq(u8, later, "--")) {
                        has_sep = true;
                        break;
                    }
                }
                if (has_sep) {
                    if (opts.task != null) return error.MultiplePrompts;
                    opts.task = arg;
                    continue;
                }
                opts.connect_argv = args[i..];
                break;
            }
            if (eq(u8, arg, "-p")) {
                opts.print = true;
                continue;
            }
            if (eq(u8, arg, "-r")) {
                if (opts.connect_session != null) return error.ConflictingResume;
                if (i + 1 >= args.len or eq(u8, args[i + 1], "--") or std.mem.startsWith(u8, args[i + 1], "-")) return error.MissingThreadId;
                i += 1;
                opts.connect_session = args[i];
                continue;
            }
            if (eq(u8, arg, "--verbose")) {
                opts.verbose = true;
                continue;
            }
            if (eq(u8, arg, "--acp") or eq(u8, arg, "--approval") or eq(u8, arg, "-c") or eq(u8, arg, "--json") or eq(u8, arg, "--shell") or eq(u8, arg, "--project-mcp") or eq(u8, arg, "--skills") or eq(u8, arg, "--heuristics") or eq(u8, arg, "-m")) {
                return error.ConflictingConnectMode;
            }
            return error.UnknownArgument;
        }
        if (literal or !std.mem.startsWith(u8, arg, "-")) {
            if (opts.task != null) return error.MultiplePrompts;
            opts.task = arg;
        } else if (eq(u8, arg, "--")) literal = true else if (eq(u8, arg, "--acp")) opts.acp = true else if (eq(u8, arg, "--approval")) opts.approval = true else if (eq(u8, arg, "--connect")) opts.connect = true else if (eq(u8, arg, "-p")) opts.print = true else if (eq(u8, arg, "--json")) opts.json = true else if (eq(u8, arg, "--verbose")) opts.verbose = true else if (eq(u8, arg, "--project-mcp")) opts.project_mcp = true else if (eq(u8, arg, "--skills")) opts.skills = true else if (eq(u8, arg, "--heuristics")) opts.heuristics = true else if (eq(u8, arg, "--shell")) opts.shell = true else if (eq(u8, arg, "-c")) opts.latest = true else if (eq(u8, arg, "-r")) {
            if (opts.pick or opts.id != null) return error.ConflictingResume;
            if (i + 1 < args.len and !std.mem.startsWith(u8, args[i + 1], "-")) {
                i += 1;
                opts.id = try oct.ThreadId.parse(args[i]);
            } else opts.pick = true;
        } else if (eq(u8, arg, "-m")) {
            i += 1;
            if (i == args.len or opts.model != null) return error.InvalidModelRef;
            _ = try oct.ModelRef.parse(args[i]);
            opts.model = args[i];
        } else return error.UnknownArgument;
    }
    if (opts.connect) {
        if (opts.acp or opts.approval or opts.json or opts.latest or opts.pick or opts.id != null or opts.shell or opts.project_mcp or opts.skills or opts.heuristics or opts.model != null) {
            return error.ConflictingConnectMode;
        }
        if (opts.connect_argv.len == 0) return error.MissingConnectCommand;
        if (opts.task != null and !opts.print) return error.ConflictingConnectMode;
        return opts;
    }
    if (opts.approval and !opts.acp) return error.ApprovalRequiresAcp;
    if (opts.acp and (opts.print or opts.json or opts.latest or opts.pick or opts.id != null or opts.task != null)) return error.ConflictingAcpMode;
    if (opts.json and !opts.print) return error.JsonRequiresPrint;
    if (opts.latest and (opts.pick or opts.id != null)) return error.ConflictingResume;
    if (opts.print and opts.pick) return error.MissingThreadId;
    return opts;
}

pub fn safe(a: A, bytes: Text) ![]u8 {
    var text: std.ArrayList(u8) = .empty;
    for (bytes) |byte| if ((byte >= 32 and byte != 127) or byte == '\n' or byte == '\t') {
        try text.append(a, byte);
    };
    return text.items;
}
pub fn write(io: Io, bytes: Text) !void {
    try Io.File.stdout().writeStreamingAll(io, bytes);
}

pub const Reporter = struct {
    io: Io,
    gpa: A,
    json: bool = false,
    verbose: bool = false,
    interactive: bool = false,
    thread: ?oct.ThreadId = null,
    turn: ?oct.EntryId = null,
    seq: u64 = 0,
    terminal: bool = false,
    waiting: [384]u8 = undefined,
    waiting_len: usize = 0,
    unprocessed: [128]oct.EntryId = undefined,
    unprocessed_count: usize = 0,
    tools: ?*Display = null,

    pub fn deinit(self: *Reporter) void {
        if (self.tools) |tools| self.gpa.destroy(tools);
        self.tools = null;
    }

    fn display(self: *Reporter) !*Display {
        if (self.tools) |tools| {
            if (tools.thread != self.thread) tools.* = .{ .thread = self.thread };
            return tools;
        }
        const tools = try self.gpa.create(Display);
        tools.* = .{ .thread = self.thread };
        self.tools = tools;
        return tools;
    }

    pub fn toggle(self: *Reporter) !void {
        if (self.json or !self.interactive) return;
        self.verbose = !self.verbose;
        var buf: [2048]u8 = undefined;
        var out = Io.File.stderr().writerStreaming(self.io, &buf);
        try out.interface.writeAll(if (self.verbose) "Tool details on.\n" else "Tool details off.\n");
        if (self.verbose) try (try self.display()).details(&out.interface);
        try out.interface.flush();
    }

    fn line(self: *Reporter, kind: Text, status: ?Text, code: ?Text, body: ?Text) !void {
        if (self.terminal) return error.AlreadyFinished;
        var arena = std.heap.ArenaAllocator.init(self.gpa);
        defer arena.deinit();
        const a = arena.allocator();
        self.seq = try std.math.add(u64, self.seq, 1);
        const raw = try std.json.Stringify.valueAlloc(a, .{ .v = @as(u8, 1), .seq = try std.fmt.allocPrint(a, "{d}", .{self.seq}), .type = kind, .threadId = self.thread, .turnId = self.turn, .status = status, .code = code, .text = body, .unprocessed = if (status != null and self.unprocessed_count != 0) self.unprocessed[0..self.unprocessed_count] else null }, .{ .emit_null_optional_fields = false });
        if (status != null) self.terminal = true;
        try write(self.io, try std.mem.concat(a, u8, &.{ raw, "\n" }));
    }
    pub fn start(self: *Reporter, turn: oct.EntryId) !void {
        if (self.turn == turn) return;
        self.turn = turn;
        if (self.json) try self.line("started", null, null, null);
    }

    pub fn notice(self: *Reporter, label: Text) !void {
        if (self.json) {
            if (self.turn != null) try self.line("progress", null, null, label);
        } else {
            try Io.File.stderr().writeStreamingAll(self.io, label);
            try Io.File.stderr().writeStreamingAll(self.io, "\n");
        }
    }

    pub fn event(ctx: *anyopaque, e: oct.Event) !void {
        const self: *Reporter = @ptrCast(@alignCast(ctx));
        if (!self.json and (self.verbose or self.interactive)) switch (e) {
            .turn_start, .turn_end, .input_accepted, .message_end, .committed, .tool_start, .tool_end => {
                var buf: [2048]u8 = undefined;
                var out = Io.File.stderr().writerStreaming(self.io, &buf);
                const now: u64 = @intCast(@max(0, Io.Clock.awake.now(self.io).toMilliseconds()));
                try (try self.display()).event(e, now, &out.interface, self.verbose);
                try out.interface.flush();
            },
            else => {},
        };
        switch (e) {
            .turn_start => |turn| try self.start(turn),
            .turn_end => |end| {
                try self.start(end.turn);
                self.unprocessed_count = end.unprocessed.len;
                @memcpy(self.unprocessed[0..end.unprocessed.len], end.unprocessed);
            },
            .committed => |batch| {
                for (batch.entries) |row| if (row.turn) |id| {
                    if (self.turn == null) try self.start(id);
                };
            },
            .message_update => |update| {
                if (self.json and self.turn != null and (update.delta.part == .text or update.delta.part == .refusal))
                    try self.line("progress", null, null, update.delta.text);
            },
            .tool_start => if (self.json and self.turn != null) try self.line("progress", null, null, "Running tool"),
            .retry_start, .compaction_start => if (self.json or self.verbose or self.interactive)
                try self.notice(if (e == .retry_start) "Retrying model" else "Summarizing history"),
            else => {},
        }
    }
    pub fn answer(self: *Reporter, th: *oct.Thread) !void {
        var arena = std.heap.ArenaAllocator.init(self.gpa);
        defer arena.deinit();
        const a = arena.allocator();
        const last = th.store.context.getLastOrNull() orelse return error.MissingAnswer;
        if (last != .assistant) return error.MissingAnswer;
        var reply: std.ArrayList(u8) = .empty;
        for (last.assistant.content) |part| if (part == .text) {
            try reply.appendSlice(a, part.text.text);
        };
        if (reply.items.len == 0) return error.MissingAnswer;
        if (self.json) return self.line("result", "completed", null, reply.items);
        const text = if (try Io.File.stdout().isTty(self.io)) try safe(a, reply.items) else reply.items;
        try write(self.io, text);
        if (!std.mem.endsWith(u8, text, "\n")) try write(self.io, "\n");
    }
    pub fn waitingFor(self: *Reporter, name: Text) !Text {
        // The Thread can be destroyed before the CLI renders its final result.
        if (name.len > 256) return error.InvalidToolName;
        var n: usize = 0;
        for (name) |byte| if (byte >= 32 and byte != 127) {
            self.waiting[n] = byte;
            n += 1;
        };
        const message = try std.fmt.bufPrint(self.waiting[n..], " is offline. Restore its connection and resume this thread.", .{});
        self.waiting_len = n + message.len;
        return self.waiting[0..n];
    }

    pub fn fail(self: *Reporter, err: anyerror) !u8 {
        const message: Text = switch (err) {
            error.InteractiveTerminalRequired => "Interactive mode requires a terminal. Use -p for a single task.",
            error.UnknownCompactionModel => "Configure compaction.model as a known provider/model or remove it to follow the conversation model.",
            error.SummaryStepTooLarge => "A complete step exceeds the summary model's input budget. Choose a larger context window.",
            error.CompactionFailed => "The summary request failed. The conversation window was preserved.",
            error.ModelRequired, error.UnknownModel => "Configure model and providers.<provider>.models.<id>.contextWindow in ~/.octoii/config.json.",
            error.OAuthLoginRequired, error.AuthenticationFailed => "Sign in again with /login or /mcp login NAME.",
            error.LoginCancelled => "Login cancelled.",
            error.OAuthScopeMismatch => "The MCP server requested scopes outside the configured scope.",
            error.InvalidOAuthChallenge => "The server returned an invalid OAuth challenge.",
            error.OAuthDenied => "Authorization denied.",
            error.OAuthTimeout => "Authorization timed out.",
            error.EndpointMismatch => "The configured endpoint or OAuth binding does not match.",
            error.MetadataNotFound, error.UnsupportedOAuthFlow, error.InvalidOAuthConfig => "Check OAuth issuer metadata and public client configuration.",
            error.OAuthExchangeFailed, error.InvalidOAuthResponse => "OAuth request failed. Check your issuer and connection.",
            error.MissingCredentials => "Use /login in the terminal, ~/.octoii/auth.json or the preset environment variable.",
            error.ToolSetMismatch => "Choose a model with the same tool capabilities or start a new session with -m.",
            error.AuthenticationDisabled => "This provider is configured without authentication.",
            error.InvalidCredentials => "Enter a non-empty API key without spaces or control characters.",
            error.MissingTask => "Supply a task or pipe input to octoii -p.",
            error.NoThreads => "No saved threads in this working directory.",
            error.ThreadNotFound => "No matching thread in this working directory.",
            error.ProjectMcpChanged => "Project MCP configuration changed. Review .octoii/mcp.json and restart with --project-mcp to load it.",
            error.ProjectMcpOAuth => "Configure OAuth servers in ~/.octoii/mcp.json only.",
            error.InvalidSchemaHint => "The $schema editor hint must be a non-empty string.",
            error.UnknownField => "Unknown configuration field. Check the schema for this file.",
            error.InvalidMcpConfig => "Check mcp.json server names, transports and the 16-server limit.",
            error.UntrustedProvider => "Project configuration cannot override provider endpoints or authentication.",
            error.ToolBindingUnavailable => self.waiting[0..self.waiting_len],
            error.CommitUnconfirmed => "Could not confirm the saved state. Check the thread and any external changes before retrying.",
            error.TurnFailed => "The model did not complete this turn.",
            error.InsecureAuthFile => "Restrict the credential file to its owner.",
            else => "Octoii could not complete the request.",
        };
        const cancelled = err == error.TurnCancelled;
        const waiting = err == error.ToolBindingUnavailable and self.thread != null and self.turn != null;
        if (self.json) {
            if (!self.terminal) try self.line("result", if (waiting) "waiting" else if (cancelled) "cancelled" else "failed", @errorName(err), message);
        } else {
            const text = if (waiting)
                try std.fmt.allocPrint(self.gpa, "{s}\nResume with octoii -r {s}\n", .{ message, &self.thread.?.hex() })
            else
                try std.fmt.allocPrint(self.gpa, "{s}: {s}\n", .{ @errorName(err), message });
            defer self.gpa.free(text);
            try Io.File.stderr().writeStreamingAll(self.io, text);
        }
        return if (waiting) 3 else if (cancelled) 130 else 2;
    }
};

test "argument conflicts, literal prompts and scoped overrides" {
    const t = std.testing;
    try t.expect(!(try parse(&.{})).project_mcp);
    try t.expect(!(try parse(&.{})).skills);
    try t.expect(!(try parse(&.{})).heuristics);
    try t.expect((try parse(&.{ "--project-mcp", "--skills", "--heuristics", "-p", "task" })).project_mcp);
    try t.expect((try parse(&.{ "--skills", "-p", "task" })).skills);
    try t.expect((try parse(&.{ "--heuristics", "-p", "task" })).heuristics);
    try t.expect(!(try parse(&.{ "--", "--project-mcp" })).project_mcp);
    try t.expect(!(try parse(&.{ "--", "--skills" })).skills);
    try t.expect(!(try parse(&.{ "--", "--heuristics" })).heuristics);
    try t.expectError(error.ConflictingResume, parse(&.{ "-r", "-c" }));
    try t.expectError(error.MissingThreadId, parse(&.{ "-r", "-p" }));
    try t.expectError(error.JsonRequiresPrint, parse(&.{"--json"}));
    try t.expect((try parse(&.{ "--acp", "--approval", "--shell", "--skills", "--heuristics", "-m", "demo/a" })).approval);
    try t.expectError(error.ApprovalRequiresAcp, parse(&.{"--approval"}));
    try t.expectError(error.ConflictingAcpMode, parse(&.{ "--acp", "-p", "task" }));
    try t.expectError(error.ConflictingAcpMode, parse(&.{ "--acp", "-c" }));
    try t.expectError(error.ConflictingAcpMode, parse(&.{ "--acp", "task" }));

    // --connect mode (explicit `--` and shorthand)
    const conn_single = try parse(&.{ "--connect", "-p", "say hi", "--", "/usr/bin/agent", "--acp" });
    try t.expect(conn_single.connect and conn_single.print);
    try t.expectEqualStrings("say hi", conn_single.task.?);
    try t.expectEqual(@as(usize, 2), conn_single.connect_argv.len);
    try t.expectEqualStrings("/usr/bin/agent", conn_single.connect_argv[0]);
    try t.expectEqualStrings("--acp", conn_single.connect_argv[1]);

    const conn_short = try parse(&.{ "--connect", "-r", "sess-123", "/usr/bin/agent", "--acp", "--approval" });
    try t.expect(conn_short.connect and !conn_short.print);
    try t.expectEqualStrings("sess-123", conn_short.connect_session.?);
    try t.expectEqual(@as(usize, 3), conn_short.connect_argv.len);
    try t.expectEqualStrings("--approval", conn_short.connect_argv[2]);

    const conn_stdin = try parse(&.{ "--connect", "-p", "--", "/usr/bin/agent" });
    try t.expect(conn_stdin.connect and conn_stdin.print and conn_stdin.task == null);
    try t.expectEqual(@as(usize, 1), conn_stdin.connect_argv.len);

    try t.expectError(error.MissingConnectCommand, parse(&.{"--connect"}));
    try t.expectError(error.MissingConnectCommand, parse(&.{ "--connect", "--" }));
    try t.expectError(error.ConflictingConnectMode, parse(&.{ "--connect", "--acp", "--", "/usr/bin/agent" }));
    try t.expectError(error.ConflictingConnectMode, parse(&.{ "--connect", "-c", "--", "/usr/bin/agent" }));
    try t.expectError(error.ConflictingConnectMode, parse(&.{ "--acp", "--connect", "/usr/bin/agent" }));
    try t.expectEqualStrings("-p", (try parse(&.{ "-m", "demo/a/b", "--", "-p" })).task.?);
}

test "tool details are scoped to one thread and disabled for quiet and JSON output" {
    var report: Reporter = .{ .io = std.testing.io, .gpa = std.testing.allocator };
    defer report.deinit();
    const end: oct.Event = .{ .tool_end = .{ .ticket = .{ .id = @fromBackingInt(2) }, .status = .completed } };
    try Reporter.event(&report, end);
    report.json = true;
    report.verbose = true;
    try Reporter.event(&report, end);
    try std.testing.expect(report.tools == null);
    report.json = false;
    report.thread = .init(1, 1);
    try Reporter.event(&report, end);
    report.tools.?.kept = 1;
    report.thread = .init(1, 2);
    try Reporter.event(&report, end);
    try std.testing.expectEqual(0, report.tools.?.kept);
}
