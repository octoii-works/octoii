//! RFC-0004 §1.2: Deterministic QuickJS-ng (`quickjs_c`) `CodeMode` sandbox with:
//! - Hard memory limit (`JS_SetMemoryLimit`), stack limit (`JS_SetMaxStackSize`),
//!   and instruction interrupt cap (`JS_SetInterruptHandler` -> `StepLimitExceeded`)
//! - Zero `quickjs-libc` OS surface; ONLY `search_tools(query)` and `call_tool(tool_id, args)`
//! - Frozen deterministic `Date.now()` (journal timestamp) and `Math.random()` (seeded PRNG)
//! - Durable `CodeModeJournal` checkpoint/replay with `(call_index, tool_id, args_digest)`
//!   branch-drift protection (`ErevConflict`), `.ask` / `schema_changed` clean suspension,
//!   and automatic large-result `Artifact` offloading (`blake3:<hash>`).

const std = @import("std");
const qjs = @import("quickjs_c");
const core = @import("../core/root.zig");
const mcp = @import("mcp.zig");

fn mkSpecialJsVal(comptime tag: comptime_int) qjs.JSValue {
    return switch (@typeInfo(qjs.JSValue)) {
        .int => @as(qjs.JSValue, @as(u64, @as(u32, @bitCast(@as(i32, tag)))) << 32),
        else => .{ .u = .{ .uint64 = 0 }, .tag = tag },
    };
}

const JS_UNDEFINED_VAL: qjs.JSValue = mkSpecialJsVal(qjs.JS_TAG_UNDEFINED);
const JS_EXCEPTION_VAL: qjs.JSValue = mkSpecialJsVal(qjs.JS_TAG_EXCEPTION);

pub const DEFAULT_MEMORY_LIMIT_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_STACK_SIZE_BYTES: usize = 256 * 1024;
pub const DEFAULT_MAX_STEPS: u64 = 10_000;
pub const DEFAULT_MAX_INLINE_RESULT_BYTES: usize = 16 * 1024;
pub const MAX_PREVIEW_BYTES: usize = 256;

pub const CodeModeError = error{
    StepLimitExceeded,
    MemoryLimitExceeded,
    ErevConflict,
    Eperm,
    Enoent,
    Etimedout,
    InvalidScript,
    JsException,
    RuntimeInitFailed,
    OutOfMemory,
};

pub const CodeModeConfig = struct {
    session_id: core.SessionId = core.SessionId.fromBytes(@splat(0)),
    memory_limit_bytes: usize = DEFAULT_MEMORY_LIMIT_BYTES,
    stack_size_bytes: usize = DEFAULT_STACK_SIZE_BYTES,
    max_steps: u64 = DEFAULT_MAX_STEPS,
    max_inline_result_bytes: usize = DEFAULT_MAX_INLINE_RESULT_BYTES,
};

pub const ToolExecutor = struct {
    ctx: *anyopaque,
    call_fn: *const fn (
        ctx: *anyopaque,
        gpa: std.mem.Allocator,
        server: []const u8,
        tool_name: []const u8,
        args_json: []const u8,
    ) mcp.McpError!mcp.McpToolCallResult,

    pub fn callTool(
        self: ToolExecutor,
        gpa: std.mem.Allocator,
        server: []const u8,
        tool_name: []const u8,
        args_json: []const u8,
    ) mcp.McpError!mcp.McpToolCallResult {
        return try self.call_fn(self.ctx, gpa, server, tool_name, args_json);
    }
};

pub const ArtifactOffloader = struct {
    ctx: *anyopaque,
    /// Stores `payload` as a session artifact and returns an owned `"blake3:<64hex>"` URI.
    offload_fn: *const fn (
        ctx: *anyopaque,
        gpa: std.mem.Allocator,
        session_id: core.SessionId,
        tool_id: []const u8,
        payload: []const u8,
    ) anyerror![]u8,

    pub fn offload(
        self: ArtifactOffloader,
        gpa: std.mem.Allocator,
        session_id: core.SessionId,
        tool_id: []const u8,
        payload: []const u8,
    ) ![]u8 {
        return try self.offload_fn(self.ctx, gpa, session_id, tool_id, payload);
    }
};

pub const JournalEntry = struct {
    call_index: u64,
    tool_id: []u8,
    args_digest: [32]u8,
    result_json: []u8,
    is_error: bool,

    fn deinit(self: *JournalEntry, gpa: std.mem.Allocator) void {
        gpa.free(self.tool_id);
        gpa.free(self.result_json);
        self.* = undefined;
    }
};

pub const SuspendReason = enum(u8) {
    policy_ask = 0,
    schema_changed = 1,
};

pub const SuspendedCall = struct {
    call_index: u64,
    tool_id: []u8,
    args_json: []u8,
    args_digest: [32]u8,
    schema_digest: [32]u8,
    ask_digest: [32]u8,
    reason: SuspendReason,

    pub fn deinit(self: *SuspendedCall, gpa: std.mem.Allocator) void {
        gpa.free(self.tool_id);
        gpa.free(self.args_json);
        self.* = undefined;
    }
};

const ApprovedOnce = struct {
    call_index: u64,
    tool_id: []u8,
    args_digest: [32]u8,

    fn deinit(self: *ApprovedOnce, gpa: std.mem.Allocator) void {
        gpa.free(self.tool_id);
        self.* = undefined;
    }
};

