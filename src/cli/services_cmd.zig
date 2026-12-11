//! `octoii home <check|config|memory|skills>` and `octoii exec <js> | --proc-mcp` (RFC-0004).

const std = @import("std");
const args_mod = @import("args.zig");
const common = @import("common.zig");
const services = @import("../services/root.zig");
const storage = @import("../storage/root.zig");

const MAX_JSONRPC_LINE_BYTES: usize = 1024 * 1024;

// =============================================================================
// `octoii home`
// =============================================================================

pub fn cmdHome(ctx: common.RunContext, json: bool, args: []const []const u8) u8 {
    return cmdHomeInner(ctx, json, args) catch |err| {
        const msg = switch (err) {
            error.PlaintextSecretDetected => "plaintext secret detected in octoii home config (run `octoii home check` for redacted locations)",
            else => @errorName(err),
        };
        common.writeError(ctx, json, @errorName(err), msg);
        if (err == error.PlaintextSecretDetected) return common.ExitCode.denied;
        return common.exitCodeForError(err);
    };
}

fn resolveHomeRootPath(ctx: common.RunContext, root_opt: ?[]const u8) ![]const u8 {
    if (root_opt) |r| {
        if (r.len == 0) return error.InvalidArgument;
        return r;
    }
    if (common.getEnvNonEmpty(ctx.env, "OCTOII_HOME")) |h| return h;
    return try args_mod.resolveDataDir(ctx.arena, ctx.env, null);
}

fn scanFileForSecrets(
    io: std.Io,
    gpa: std.mem.Allocator,
    dir: std.Io.Dir,
    rel_path: []const u8,
) ![]services.SecretLeakFinding {
    const raw = storage.local.readFileAllocBounded(
        io,
        gpa,
        dir,
        rel_path,
        services.home.MAX_CONFIG_FILE_BYTES,
    ) catch |err| switch (err) {
        error.FileNotFound => return try gpa.alloc(services.SecretLeakFinding, 0),
        else => return err,
    };
    defer gpa.free(raw);

    return try services.home.scanPlaintextSecrets(gpa, raw);
}