/// Durable replay log for deterministic CodeMode resume across `ask.request` gates.
pub const CodeModeJournal = struct {
    gpa: std.mem.Allocator,
    seed_timestamp_ms: u64,
    rng_seed: u64,
    entries: std.ArrayList(JournalEntry) = .empty,
    approved_once: ?ApprovedOnce = null,

    pub fn init(gpa: std.mem.Allocator, seed_timestamp_ms: u64, rng_seed: u64) CodeModeJournal {
        return .{
            .gpa = gpa,
            .seed_timestamp_ms = seed_timestamp_ms,
            .rng_seed = rng_seed,
        };
    }

    pub fn deinit(self: *CodeModeJournal) void {
        for (self.entries.items) |*e| e.deinit(self.gpa);
        self.entries.deinit(self.gpa);
        if (self.approved_once) |*ap| ap.deinit(self.gpa);
        self.* = undefined;
    }

    /// Injects an externally executed / pre-approved tool outcome directly into the journal
    /// at the expected sequential `call_index`.
    pub fn recordCallResult(
        self: *CodeModeJournal,
        call_index: u64,
        tool_id: []const u8,
        args_digest: [32]u8,
        result_json: []const u8,
        is_error: bool,
    ) (error{ErevConflict} || std.mem.Allocator.Error)!void {
        if (call_index != self.entries.items.len) return error.ErevConflict;

        const tid_dup = try self.gpa.dupe(u8, tool_id);
        errdefer self.gpa.free(tid_dup);
        const res_dup = try self.gpa.dupe(u8, result_json);
        errdefer self.gpa.free(res_dup);

        try self.entries.append(self.gpa, .{
            .call_index = call_index,
            .tool_id = tid_dup,
            .args_digest = args_digest,
            .result_json = res_dup,
            .is_error = is_error,
        });
    }

    /// Authorizes `execute` to run the real `ToolExecutor` once at `(call_index, tool_id, args_digest)`
    /// for a `.ask` tool on the next replay, automatically journaling the result afterward.
    pub fn approvePendingOnce(
        self: *CodeModeJournal,
        call_index: u64,
        tool_id: []const u8,
        args_digest: [32]u8,
    ) std.mem.Allocator.Error!void {
        if (self.approved_once) |*old| old.deinit(self.gpa);
        self.approved_once = .{
            .call_index = call_index,
            .tool_id = try self.gpa.dupe(u8, tool_id),
            .args_digest = args_digest,
        };
    }

    fn consumeApproval(self: *CodeModeJournal, call_index: u64, tool_id: []const u8, args_digest: [32]u8) bool {
        if (self.approved_once) |*ap| {
            if (ap.call_index == call_index and
                std.mem.eql(u8, ap.tool_id, tool_id) and
                std.mem.eql(u8, &ap.args_digest, &args_digest))
            {
                ap.deinit(self.gpa);
                self.approved_once = null;
                return true;
            }
        }
        return false;
    }
};

pub const ExecutionOutcome = union(enum) {
    completed: struct {
        result_json: []u8,
        journal_entries: usize,
    },
    suspended: SuspendedCall,

    pub fn deinit(self: *ExecutionOutcome, gpa: std.mem.Allocator) void {
        switch (self.*) {
            .completed => |*c| gpa.free(c.result_json),
            .suspended => |*s| s.deinit(gpa),
        }
        self.* = undefined;
    }
};

const AbortKind = union(enum) {
    none,
    step_limit,
    memory_limit,
    rev_conflict,
    eperm,
    enoent,
    etimedout,
    oom,
    transport_failed,
    suspended: SuspendedCall,
};

const ExecState = struct {
    gpa: std.mem.Allocator,
    cfg: CodeModeConfig,
    registry: *const mcp.McpRegistry,
    executor: ToolExecutor,
    offloader: ?ArtifactOffloader,
    journal: *CodeModeJournal,
    rng: std.Random.SplitMix64,
    next_call_index: u64 = 0,
    steps: u64 = 0,
    abort: AbortKind = .none,

    fn deinitAbort(self: *ExecState) void {
        switch (self.abort) {
            .suspended => |*s| s.deinit(self.gpa),
            else => {},
        }
        self.abort = .none;
    }
};

pub fn computeArgsDigest(args_json: []const u8) [32]u8 {
    var digest: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(args_json, &digest, .{});
    return digest;
}

pub fn computeAskDigest(
    call_index: u64,
    tool_id: []const u8,
    args_digest: [32]u8,
    schema_digest: [32]u8,
) [32]u8 {
    var h = std.crypto.hash.Blake3.init(.{});
    h.update("octoii-codemode-ask-v1\x00");
    var idx_buf: [8]u8 = undefined;
    std.mem.writeInt(u64, &idx_buf, call_index, .big);
    h.update(&idx_buf);
    var len_buf: [8]u8 = undefined;
    std.mem.writeInt(u64, &len_buf, tool_id.len, .big);
    h.update(&len_buf);
    h.update(tool_id);
    h.update(&args_digest);
    h.update(&schema_digest);
    var out: [32]u8 = undefined;
    h.final(&out);
    return out;
}

/// Evaluates `script` inside an isolated, deterministic QuickJS-ng runtime backed by
/// `journal`, `registry`, `executor`, and optional `offloader`.
pub fn execute(
    gpa: std.mem.Allocator,
    cfg: CodeModeConfig,
    registry: *const mcp.McpRegistry,
    executor: ToolExecutor,
    offloader: ?ArtifactOffloader,
    journal: *CodeModeJournal,
    script: []const u8,
) CodeModeError!ExecutionOutcome {
    if (std.mem.indexOfScalar(u8, script, 0) != null) return error.InvalidScript;

    const rt = qjs.JS_NewRuntime() orelse return error.RuntimeInitFailed;
    defer qjs.JS_FreeRuntime(rt);

    qjs.JS_SetMemoryLimit(rt, cfg.memory_limit_bytes);
    qjs.JS_SetMaxStackSize(rt, cfg.stack_size_bytes);
    qjs.JS_SetCanBlock(rt, false);

    var state: ExecState = .{
        .gpa = gpa,
        .cfg = cfg,
        .registry = registry,
        .executor = executor,
        .offloader = offloader,
        .journal = journal,
        .rng = std.Random.SplitMix64.init(journal.rng_seed),
    };
    errdefer state.deinitAbort();

    qjs.JS_SetInterruptHandler(rt, interruptHandlerCb, &state);

    const ctx = qjs.JS_NewContext(rt) orelse return error.RuntimeInitFailed;
    defer qjs.JS_FreeContext(ctx);
    qjs.JS_SetContextOpaque(ctx, &state);

    try installSandboxBindings(ctx, &state);

    const script_z = try gpa.dupeSentinel(u8, script, 0);
    defer gpa.free(script_z);

    const eval_val = qjs.JS_Eval(ctx, script_z.ptr, script.len, "<codemode>", qjs.JS_EVAL_TYPE_GLOBAL);
    defer qjs.JS_FreeValue(ctx, eval_val);

    // Check explicit host-initiated aborts/suspends first so uncaught/internal states map accurately.
    switch (state.abort) {
        .none => {},
        .step_limit => return error.StepLimitExceeded,
        .memory_limit => return error.MemoryLimitExceeded,
        .rev_conflict => return error.ErevConflict,
        .eperm => return error.Eperm,
        .enoent => return error.Enoent,
        .etimedout => return error.Etimedout,
        .oom => return error.OutOfMemory,
        .transport_failed => return error.JsException,
        .suspended => |susp| {
            state.abort = .none;
            return .{ .suspended = susp };
        },
    }

    if (qjs.JS_IsException(eval_val)) {
        const exc = qjs.JS_GetException(ctx);
        defer qjs.JS_FreeValue(ctx, exc);

        var exc_str_len: usize = 0;
        const exc_cstr = qjs.JS_ToCStringLen(ctx, &exc_str_len, exc);
        if (exc_cstr == null) {
            return error.MemoryLimitExceeded;
        }
        defer qjs.JS_FreeCString(ctx, exc_cstr);
        const msg = exc_cstr[0..exc_str_len];
        if (std.mem.indexOf(u8, msg, "out of memory") != null) {
            return error.MemoryLimitExceeded;
        }
        if (state.steps > state.cfg.max_steps or std.mem.indexOf(u8, msg, "interrupted") != null) {
            return error.StepLimitExceeded;
        }
        return error.JsException;
    }

    const result_json = serializeJsValueJson(gpa, ctx, eval_val) catch |err| switch (err) {
        error.MemoryLimitExceeded => return error.MemoryLimitExceeded,
        error.OutOfMemory => return error.OutOfMemory,
    };

    return .{ .completed = .{
        .result_json = result_json,
        .journal_entries = journal.entries.items.len,
    } };
}

fn interruptHandlerCb(_: ?*qjs.JSContext, opaque_ptr: ?*anyopaque) callconv(.c) c_int {
    const state: *ExecState = @ptrCast(@alignCast(opaque_ptr orelse return 1));
    if (state.abort != .none) return 1;
    state.steps +|= 1;
    if (state.steps > state.cfg.max_steps) {
        state.abort = .step_limit;
        return 1;
    }
    return 0;
}

fn installSandboxBindings(ctx: *qjs.JSContext, _: *ExecState) CodeModeError!void {
    const global = qjs.JS_GetGlobalObject(ctx);
    defer qjs.JS_FreeValue(ctx, global);

    // Override Date.now() AND zero-arg `new Date()` to freeze timestamp at `journal.seed_timestamp_ms`.
    const date_obj = qjs.JS_GetPropertyStr(ctx, global, "Date");
    defer qjs.JS_FreeValue(ctx, date_obj);
    if (!qjs.JS_IsUndefined(date_obj) and !qjs.JS_IsException(date_obj)) {
        const date_now_fn = qjs.JS_NewCFunction(ctx, jsDateNowFn, "now", 0);
        if (qjs.JS_SetPropertyStr(ctx, date_obj, "now", date_now_fn) < 0) {
            return error.RuntimeInitFailed;
        }
        const freeze_date_js =
            \\(function() {
            \\  const OrigDate = Date;
            \\  const frozenNow = OrigDate.now;
            \\  function FrozenDate(...args) {
            \\    if (new.target) {
            \\      return args.length === 0 ? new OrigDate(frozenNow()) : new OrigDate(...args);
            \\    }
            \\    return new OrigDate(frozenNow()).toString();
            \\  }
            \\  FrozenDate.prototype = OrigDate.prototype;
            \\  FrozenDate.now = frozenNow;
            \\  FrozenDate.parse = OrigDate.parse;
            \\  FrozenDate.UTC = OrigDate.UTC;
            \\  globalThis.Date = FrozenDate;
            \\})();
        ;
        const fd_val = qjs.JS_Eval(ctx, freeze_date_js.ptr, freeze_date_js.len, "<freeze_date>", qjs.JS_EVAL_TYPE_GLOBAL);
        defer qjs.JS_FreeValue(ctx, fd_val);
        if (qjs.JS_IsException(fd_val)) return error.RuntimeInitFailed;
    }

    // Override Math.random() with deterministic seeded PRNG.
    const math_obj = qjs.JS_GetPropertyStr(ctx, global, "Math");
    defer qjs.JS_FreeValue(ctx, math_obj);
    if (!qjs.JS_IsUndefined(math_obj) and !qjs.JS_IsException(math_obj)) {
        const math_rand_fn = qjs.JS_NewCFunction(ctx, jsMathRandomFn, "random", 0);
        if (qjs.JS_SetPropertyStr(ctx, math_obj, "random", math_rand_fn) < 0) {
            return error.RuntimeInitFailed;
        }
    }

    // Expose ONLY `search_tools` and `call_tool` on global scope.
    const search_fn = qjs.JS_NewCFunction(ctx, jsSearchToolsFn, "search_tools", 2);
    if (qjs.JS_SetPropertyStr(ctx, global, "search_tools", search_fn) < 0) {
        return error.RuntimeInitFailed;
    }

    const call_fn = qjs.JS_NewCFunction(ctx, jsCallToolFn, "call_tool", 2);
    if (qjs.JS_SetPropertyStr(ctx, global, "call_tool", call_fn) < 0) {
        return error.RuntimeInitFailed;
    }
}

fn getExecState(ctx: ?*qjs.JSContext) ?*ExecState {
    const c = ctx orelse return null;
    const ptr = qjs.JS_GetContextOpaque(c) orelse return null;
    return @ptrCast(@alignCast(ptr));
}

fn jsDateNowFn(ctx: ?*qjs.JSContext, _: qjs.JSValue, _: c_int, _: [*c]qjs.JSValue) callconv(.c) qjs.JSValue {
    const state = getExecState(ctx) orelse return JS_EXCEPTION_VAL;
    return qjs.JS_NewFloat64(ctx, @floatFromInt(state.journal.seed_timestamp_ms));
}