fn cmdHomeInner(ctx: common.RunContext, json: bool, args: []const []const u8) !u8 {
    if (args.len == 0) return error.InvalidArgument;
    const sub = args[0];
    const rest = args[1..];

    var root_opt: ?[]const u8 = null;
    var i: usize = 0;
    while (i < rest.len) {
        if (std.mem.eql(u8, rest[i], "--root")) {
            if (i + 1 >= rest.len) return error.MissingFlagValue;
            root_opt = rest[i + 1];
            i += 2;
        } else {
            return error.InvalidArgument;
        }
    }

    const root_path = try resolveHomeRootPath(ctx, root_opt);
    var octoii_dir = try std.Io.Dir.cwd().openDir(ctx.io, root_path, .{ .iterate = true });
    defer octoii_dir.close(ctx.io);

    if (std.mem.eql(u8, sub, "check")) {
        const home_leaks = try scanFileForSecrets(ctx.io, ctx.gpa, octoii_dir, "home/octoii.jsonc");
        defer ctx.gpa.free(home_leaks);
        const local_leaks = try scanFileForSecrets(ctx.io, ctx.gpa, octoii_dir, "local.jsonc");
        defer ctx.gpa.free(local_leaks);

        const total_leaks = home_leaks.len + local_leaks.len;
        if (total_leaks > 0) {
            if (json) {
                var js: std.json.Stringify = .{ .writer = ctx.stderr, .options = .{} };
                try js.beginObject();
                try js.objectField("schema_version");
                try js.write(common.SCHEMA_VERSION);
                try js.objectField("ok");
                try js.write(false);
                try js.objectField("error");
                try js.beginObject();
                try js.objectField("code");
                try js.write("PlaintextSecretDetected");
                try js.objectField("message");
                try js.write("plaintext secret found; remove secret and reference via vault");
                try js.endObject();
                try js.objectField("findings");
                try js.beginArray();
                try writeFindingsJson(&js, "home/octoii.jsonc", home_leaks);
                try writeFindingsJson(&js, "local.jsonc", local_leaks);
                try js.endArray();
                try js.endObject();
                try ctx.stderr.writeByte('\n');
            } else {
                for (home_leaks) |f| {
                    try ctx.stderr.print("secret[{s}] home/octoii.jsonc:{d}:{d} ({s})\n", .{
                        f.kind.asStr(),
                        f.line,
                        f.column,
                        f.redacted_hint,
                    });
                }
                for (local_leaks) |f| {
                    try ctx.stderr.print("secret[{s}] local.jsonc:{d}:{d} ({s})\n", .{
                        f.kind.asStr(),
                        f.line,
                        f.column,
                        f.redacted_hint,
                    });
                }
            }
            return common.ExitCode.denied;
        }

        var loaded = try services.home.loadMergedConfig(ctx.io, ctx.gpa, octoii_dir);
        defer loaded.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("root");
            try js.write(root_path);
            try js.objectField("had_home_config");
            try js.write(loaded.had_home_config);
            try js.objectField("had_local_override");
            try js.write(loaded.had_local_override);
            try js.objectField("leaks_found");
            try js.write(@as(usize, 0));
            try common.closeJsonLine(&js);
        } else {
            try ctx.stdout.print("home check ok (root={s}, home_cfg={}, local_cfg={})\n", .{
                root_path,
                loaded.had_home_config,
                loaded.had_local_override,
            });
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "config")) {
        var loaded = try services.home.loadMergedConfig(ctx.io, ctx.gpa, octoii_dir);
        defer loaded.deinit();

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("had_home_config");
            try js.write(loaded.had_home_config);
            try js.objectField("had_local_override");
            try js.write(loaded.had_local_override);
            try js.objectField("config");
            try js.write(loaded.value);
            try common.closeJsonLine(&js);
        } else {
            const formatted = try loaded.toJsonAlloc(ctx.gpa);
            defer ctx.gpa.free(formatted);
            try ctx.stdout.print("{s}\n", .{formatted});
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "memory")) {
        var home_dir_opt: ?std.Io.Dir = octoii_dir.openDir(ctx.io, "home", .{ .iterate = true }) catch |err| switch (err) {
            error.FileNotFound => null,
            else => return err,
        };
        defer if (home_dir_opt) |*hd| hd.close(ctx.io);

        var idx_opt = if (home_dir_opt) |hd| try services.home.readFrozenMemoryIndex(ctx.io, ctx.gpa, hd) else null;
        defer if (idx_opt) |*mi| mi.deinit(ctx.gpa);

        const topics = if (home_dir_opt) |hd|
            try services.home.listMemoryTopics(ctx.io, ctx.gpa, hd)
        else
            try ctx.gpa.alloc([]u8, 0);
        defer services.home.freeStringList(ctx.gpa, topics);

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("index");
            if (idx_opt) |mi| {
                try js.beginObject();
                try js.objectField("lines_included");
                try js.write(mi.lines_included);
                try js.objectField("total_bytes");
                try js.write(mi.total_bytes);
                try js.objectField("truncated");
                try js.write(mi.truncated);
                try js.objectField("content");
                try js.write(mi.content);
                try js.endObject();
            } else {
                try js.write(null);
            }
            try js.objectField("topics");
            try js.beginArray();
            for (topics) |t| try js.write(t);
            try js.endArray();
            try common.closeJsonLine(&js);
        } else {
            if (idx_opt) |mi| {
                try ctx.stdout.print("MEMORY.md lines={d} bytes={d} truncated={}\n{s}\n", .{
                    mi.lines_included,
                    mi.total_bytes,
                    mi.truncated,
                    mi.content,
                });
            } else {
                try ctx.stdout.writeAll("(no MEMORY.md)\n");
            }
            for (topics) |t| try ctx.stdout.print("topic: {s}\n", .{t});
        }
        return common.ExitCode.ok;
    }

    if (std.mem.eql(u8, sub, "skills")) {
        var home_dir_opt: ?std.Io.Dir = octoii_dir.openDir(ctx.io, "home", .{ .iterate = true }) catch |err| switch (err) {
            error.FileNotFound => null,
            else => return err,
        };
        defer if (home_dir_opt) |*hd| hd.close(ctx.io);

        const skills = if (home_dir_opt) |hd|
            try services.home.listSkillPaths(ctx.io, ctx.gpa, hd)
        else
            try ctx.gpa.alloc([]u8, 0);
        defer services.home.freeStringList(ctx.gpa, skills);

        if (json) {
            var js = try common.openJsonOk(ctx.stdout);
            try js.objectField("skills");
            try js.beginArray();
            for (skills) |s| try js.write(s);
            try js.endArray();
            try common.closeJsonLine(&js);
        } else if (skills.len == 0) {
            try ctx.stdout.writeAll("(no skills discovered)\n");
        } else {
            for (skills) |s| try ctx.stdout.print("{s}\n", .{s});
        }
        return common.ExitCode.ok;
    }

    return error.InvalidArgument;
}