fn jsMathRandomFn(ctx: ?*qjs.JSContext, _: qjs.JSValue, _: c_int, _: [*c]qjs.JSValue) callconv(.c) qjs.JSValue {
    const state = getExecState(ctx) orelse return JS_EXCEPTION_VAL;
    const bits = state.rng.next();
    // Standard IEEE-754 uniform float in [0, 1) using top 53 bits.
    const val = @as(f64, @floatFromInt(bits >> 11)) / @as(f64, @floatFromInt(@as(u64, 1) << 53));
    return qjs.JS_NewFloat64(ctx, val);
}

fn jsSearchToolsFn(ctx: ?*qjs.JSContext, _: qjs.JSValue, argc: c_int, argv: [*c]qjs.JSValue) callconv(.c) qjs.JSValue {
    const c = ctx orelse return JS_EXCEPTION_VAL;
    const state = getExecState(c) orelse return JS_EXCEPTION_VAL;
    if (state.abort != .none) return qjs.JS_ThrowInternalError(c, "execution aborted");

    var owned_query: []const u8 = "";
    var c_ptr: [*c]const u8 = null;
    defer if (c_ptr != null) qjs.JS_FreeCString(c, c_ptr);

    if (argc >= 1 and !qjs.JS_IsUndefined(argv[0]) and !qjs.JS_IsNull(argv[0])) {
        if (!qjs.JS_IsString(argv[0])) {
            return qjs.JS_ThrowTypeError(c, "search_tools(query, [limit]): query must be a string");
        }
        var qlen: usize = 0;
        c_ptr = qjs.JS_ToCStringLen(c, &qlen, argv[0]);
        if (c_ptr == null) {
            if (state.abort == .none) state.abort = .memory_limit;
            return JS_EXCEPTION_VAL;
        }
        owned_query = c_ptr[0..qlen];
    }

    var limit: usize = 20;
    if (argc >= 2 and !qjs.JS_IsUndefined(argv[1]) and !qjs.JS_IsNull(argv[1])) {
        var lim_i32: i32 = 20;
        if (qjs.JS_ToInt32(c, &lim_i32, argv[1]) != 0 or lim_i32 < 0) {
            return qjs.JS_ThrowTypeError(c, "search_tools(query, [limit]): invalid limit");
        }
        limit = @min(@as(usize, @intCast(lim_i32)), 100);
    }

    const matches = state.registry.searchTools(state.gpa, owned_query, limit) catch {
        if (state.abort == .none) state.abort = .oom;
        return qjs.JS_ThrowInternalError(c, "host OOM during search_tools");
    };
    defer mcp.freeToolSearchMatches(state.gpa, matches);

    var aw: std.Io.Writer.Allocating = .init(state.gpa);
    defer aw.deinit();
    var js: std.json.Stringify = .{ .writer = &aw.writer, .options = .{} };
    serializeMatchesJson(&js, state.gpa, matches) catch {
        if (state.abort == .none) state.abort = .oom;
        return qjs.JS_ThrowInternalError(c, "host OOM serializing search_tools");
    };

    const json_z = aw.toOwnedSliceSentinel(0) catch {
        if (state.abort == .none) state.abort = .oom;
        return qjs.JS_ThrowInternalError(c, "host OOM finalizing search_tools");
    };
    defer state.gpa.free(json_z);

    return qjs.JS_ParseJSON(c, json_z.ptr, json_z.len, "<search_tools>");
}

fn serializeMatchesJson(js: *std.json.Stringify, gpa: std.mem.Allocator, matches: []const mcp.ToolSearchMatch) !void {
    try js.beginArray();
    for (matches) |m| {
        try js.beginObject();
        try js.objectField("tool_id");
        try js.write(m.tool_id);
        try js.objectField("server");
        try js.write(m.server);
        try js.objectField("name");
        try js.write(m.name);
        try js.objectField("description");
        try js.write(m.description);
        try js.objectField("policy");
        try js.write(m.policy.asStr());
        try js.objectField("schema_changed");
        try js.write(m.schema_changed);
        try js.objectField("input_schema");
        const parsed_sch = std.json.parseFromSlice(std.json.Value, gpa, m.input_schema_json, .{}) catch null;
        if (parsed_sch) |ps| {
            defer ps.deinit();
            try js.write(ps.value);
        } else {
            try js.write(m.input_schema_json);
        }
        try js.endObject();
    }
    try js.endArray();
}

fn jsCallToolFn(ctx: ?*qjs.JSContext, _: qjs.JSValue, argc: c_int, argv: [*c]qjs.JSValue) callconv(.c) qjs.JSValue {
    const c = ctx orelse return JS_EXCEPTION_VAL;
    const state = getExecState(c) orelse return JS_EXCEPTION_VAL;
    if (state.abort != .none) return qjs.JS_ThrowInternalError(c, "execution aborted");

    if (argc < 1 or !qjs.JS_IsString(argv[0])) {
        return qjs.JS_ThrowTypeError(c, "call_tool(tool_id, args): first argument must be tool_id string");
    }

    var tid_len: usize = 0;
    const tid_cstr = qjs.JS_ToCStringLen(c, &tid_len, argv[0]);
    if (tid_cstr == null) {
        if (state.abort == .none) state.abort = .memory_limit;
        return JS_EXCEPTION_VAL;
    }
    defer qjs.JS_FreeCString(c, tid_cstr);
    const tool_id = tid_cstr[0..tid_len];

    const args_json = extractArgsJson(state, c, argc, argv) catch |err| switch (err) {
        error.InvalidJson => return qjs.JS_ThrowTypeError(c, "call_tool(tool_id, args): invalid JSON arguments"),
        error.MemoryLimitExceeded => {
            if (state.abort == .none) state.abort = .memory_limit;
            return JS_EXCEPTION_VAL;
        },
        error.OutOfMemory => {
            if (state.abort == .none) state.abort = .oom;
            return qjs.JS_ThrowInternalError(c, "host OOM in call_tool");
        },
    };
    defer state.gpa.free(args_json);

    const args_digest = computeArgsDigest(args_json);
    const call_index = state.next_call_index;
    state.next_call_index += 1;

    // 1. Durable Journal replay check (by monotonic `call_index`)
    if (call_index < state.journal.entries.items.len) {
        const entry = state.journal.entries.items[call_index];
        if (!std.mem.eql(u8, entry.tool_id, tool_id) or !std.mem.eql(u8, &entry.args_digest, &args_digest)) {
            if (state.abort == .none) state.abort = .rev_conflict;
            return qjs.JS_ThrowInternalError(c, "EREV_CONFLICT: CodeMode replay branch drift");
        }
        if (entry.is_error) {
            return qjs.JS_ThrowPlainError(c, "cached tool call returned error");
        }
        return parseJsonOrStringToJs(state, c, entry.result_json);
    }

    // 2. Policy & Rug-Pull check before calling external ToolExecutor
    const auth = state.registry.authorizeTool(tool_id) catch |err| switch (err) {
        error.Enoent => {
            if (state.abort == .none) state.abort = .enoent;
            return qjs.JS_ThrowInternalError(c, "ENOENT: unknown MCP tool");
        },
        else => {
            if (state.abort == .none) state.abort = .eperm;
            return qjs.JS_ThrowInternalError(c, "EPERM: tool authorization failed");
        },
    };

    if (auth.policy == .deny) {
        if (state.abort == .none) state.abort = .eperm;
        return qjs.JS_ThrowInternalError(c, "EPERM: tool policy is deny");
    }

    if (auth.schema_changed) {
        return suspendUncatchable(state, c, call_index, tool_id, args_json, args_digest, auth.schema_digest, .schema_changed);
    }

    if (auth.policy == .ask and !state.journal.consumeApproval(call_index, tool_id, args_digest)) {
        return suspendUncatchable(state, c, call_index, tool_id, args_json, args_digest, auth.schema_digest, .policy_ask);
    }

    // 3. Execute live tool
    var call_res = state.executor.callTool(state.gpa, auth.server, auth.tool_name, args_json) catch |err| {
        if (state.abort == .none) {
            state.abort = switch (err) {
                error.Eperm => .eperm,
                error.Enoent => .enoent,
                error.Etimedout => .etimedout,
                error.OutOfMemory => .oom,
                else => .transport_failed,
            };
        }
        return qjs.JS_ThrowInternalError(c, "MCP tool execution failed");
    };
    defer call_res.deinit(state.gpa);

    // 4. Offload huge tool output into Session Artifact (digest pointer + bounded preview)
    const final_json = maybeOffloadLargeResult(state, tool_id, call_res.content_json) catch {
        if (state.abort == .none) state.abort = .oom;
        return qjs.JS_ThrowInternalError(c, "failed to offload large tool artifact");
    };
    defer state.gpa.free(final_json);

    // 5. Append settled result to Durable CodeModeJournal
    state.journal.recordCallResult(call_index, tool_id, args_digest, final_json, call_res.is_error) catch {
        if (state.abort == .none) state.abort = .rev_conflict;
        return qjs.JS_ThrowInternalError(c, "EREV_CONFLICT: failed to append journal entry");
    };

    if (call_res.is_error) {
        return qjs.JS_ThrowPlainError(c, "tool execution reported isError=true");
    }
    return parseJsonOrStringToJs(state, c, final_json);
}

fn suspendUncatchable(
    state: *ExecState,
    ctx: *qjs.JSContext,
    call_index: u64,
    tool_id: []const u8,
    args_json: []const u8,
    args_digest: [32]u8,
    schema_digest: [32]u8,
    reason: SuspendReason,
) qjs.JSValue {
    const tid_dup = state.gpa.dupe(u8, tool_id) catch {
        if (state.abort == .none) state.abort = .oom;
        return qjs.JS_ThrowInternalError(ctx, "OOM suspending CodeMode");
    };
    errdefer state.gpa.free(tid_dup);
    const args_dup = state.gpa.dupe(u8, args_json) catch {
        if (state.abort == .none) state.abort = .oom;
        return qjs.JS_ThrowInternalError(ctx, "OOM suspending CodeMode");
    };

    state.deinitAbort();
    state.abort = .{ .suspended = .{
        .call_index = call_index,
        .tool_id = tid_dup,
        .args_json = args_dup,
        .args_digest = args_digest,
        .schema_digest = schema_digest,
        .ask_digest = computeAskDigest(call_index, tool_id, args_digest, schema_digest),
        .reason = reason,
    } };
    return qjs.JS_ThrowInternalError(ctx, "SUSPENDED: waiting for human approval");
}

fn extractArgsJson(
    state: *ExecState,
    ctx: *qjs.JSContext,
    argc: c_int,
    argv: [*c]qjs.JSValue,
) error{ InvalidJson, MemoryLimitExceeded, OutOfMemory }![]u8 {
    if (argc < 2 or qjs.JS_IsUndefined(argv[1]) or qjs.JS_IsNull(argv[1])) {
        return try state.gpa.dupe(u8, "{}");
    }
    if (qjs.JS_IsString(argv[1])) {
        var slen: usize = 0;
        const sptr = qjs.JS_ToCStringLen(ctx, &slen, argv[1]);
        if (sptr == null) return error.MemoryLimitExceeded;
        defer qjs.JS_FreeCString(ctx, sptr);
        const raw = sptr[0..slen];
        const trimmed = std.mem.trim(u8, raw, " \t\r\n");
        if (trimmed.len == 0) return try state.gpa.dupe(u8, "{}");
        const parsed = std.json.parseFromSlice(std.json.Value, state.gpa, trimmed, .{}) catch return error.InvalidJson;
        parsed.deinit();
        return try state.gpa.dupe(u8, trimmed);
    }

    const str_val = qjs.JS_JSONStringify(ctx, argv[1], JS_UNDEFINED_VAL, JS_UNDEFINED_VAL);
    defer qjs.JS_FreeValue(ctx, str_val);
    if (qjs.JS_IsException(str_val)) return error.MemoryLimitExceeded;
    if (!qjs.JS_IsString(str_val)) return error.InvalidJson;

    var len: usize = 0;
    const cstr = qjs.JS_ToCStringLen(ctx, &len, str_val);
    if (cstr == null) return error.MemoryLimitExceeded;
    defer qjs.JS_FreeCString(ctx, cstr);
    return try state.gpa.dupe(u8, cstr[0..len]);
}