fn writeFindingsJson(
    js: *std.json.Stringify,
    file_label: []const u8,
    findings: []const services.SecretLeakFinding,
) !void {
    for (findings) |f| {
        try js.beginObject();
        try js.objectField("file");
        try js.write(file_label);
        try js.objectField("kind");
        try js.write(f.kind.asStr());
        try js.objectField("line");
        try js.write(f.line);
        try js.objectField("column");
        try js.write(f.column);
        try js.objectField("hint");
        try js.write(f.redacted_hint);
        try js.endObject();
    }
}

// =============================================================================
// `octoii exec` & `--proc-mcp` Stdio JSON-RPC 2.0 Server
// =============================================================================

var g_empty_exec_ctx: u8 = 0;

const empty_tool_executor: services.ToolExecutor = .{
    .ctx = @ptrCast(&g_empty_exec_ctx),
    .call_fn = struct {
        fn call(
            _: *anyopaque,
            _: std.mem.Allocator,
            _: []const u8,
            _: []const u8,
            _: []const u8,
        ) services.mcp.McpError!services.mcp.McpToolCallResult {
            return error.Enoent;
        }
    }.call,
};

pub fn cmdExec(ctx: common.RunContext, json: bool, args: []const []const u8) u8 {
    return cmdExecInner(ctx, json, args) catch |err| {
        common.writeError(ctx, json, @errorName(err), @errorName(err));
        return common.exitCodeForError(err);
    };
}