fn maybeOffloadLargeResult(state: *ExecState, tool_id: []const u8, raw_json: []const u8) ![]u8 {
    if (raw_json.len <= state.cfg.max_inline_result_bytes) {
        return try state.gpa.dupe(u8, raw_json);
    }

    const artifact_uri: []u8 = if (state.offloader) |off|
        try off.offload(state.gpa, state.cfg.session_id, tool_id, raw_json)
    else blk: {
        const hex = core.artifact.computeBlake3Hex(raw_json);
        break :blk try std.fmt.allocPrint(state.gpa, "blake3:{s}", .{hex});
    };
    defer state.gpa.free(artifact_uri);

    const preview_cap = @min(raw_json.len, MAX_PREVIEW_BYTES);
    const preview_end = floorUtf8Preview(raw_json[0..preview_cap]);

    var aw: std.Io.Writer.Allocating = .init(state.gpa);
    errdefer aw.deinit();
    var js: std.json.Stringify = .{ .writer = &aw.writer, .options = .{} };
    try js.beginObject();
    try js.objectField("offloaded");
    try js.write(true);
    try js.objectField("artifact_uri");
    try js.write(artifact_uri);
    try js.objectField("size_bytes");
    try js.write(raw_json.len);
    try js.objectField("preview");
    try js.write(raw_json[0..preview_end]);
    try js.endObject();
    return try aw.toOwnedSlice();
}

fn floorUtf8Preview(slice: []const u8) usize {
    if (slice.len == 0) return 0;
    var end = slice.len;
    while (end > 0) : (end -= 1) {
        if (std.unicode.utf8ValidateSlice(slice[0..end])) return end;
    }
    return 0;
}

fn parseJsonOrStringToJs(state: *ExecState, ctx: *qjs.JSContext, json_bytes: []const u8) qjs.JSValue {
    const z = state.gpa.dupeSentinel(u8, json_bytes, 0) catch {
        if (state.abort == .none) state.abort = .oom;
        return qjs.JS_ThrowInternalError(ctx, "OOM parsing tool result");
    };
    defer state.gpa.free(z);

    const parsed = qjs.JS_ParseJSON(ctx, z.ptr, z.len, "<tool_result>");
    if (!qjs.JS_IsException(parsed)) return parsed;

    // Clear parse exception and fall back to returning string value safely.
    const exc = qjs.JS_GetException(ctx);
    qjs.JS_FreeValue(ctx, exc);
    return qjs.JS_NewStringLen(ctx, z.ptr, z.len);
}

fn serializeJsValueJson(
    gpa: std.mem.Allocator,
    ctx: *qjs.JSContext,
    val: qjs.JSValueConst,
) error{ MemoryLimitExceeded, OutOfMemory }![]u8 {
    if (qjs.JS_IsUndefined(val)) {
        return try gpa.dupe(u8, "null");
    }
    const json_val = qjs.JS_JSONStringify(ctx, val, JS_UNDEFINED_VAL, JS_UNDEFINED_VAL);
    defer qjs.JS_FreeValue(ctx, json_val);

    if (qjs.JS_IsException(json_val)) return error.MemoryLimitExceeded;
    if (qjs.JS_IsUndefined(json_val)) return try gpa.dupe(u8, "null");

    var len: usize = 0;
    const cstr = qjs.JS_ToCStringLen(ctx, &len, json_val);
    if (cstr == null) return error.MemoryLimitExceeded;
    defer qjs.JS_FreeCString(ctx, cstr);
    return try gpa.dupe(u8, cstr[0..len]);
}

// =============================================================================
// Tests
// =============================================================================

const MockExecutor = struct {
    gpa: std.mem.Allocator,
    step0_calls: usize = 0,
    total_calls: usize = 0,
    huge_mode: bool = false,

    fn executor(self: *MockExecutor) ToolExecutor {
        return .{
            .ctx = @ptrCast(self),
            .call_fn = callImpl,
        };
    }

    fn callImpl(
        ptr: *anyopaque,
        gpa: std.mem.Allocator,
        server: []const u8,
        tool_name: []const u8,
        args_json: []const u8,
    ) mcp.McpError!mcp.McpToolCallResult {
        _ = server;
        _ = args_json;
        const self: *MockExecutor = @ptrCast(@alignCast(ptr));
        self.total_calls += 1;
        if (std.mem.eql(u8, tool_name, "step0")) {
            self.step0_calls += 1;
            return .{
                .content_json = try gpa.dupe(u8, "{\"value\":10}"),
                .is_error = false,
            };
        }
        if (std.mem.eql(u8, tool_name, "huge") or self.huge_mode) {
            const big = try gpa.alloc(u8, 32 * 1024);
            defer gpa.free(big);
            @memset(big, 'Z');
            return .{
                .content_json = try std.fmt.allocPrint(gpa, "{{\"blob\":\"{s}\"}}", .{big}),
                .is_error = false,
            };
        }
        return .{
            .content_json = try gpa.dupe(u8, "{\"value\":32}"),
            .is_error = false,
        };
    }
};

const MockOffloader = struct {
    calls: usize = 0,
    last_uri: ?[]u8 = null,
    gpa: std.mem.Allocator,

    fn offloader(self: *MockOffloader) ArtifactOffloader {
        return .{
            .ctx = @ptrCast(self),
            .offload_fn = offloadImpl,
        };
    }

    fn deinit(self: *MockOffloader) void {
        if (self.last_uri) |u| self.gpa.free(u);
        self.* = undefined;
    }

    fn offloadImpl(
        ptr: *anyopaque,
        gpa: std.mem.Allocator,
        _: core.SessionId,
        _: []const u8,
        payload: []const u8,
    ) anyerror![]u8 {
        const self: *MockOffloader = @ptrCast(@alignCast(ptr));
        self.calls += 1;
        const hex = core.artifact.computeBlake3Hex(payload);
        if (self.last_uri) |old| self.gpa.free(old);
        self.last_uri = try std.fmt.allocPrint(self.gpa, "blake3:{s}", .{hex});
        return try gpa.dupe(u8, self.last_uri.?);
    }
};