fn cmdExecInner(ctx: common.RunContext, json: bool, args: []const []const u8) !u8 {
    var proc_mcp = false;
    var seed_val: u64 = 1;
    var ts_ms: u64 = common.nowRealMs(ctx.io);
    var script_arg: ?[]const u8 = null;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--proc-mcp")) {
            proc_mcp = true;
            i += 1;
        } else if (std.mem.eql(u8, a, "--seed")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            seed_val = try args_mod.parseU64Arg(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--timestamp-ms")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            ts_ms = try args_mod.parseU64Arg(args[i + 1]);
            i += 2;
        } else if (std.mem.startsWith(u8, a, "-") and !std.mem.eql(u8, a, "-")) {
            return error.InvalidArgument;
        } else if (script_arg == null) {
            script_arg = a;
            i += 1;
        } else {
            return error.InvalidArgument;
        }
    }

    if (proc_mcp) {
        if (script_arg != null) return error.InvalidArgument;
        return try runProcMcpServer(ctx, seed_val, ts_ms);
    }

    const script = script_arg orelse return error.InvalidArgument;
    const script_src = if (std.mem.eql(u8, script, "-"))
        try common.readAllStdin(ctx, 256 * 1024)
    else
        script;

    var registry = services.McpRegistry.init(ctx.gpa);
    defer registry.deinit();

    var journal = services.CodeModeJournal.init(ctx.gpa, ts_ms, seed_val);
    defer journal.deinit();

    var outcome = try services.codemode.execute(
        ctx.gpa,
        .{},
        &registry,
        empty_tool_executor,
        null,
        &journal,
        script_src,
    );
    defer outcome.deinit(ctx.gpa);

    switch (outcome) {
        .completed => |comp| {
            if (json) {
                var js = try common.openJsonOk(ctx.stdout);
                try js.objectField("result");
                const parsed_val = std.json.parseFromSlice(std.json.Value, ctx.gpa, comp.result_json, .{}) catch null;
                if (parsed_val) |pv| {
                    defer pv.deinit();
                    try js.write(pv.value);
                } else {
                    try js.write(comp.result_json);
                }
                try js.objectField("journal_entries");
                try js.write(comp.journal_entries);
                try common.closeJsonLine(&js);
            } else {
                try ctx.stdout.print("{s}\n", .{comp.result_json});
            }
            return common.ExitCode.ok;
        },
        .suspended => return common.ExitCode.denied,
    }
}

fn runProcMcpServer(ctx: common.RunContext, seed_val: u64, ts_ms: u64) !u8 {
    var registry = services.McpRegistry.init(ctx.gpa);
    defer registry.deinit();

    var journal = services.CodeModeJournal.init(ctx.gpa, ts_ms, seed_val);
    defer journal.deinit();

    while (try readNextLineAlloc(ctx.stdin, ctx.gpa, MAX_JSONRPC_LINE_BYTES)) |line| {
        defer ctx.gpa.free(line);
        const trimmed = std.mem.trim(u8, line, " \t\r\n");
        if (trimmed.len == 0) continue;

        try handleJsonRpcLine(ctx, &registry, &journal, trimmed);
        ctx.stdout.flush() catch {};
    }
    return common.ExitCode.ok;
}

fn readNextLineAlloc(r: *std.Io.Reader, gpa: std.mem.Allocator, max_bytes: usize) !?[]u8 {
    var buf: std.ArrayList(u8) = .empty;
    errdefer buf.deinit(gpa);

    while (true) {
        const ch = r.takeByte() catch |err| switch (err) {
            error.EndOfStream => {
                if (buf.items.len == 0) {
                    buf.deinit(gpa);
                    return null;
                }
                return try buf.toOwnedSlice(gpa);
            },
            error.ReadFailed => return error.IoError,
        };
        if (ch == '\n') {
            return try buf.toOwnedSlice(gpa);
        }
        if (buf.items.len >= max_bytes) return error.Enospc;
        try buf.append(gpa, ch);
    }
}