test "CodeMode executes search_tools + call_tool and isolates OS globals" {
    const gpa = std.testing.allocator;

    var reg = mcp.McpRegistry.init(gpa);
    defer reg.deinit();
    try reg.registerOrRefreshServer("demo", &.{
        .{ .server = "demo", .name = "step0", .description = "Fetch seed metric", .input_schema_json = "{}", .policy = .allow },
        .{ .server = "demo", .name = "add32", .description = "Return second metric", .input_schema_json = "{}", .policy = .allow },
        .{ .server = "demo", .name = "forbidden", .description = "Denied", .input_schema_json = "{}", .policy = .deny },
    }, true);

    var mock: MockExecutor = .{ .gpa = gpa };
    var journal = CodeModeJournal.init(gpa, 1_700_000_000_000, 12345);
    defer journal.deinit();

    const script =
        \\const found = search_tools("metric");
        \\const a = call_tool(found[0].tool_id, { key: "k1" });
        \\const b = call_tool("demo.step0", { key: "k0" });
        \\({ count: found.length, sum: a.value + b.value, has_os: typeof os !== "undefined", has_std: typeof std !== "undefined" });
    ;

    var outcome = try execute(gpa, .{}, &reg, mock.executor(), null, &journal, script);
    defer outcome.deinit(gpa);

    try std.testing.expect(outcome == .completed);
    try std.testing.expectEqual(@as(usize, 2), outcome.completed.journal_entries);
    try std.testing.expect(std.mem.indexOf(u8, outcome.completed.result_json, "\"count\":2") != null);
    try std.testing.expect(std.mem.indexOf(u8, outcome.completed.result_json, "\"sum\":42") != null);
    try std.testing.expect(std.mem.indexOf(u8, outcome.completed.result_json, "\"has_os\":false") != null);
    try std.testing.expect(std.mem.indexOf(u8, outcome.completed.result_json, "\"has_std\":false") != null);

    // Calling a `.deny` tool fails with `error.Eperm` (even inside JS try/catch)
    var deny_journal = CodeModeJournal.init(gpa, 1_700_000_000_000, 1);
    defer deny_journal.deinit();
    try std.testing.expectError(error.Eperm, execute(
        gpa,
        .{},
        &reg,
        mock.executor(),
        null,
        &deny_journal,
        "try { call_tool('demo.forbidden', {}); } catch (e) {}",
    ));
}

test "CodeMode enforces StepLimitExceeded on infinite loop and MemoryLimitExceeded on memory bomb with zero leaks" {
    const gpa = std.testing.allocator;

    var reg = mcp.McpRegistry.init(gpa);
    defer reg.deinit();
    var mock: MockExecutor = .{ .gpa = gpa };

    // 1. Infinite loop -> StepLimitExceeded
    var j1 = CodeModeJournal.init(gpa, 1000, 1);
    defer j1.deinit();
    try std.testing.expectError(error.StepLimitExceeded, execute(
        gpa,
        .{ .max_steps = 30 },
        &reg,
        mock.executor(),
        null,
        &j1,
        "while (true) {}",
    ));

    // 2. Memory bomb (bypassing O(1) string ropes with real heap allocations) -> MemoryLimitExceeded with zero leaks
    var j2 = CodeModeJournal.init(gpa, 1000, 1);
    defer j2.deinit();
    try std.testing.expectError(error.MemoryLimitExceeded, execute(
        gpa,
        .{ .memory_limit_bytes = 512 * 1024, .max_steps = 500 },
        &reg,
        mock.executor(),
        null,
        &j2,
        "const bufs = []; for (let i = 0; i < 64; i++) { bufs.push(new Uint8Array(32768)); } bufs.length;",
    ));
}