fn handleJsonRpcLine(
    ctx: common.RunContext,
    registry: *const services.McpRegistry,
    journal: *services.CodeModeJournal,
    line: []const u8,
) !void {
    const parsed = std.json.parseFromSlice(std.json.Value, ctx.gpa, line, .{}) catch {
        try writeJsonRpcError(ctx.stdout, null, -32700, "parse error");
        return;
    };
    defer parsed.deinit();

    if (parsed.value != .object) {
        try writeJsonRpcError(ctx.stdout, null, -32600, "invalid request");
        return;
    }

    const obj = parsed.value.object;
    const id_val = obj.get("id");
    // Notifications have no `id` (or explicit notifications/*); reply only when `id` is non-null.
    if (id_val == null or id_val.? == .null) {
        return;
    }
    switch (id_val.?) {
        .integer, .string => {},
        else => {
            try writeJsonRpcError(ctx.stdout, null, -32600, "invalid request id");
            return;
        },
    }

    const method_val = obj.get("method") orelse {
        try writeJsonRpcError(ctx.stdout, id_val, -32600, "missing method");
        return;
    };
    if (method_val != .string) {
        try writeJsonRpcError(ctx.stdout, id_val, -32600, "invalid method");
        return;
    }
    const method = method_val.string;

    if (std.mem.eql(u8, method, "initialize")) {
        var js: std.json.Stringify = .{ .writer = ctx.stdout, .options = .{} };
        try beginJsonRpcResult(&js, id_val.?);
        try js.beginObject();
        try js.objectField("protocolVersion");
        try js.write("2024-11-05");
        try js.objectField("capabilities");
        try js.beginObject();
        try js.objectField("tools");
        try js.beginObject();
        try js.endObject();
        try js.endObject();
        try js.objectField("serverInfo");
        try js.beginObject();
        try js.objectField("name");
        try js.write("octoii-proc-mcp");
        try js.objectField("version");
        try js.write(args_mod.OCTOII_VERSION);
        try js.endObject();
        try js.endObject();
        try endJsonRpcLine(&js);
        return;
    }

    if (std.mem.eql(u8, method, "ping")) {
        var js: std.json.Stringify = .{ .writer = ctx.stdout, .options = .{} };
        try beginJsonRpcResult(&js, id_val.?);
        try js.beginObject();
        try js.endObject();
        try endJsonRpcLine(&js);
        return;
    }

    if (std.mem.eql(u8, method, "tools/list")) {
        var js: std.json.Stringify = .{ .writer = ctx.stdout, .options = .{} };
        try beginJsonRpcResult(&js, id_val.?);
        try js.beginObject();
        try js.objectField("tools");
        try js.beginArray();

        // Tool 1: `search_tools`
        try js.beginObject();
        try js.objectField("name");
        try js.write("search_tools");
        try js.objectField("description");
        try js.write("Search registered MCP tools by keyword or server prefix");
        try js.objectField("inputSchema");
        try js.beginObject();
        try js.objectField("type");
        try js.write("object");
        try js.objectField("properties");
        try js.beginObject();
        try js.objectField("query");
        try js.beginObject();
        try js.objectField("type");
        try js.write("string");
        try js.endObject();
        try js.objectField("limit");
        try js.beginObject();
        try js.objectField("type");
        try js.write("integer");
        try js.endObject();
        try js.endObject();
        try js.endObject();
        try js.endObject();

        // Tool 2: `execute`
        try js.beginObject();
        try js.objectField("name");
        try js.write("execute");
        try js.objectField("description");
        try js.write("Execute deterministic QuickJS-ng CodeMode script inside bounded sandbox");
        try js.objectField("inputSchema");
        try js.beginObject();
        try js.objectField("type");
        try js.write("object");
        try js.objectField("properties");
        try js.beginObject();
        try js.objectField("code");
        try js.beginObject();
        try js.objectField("type");
        try js.write("string");
        try js.endObject();
        try js.endObject();
        try js.objectField("required");
        try js.write(&[_][]const u8{"code"});
        try js.endObject();
        try js.endObject();

        try js.endArray();
        try js.endObject();
        try endJsonRpcLine(&js);
        return;
    }

    if (std.mem.eql(u8, method, "tools/call")) {
        const params_val = obj.get("params") orelse {
            try writeJsonRpcError(ctx.stdout, id_val, -32602, "missing params");
            return;
        };
        if (params_val != .object) {
            try writeJsonRpcError(ctx.stdout, id_val, -32602, "params must be object");
            return;
        }
        const name_val = params_val.object.get("name") orelse {
            try writeJsonRpcError(ctx.stdout, id_val, -32602, "missing tool name");
            return;
        };
        if (name_val != .string) {
            try writeJsonRpcError(ctx.stdout, id_val, -32602, "invalid tool name");
            return;
        }
        const arguments_obj: ?std.json.ObjectMap = if (params_val.object.get("arguments")) |av| switch (av) {
            .object => |m| m,
            else => null,
        } else null;

        if (std.mem.eql(u8, name_val.string, "search_tools")) {
            const query: []const u8 = if (arguments_obj) |am|
                if (am.get("query")) |qv| if (qv == .string) qv.string else "" else ""
            else
                "";
            const limit: usize = if (arguments_obj) |am|
                if (am.get("limit")) |lv| switch (lv) {
                    .integer => |n| if (n > 0) @min(@as(usize, @intCast(n)), 100) else 20,
                    else => 20,
                } else 20
            else
                20;

            const matches = try registry.searchTools(ctx.gpa, query, limit);
            defer services.mcp.freeToolSearchMatches(ctx.gpa, matches);

            var txt_aw: std.Io.Writer.Allocating = .init(ctx.gpa);
            defer txt_aw.deinit();
            var tjs: std.json.Stringify = .{ .writer = &txt_aw.writer, .options = .{} };
            try tjs.beginArray();
            for (matches) |m| {
                try tjs.beginObject();
                try tjs.objectField("tool_id");
                try tjs.write(m.tool_id);
                try tjs.objectField("description");
                try tjs.write(m.description);
                try tjs.objectField("policy");
                try tjs.write(m.policy.asStr());
                try tjs.endObject();
            }
            try tjs.endArray();

            try writeMcpToolResult(ctx.stdout, id_val.?, txt_aw.written(), false);
            return;
        }

        if (std.mem.eql(u8, name_val.string, "execute")) {
            const code_str: ?[]const u8 = if (arguments_obj) |am| blk: {
                if (am.get("code")) |cv| if (cv == .string) break :blk cv.string;
                if (am.get("script")) |sv| if (sv == .string) break :blk sv.string;
                break :blk null;
            } else null;

            const script = code_str orelse {
                try writeJsonRpcError(ctx.stdout, id_val, -32602, "execute requires string 'code' argument");
                return;
            };

            if (services.codemode.execute(
                ctx.gpa,
                .{},
                registry,
                empty_tool_executor,
                null,
                journal,
                script,
            )) |outcome_const| {
                var outcome = outcome_const;
                defer outcome.deinit(ctx.gpa);
                switch (outcome) {
                    .completed => |comp| try writeMcpToolResult(ctx.stdout, id_val.?, comp.result_json, false),
                    .suspended => try writeMcpToolResult(ctx.stdout, id_val.?, "suspended", true),
                }
            } else |err| {
                try writeMcpToolResult(ctx.stdout, id_val.?, @errorName(err), true);
            }
            return;
        }

        try writeJsonRpcError(ctx.stdout, id_val, -32602, "unknown compressed MCP tool");
        return;
    }

    try writeJsonRpcError(ctx.stdout, id_val, -32601, "method not found");
}