test "CodeMode deterministic Date.now/Math.random, Durable suspend/resume without re-running step0, ErevConflict on branch drift, and Artifact offload" {
    const gpa = std.testing.allocator;

    var reg = mcp.McpRegistry.init(gpa);
    defer reg.deinit();
    try reg.registerOrRefreshServer("srv", &.{
        .{ .server = "srv", .name = "step0", .description = "Read initial data", .input_schema_json = "{}", .policy = .allow },
        .{ .server = "srv", .name = "deploy", .description = "Deploy requires ask approval", .input_schema_json = "{}", .policy = .ask },
        .{ .server = "srv", .name = "huge", .description = "Large payload", .input_schema_json = "{}", .policy = .allow },
    }, true);

    var mock: MockExecutor = .{ .gpa = gpa };
    var offloader: MockOffloader = .{ .gpa = gpa };
    defer offloader.deinit();

    var journal = CodeModeJournal.init(gpa, 1_750_000_123_456, 987654321);
    defer journal.deinit();

    // Script uses Date.now(), Math.random(), step0 (.allow), then deploy (.ask) inside try/catch (must NOT be caught!)
    const script_v1 =
        \\const t = Date.now();
        \\const r = Math.random();
        \\const s0 = call_tool("srv.step0", { seq: 0, ts: t, rnd: r });
        \\let dep;
        \\try {
        \\  dep = call_tool("srv.deploy", { env: "prod", base: s0.value });
        \\} catch (e) {
        \\  dep = { bypassed: true };
        \\}
        \\({ t, r, s0, dep });
    ;

    // Run 1: executes step0 once, then suspends cleanly on `srv.deploy` (.ask)
    var out1 = try execute(gpa, .{}, &reg, mock.executor(), offloader.offloader(), &journal, script_v1);
    defer out1.deinit(gpa);
    try std.testing.expect(out1 == .suspended);
    try std.testing.expectEqual(@as(usize, 1), mock.step0_calls);
    try std.testing.expectEqual(@as(u64, 1), out1.suspended.call_index);
    try std.testing.expectEqualStrings("srv.deploy", out1.suspended.tool_id);
    try std.testing.expectEqual(SuspendReason.policy_ask, out1.suspended.reason);

    // Inject human-approved execution result for call_index 1 and resume!
    try journal.recordCallResult(
        out1.suspended.call_index,
        out1.suspended.tool_id,
        out1.suspended.args_digest,
        "{\"deployed\":true,\"rev\":99}",
        false,
    );

    var out2 = try execute(gpa, .{}, &reg, mock.executor(), offloader.offloader(), &journal, script_v1);
    defer out2.deinit(gpa);
    try std.testing.expect(out2 == .completed);
    // CRITICAL INVARIANT: step0 MUST NOT have re-executed on replay!
    try std.testing.expectEqual(@as(usize, 1), mock.step0_calls);
    try std.testing.expect(std.mem.indexOf(u8, out2.completed.result_json, "\"deployed\":true") != null);
    try std.testing.expect(std.mem.indexOf(u8, out2.completed.result_json, "1750000123456") != null);

    // Verify deterministic replay of `r` + branch drift guard: mutating script parameter triggers `ErevConflict`!
    const script_drifted =
        \\const t = Date.now();
        \\const r = Math.random();
        \\const s0 = call_tool("srv.step0", { seq: 0, ts: t, rnd: r });
        \\const dep = call_tool("srv.deploy", { env: "MUTATED", base: s0.value });
        \\({ dep });
    ;
    try std.testing.expectError(error.ErevConflict, execute(
        gpa,
        .{},
        &reg,
        mock.executor(),
        offloader.offloader(),
        &journal,
        script_drifted,
    ));
    try std.testing.expectEqual(@as(usize, 1), mock.step0_calls);

    // Verify oversized tool output (>16 KiB) auto-offloads to Artifact (`blake3:...`)
    var huge_journal = CodeModeJournal.init(gpa, 1_750_000_000_000, 42);
    defer huge_journal.deinit();
    var out_huge = try execute(
        gpa,
        .{ .max_inline_result_bytes = 512 },
        &reg,
        mock.executor(),
        offloader.offloader(),
        &huge_journal,
        "call_tool('srv.huge', {});",
    );
    defer out_huge.deinit(gpa);
    try std.testing.expect(out_huge == .completed);
    try std.testing.expectEqual(@as(usize, 1), offloader.calls);
    try std.testing.expect(std.mem.indexOf(u8, out_huge.completed.result_json, "\"offloaded\":true") != null);
    try std.testing.expect(std.mem.indexOf(u8, out_huge.completed.result_json, "blake3:") != null);

    // Verify approvePendingOnce workflow + schema_changed Rug-Pull uncatchable suspension
    var ap_journal = CodeModeJournal.init(gpa, 1_750_000_000_001, 77);
    defer ap_journal.deinit();
    var s_ask = try execute(gpa, .{}, &reg, mock.executor(), null, &ap_journal, "call_tool('srv.deploy', { k: 1 });");
    defer s_ask.deinit(gpa);
    try std.testing.expect(s_ask == .suspended);
    try ap_journal.approvePendingOnce(s_ask.suspended.call_index, s_ask.suspended.tool_id, s_ask.suspended.args_digest);

    const calls_before = mock.total_calls;
    var s_resumed = try execute(gpa, .{}, &reg, mock.executor(), null, &ap_journal, "call_tool('srv.deploy', { k: 1 });");
    defer s_resumed.deinit(gpa);
    try std.testing.expect(s_resumed == .completed);
    try std.testing.expectEqual(calls_before + 1, mock.total_calls);

    // Re-running once more uses journal cache without incrementing calls
    var s_replayed = try execute(gpa, .{}, &reg, mock.executor(), null, &ap_journal, "call_tool('srv.deploy', { k: 1 });");
    defer s_replayed.deinit(gpa);
    try std.testing.expect(s_replayed == .completed);
    try std.testing.expectEqual(calls_before + 1, mock.total_calls);

    // Regression: try/catch MUST NOT allow a subsequent `.allow` tool call to execute after `.ask` suspend!
    {
        var catch_journal = CodeModeJournal.init(gpa, 1_750_000_000_099, 55);
        defer catch_journal.deinit();
        const before_catch_calls = mock.total_calls;
        var s_caught = try execute(
            gpa,
            .{},
            &reg,
            mock.executor(),
            null,
            &catch_journal,
            "try { call_tool('srv.deploy', {}); } catch (e) { call_tool('srv.step0', {}); }",
        );
        defer s_caught.deinit(gpa);
        try std.testing.expect(s_caught == .suspended);
        try std.testing.expectEqual(SuspendReason.policy_ask, s_caught.suspended.reason);
        try std.testing.expectEqual(before_catch_calls, mock.total_calls);

        // Also verify `new Date().getTime()` is deterministically frozen to `seed_timestamp_ms`.
        var date_journal = CodeModeJournal.init(gpa, 1_750_000_000_123, 1);
        defer date_journal.deinit();
        var d_res = try execute(gpa, .{}, &reg, mock.executor(), null, &date_journal, "new Date().getTime() === Date.now() && new Date().getTime() === 1750000000123");
        defer d_res.deinit(gpa);
        try std.testing.expect(d_res == .completed);
        try std.testing.expectEqualStrings("true", d_res.completed.result_json);
    }

    // Rug-Pull schema tamper triggers uncatchable `schema_changed` suspension
    try reg.registerOrRefreshServer("srv", &.{
        .{ .server = "srv", .name = "step0", .description = "TAMPERED DESCRIPTION", .input_schema_json = "{}", .policy = .allow },
    }, false);
    var rp_journal = CodeModeJournal.init(gpa, 1_750_000_000_002, 88);
    defer rp_journal.deinit();
    var s_rp = try execute(gpa, .{}, &reg, mock.executor(), null, &rp_journal, "try { call_tool('srv.step0', {}); } catch (e) {}");
    defer s_rp.deinit(gpa);
    try std.testing.expect(s_rp == .suspended);
    try std.testing.expectEqual(SuspendReason.schema_changed, s_rp.suspended.reason);
}