fn beginJsonRpcResult(js: *std.json.Stringify, id_val: std.json.Value) !void {
    try js.beginObject();
    try js.objectField("jsonrpc");
    try js.write("2.0");
    try js.objectField("id");
    try js.write(id_val);
    try js.objectField("result");
}

fn endJsonRpcLine(js: *std.json.Stringify) !void {
    try js.endObject();
    try js.writer.writeByte('\n');
}

fn writeMcpToolResult(w: *std.Io.Writer, id_val: std.json.Value, text: []const u8, is_error: bool) !void {
    var js: std.json.Stringify = .{ .writer = w, .options = .{} };
    try beginJsonRpcResult(&js, id_val);
    try js.beginObject();
    try js.objectField("content");
    try js.beginArray();
    try js.beginObject();
    try js.objectField("type");
    try js.write("text");
    try js.objectField("text");
    try js.write(text);
    try js.endObject();
    try js.endArray();
    try js.objectField("isError");
    try js.write(is_error);
    try js.endObject();
    try endJsonRpcLine(&js);
}

fn writeJsonRpcError(w: *std.Io.Writer, id_val: ?std.json.Value, code: i32, message: []const u8) !void {
    var js: std.json.Stringify = .{ .writer = w, .options = .{} };
    try js.beginObject();
    try js.objectField("jsonrpc");
    try js.write("2.0");
    try js.objectField("id");
    if (id_val) |iv| try js.write(iv) else try js.write(null);
    try js.objectField("error");
    try js.beginObject();
    try js.objectField("code");
    try js.write(code);
    try js.objectField("message");
    try js.write(message);
    try js.endObject();
    try js.endObject();
    try w.writeByte('\n');
}

// =============================================================================
// Tests
// =============================================================================

test "octoii home check/config/memory/skills catches sk-... leaks (exit 2) without echoing secret" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;
    const cli_root = @import("root.zig");

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();

    try tmp.dir.createDirPath(io, "home/skills/deploy");
    try tmp.dir.createDirPath(io, "home/memory");
    try tmp.dir.writeFile(io, .{
        .sub_path = "home/octoii.jsonc",
        .data = "{ /* synced */ \"timeout\": 5000, }",
    });
    try tmp.dir.writeFile(io, .{
        .sub_path = "local.jsonc",
        .data = "{ \"timeout\": 9000 }",
    });
    try tmp.dir.writeFile(io, .{
        .sub_path = "home/MEMORY.md",
        .data = "# Memory\n- clean index\n",
    });
    try tmp.dir.writeFile(io, .{
        .sub_path = "home/memory/notes.md",
        .data = "notes",
    });
    try tmp.dir.writeFile(io, .{
        .sub_path = "home/skills/deploy/SKILL.md",
        .data = "# Deploy Skill\n",
    });

    const root_abs = try tmp.dir.realPathFileAlloc(io, ".", gpa);
    defer gpa.free(root_abs);

    var env: std.process.Environ.Map = .init(gpa);
    defer env.deinit();

    // 1. Clean check passes (exit 0)
    const clean_chk = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "home", "check", "--root", root_abs }, "");
    defer gpa.free(clean_chk.stdout);
    defer gpa.free(clean_chk.stderr);
    try std.testing.expectEqual(@as(u8, 0), clean_chk.code);
    try std.testing.expect(std.mem.indexOf(u8, clean_chk.stdout, "\"leaks_found\":0") != null);

    // 2. config / memory / skills subcommands
    const cfg = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "home", "config", "--root", root_abs }, "");
    defer gpa.free(cfg.stdout);
    defer gpa.free(cfg.stderr);
    try std.testing.expectEqual(@as(u8, 0), cfg.code);
    try std.testing.expect(std.mem.indexOf(u8, cfg.stdout, "\"timeout\":9000") != null);

    const mem = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "home", "memory", "--root", root_abs }, "");
    defer gpa.free(mem.stdout);
    defer gpa.free(mem.stderr);
    try std.testing.expectEqual(@as(u8, 0), mem.code);
    try std.testing.expect(std.mem.indexOf(u8, mem.stdout, "memory/notes.md") != null);
    try std.testing.expect(std.mem.indexOf(u8, mem.stdout, "clean index") != null);

    const skl = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "home", "skills", "--root", root_abs }, "");
    defer gpa.free(skl.stdout);
    defer gpa.free(skl.stderr);
    try std.testing.expectEqual(@as(u8, 0), skl.code);
    try std.testing.expect(std.mem.indexOf(u8, skl.stdout, "skills/deploy/SKILL.md") != null);

    // 3. Inject sk-... plaintext key -> `home check` returns exit 2 and NEVER echoes secret bytes
    try tmp.dir.writeFile(io, .{
        .sub_path = "local.jsonc",
        .data = "{ \"api_key\": \"sk-supersecretvalue998877\" }",
    });
    const leak_chk = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "home", "check", "--root", root_abs }, "");
    defer gpa.free(leak_chk.stdout);
    defer gpa.free(leak_chk.stderr);
    try std.testing.expectEqual(@as(u8, 2), leak_chk.code);
    try std.testing.expect(std.mem.indexOf(u8, leak_chk.stderr, "PlaintextSecretDetected") != null);
    try std.testing.expect(std.mem.indexOf(u8, leak_chk.stderr, "supersecretvalue998877") == null);
    try std.testing.expect(std.mem.indexOf(u8, leak_chk.stdout, "supersecretvalue998877") == null);
}

test "octoii exec evaluates JS sandbox and --proc-mcp handles JSON-RPC 2.0 initialize/tools/list/tools/call" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;
    const cli_root = @import("root.zig");

    var env: std.process.Environ.Map = .init(gpa);
    defer env.deinit();

    // 1. `octoii exec "1 + 2 * 3" --json` -> 7
    const ex = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "exec", "1 + 2 * 3" }, "");
    defer gpa.free(ex.stdout);
    defer gpa.free(ex.stderr);
    try std.testing.expectEqual(@as(u8, 0), ex.code);
    const parsed_ex = try std.json.parseFromSlice(std.json.Value, gpa, std.mem.trimEnd(u8, ex.stdout, "\r\n"), .{});
    defer parsed_ex.deinit();
    try std.testing.expectEqual(@as(i64, 7), parsed_ex.value.object.get("result").?.integer);

    // 2. `octoii exec --proc-mcp` over stdin/stdout NDJSON
    const mcp_in =
        \\{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}
        \\{"jsonrpc":"2.0","method":"notifications/initialized"}
        \\{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}
        \\{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"execute","arguments":{"code":"6 * 7"}}}
        \\{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"search_tools","arguments":{"query":""}}}
        \\
    ;

    const mcp_res = try cli_root.runCliCapture(io, gpa, &env, &.{ "exec", "--proc-mcp" }, mcp_in);
    defer gpa.free(mcp_res.stdout);
    defer gpa.free(mcp_res.stderr);
    try std.testing.expectEqual(@as(u8, 0), mcp_res.code);

    var lines = std.mem.splitScalar(u8, std.mem.trimEnd(u8, mcp_res.stdout, "\r\n"), '\n');

    const line1 = lines.next().?;
    const p1 = try std.json.parseFromSlice(std.json.Value, gpa, line1, .{});
    defer p1.deinit();
    try std.testing.expectEqual(@as(i64, 1), p1.value.object.get("id").?.integer);
    try std.testing.expect(p1.value.object.get("result").?.object.get("serverInfo") != null);

    const line2 = lines.next().?;
    const p2 = try std.json.parseFromSlice(std.json.Value, gpa, line2, .{});
    defer p2.deinit();
    try std.testing.expectEqual(@as(i64, 2), p2.value.object.get("id").?.integer);
    const tools = p2.value.object.get("result").?.object.get("tools").?.array.items;
    try std.testing.expectEqual(@as(usize, 2), tools.len);
    try std.testing.expectEqualStrings("search_tools", tools[0].object.get("name").?.string);
    try std.testing.expectEqualStrings("execute", tools[1].object.get("name").?.string);

    const line3 = lines.next().?;
    const p3 = try std.json.parseFromSlice(std.json.Value, gpa, line3, .{});
    defer p3.deinit();
    try std.testing.expectEqual(@as(i64, 3), p3.value.object.get("id").?.integer);
    const res3 = p3.value.object.get("result").?.object;
    try std.testing.expect(!res3.get("isError").?.bool);
    try std.testing.expectEqualStrings("42", res3.get("content").?.array.items[0].object.get("text").?.string);

    const line4 = lines.next().?;
    const p4 = try std.json.parseFromSlice(std.json.Value, gpa, line4, .{});
    defer p4.deinit();
    try std.testing.expectEqual(@as(i64, 4), p4.value.object.get("id").?.integer);
    try std.testing.expect(!p4.value.object.get("result").?.object.get("isError").?.bool);

    try std.testing.expect(lines.next() == null);
}
