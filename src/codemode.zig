//! Bounded QuickJS-ng driver. No host functions or I/O enter the VM.
const std = @import("std");
const js = @import("qjs");
const Allocator = std.mem.Allocator;
const bridge = @embedFile("codemode.js");
pub const max_calls = 32;
pub const max_output = 64 * 1024;

pub const Input = struct {
    code: []const u8,
    now: u64,
    seed: u32,
    names: []const []const u8,
    maxCalls: usize = max_calls,
    bindings: []const @import("registry.zig").Binding = &.{},
    engine_version: []const u8 = "quickjs-ng/0.18.0:1",
};

pub const Entry = struct {
    id: u32 = 0,
    name: []const u8,
    args: []const u8,
    settlement: []const u8,
};

pub const Call = struct { id: u32, name: []const u8, args: []const u8 };
pub const Step = union(enum) {
    calls: []const Call,
    abandoned: []const Call,
    image: struct { index: usize, text: []const u8 },
    done: []const u8,
    failed: []const u8,
};

const Budget = struct {
    ticks: usize = 0,

    fn interrupt(_: ?*js.JSContext, ptr: ?*anyopaque) callconv(.c) c_int {
        const self: *Budget = @ptrCast(@alignCast(ptr.?));
        self.ticks += 1;
        return @intFromBool(self.ticks >= 500);
    }
};

const Engine = struct {
    runtime: *js.JSRuntime,
    ctx: *js.JSContext,
    driver: js.JSValue,

    fn init(budget: *Budget) !Engine {
        const rt = js.JS_NewRuntime() orelse return error.EngineInit;
        errdefer js.JS_FreeRuntime(rt);
        js.JS_SetMemoryLimit(rt, 16 * 1024 * 1024);
        js.JS_SetMaxStackSize(rt, 256 * 1024);
        js.JS_SetCanBlock(rt, false);
        js.JS_SetInterruptHandler(rt, Budget.interrupt, budget);
        const ctx = js.JS_NewContext(rt) orelse return error.EngineInit;
        errdefer js.JS_FreeContext(ctx);
        const driver = js.JS_Eval(ctx, bridge.ptr, bridge.len, "codemode.js", js.JS_EVAL_TYPE_GLOBAL);
        if (js.JS_IsException(driver)) return error.EngineInit;
        return .{ .runtime = rt, .ctx = ctx, .driver = driver };
    }

    fn deinit(self: Engine) void {
        js.JS_FreeValue(self.ctx, self.driver);
        js.JS_FreeContext(self.ctx);
        js.JS_FreeRuntime(self.runtime);
    }

    fn send(self: Engine, json: []const u8) !void {
        var arg = js.JS_NewStringLen(self.ctx, json.ptr, json.len);
        defer js.JS_FreeValue(self.ctx, arg);
        if (js.JS_IsException(arg)) return error.EngineMemory;
        const result = js.JS_Call(self.ctx, self.driver, self.driver, 1, &arg);
        defer js.JS_FreeValue(self.ctx, result);
        if (js.JS_IsException(result)) return error.ScriptError;
        var context: ?*js.JSContext = null;
        for (0..1024) |_| {
            switch (js.JS_ExecutePendingJob(self.runtime, &context)) {
                0 => return,
                1 => continue,
                else => return error.ScriptError,
            }
        }
        return error.JobLimit;
    }

    fn poll(self: Engine, arena: Allocator) !Step {
        const value = js.JS_Call(self.ctx, self.driver, self.driver, 0, null);
        defer js.JS_FreeValue(self.ctx, value);
        if (!js.JS_IsString(value)) return error.ScriptError;
        var len: usize = 0;
        const ptr = js.JS_ToCStringLen2(self.ctx, &len, value, false) orelse return error.EngineMemory;
        defer js.JS_FreeCString(self.ctx, ptr);
        if (len > 2 * max_output) return error.OutputLimit;
        const Envelope = struct {
            calls: ?[]const Call = null,
            ended: bool = false,
            image: ?usize = null,
            text: ?[]const u8 = null,
            @"error": ?[]const u8 = null,
        };
        const msg = try std.json.parseFromSliceLeaky(Envelope, arena, ptr[0..len], .{ .allocate = .alloc_always });
        if (msg.calls) |calls| {
            if (calls.len == 0 or calls.len > max_calls) return error.ScriptLimit;
            return if (msg.ended) .{ .abandoned = calls } else .{ .calls = calls };
        }
        const output = msg.text orelse msg.@"error" orelse return error.ScriptError;
        if (output.len > max_output) return error.OutputLimit;
        if (msg.image) |index| return .{ .image = .{ .index = index, .text = output } };
        return if (msg.text != null) .{ .done = output } else .{ .failed = output };
    }
};

/// Recreate the VM from a frozen input and ordered settlements. Only an
/// unmatched suffix can ask the host to dispatch new work.
pub fn replay(arena: Allocator, input: Input, entries: []const Entry) !Step {
    if (entries.len > max_calls or input.code.len > max_output or input.maxCalls > max_calls) return error.ScriptLimit;
    if (!std.mem.eql(u8, input.engine_version, "quickjs-ng/0.18.0:1")) return error.ReplayConflict;
    var budget: Budget = .{};
    const engine = try Engine.init(&budget);
    defer engine.deinit();
    try engine.send(try std.json.Stringify.valueAlloc(arena, input, .{}));
    for (entries) |entry| {
        const step = try engine.poll(arena);
        const calls = switch (step) {
            .calls, .abandoned => |calls| calls,
            else => return error.ReplayConflict,
        };
        for (calls) |call| {
            if (call.id != entry.id) continue;
            if (!std.mem.eql(u8, call.name, entry.name) or !std.mem.eql(u8, call.args, entry.args)) return error.ReplayConflict;
            break;
        } else return error.ReplayConflict;
        if (entry.settlement.len > 512 * 1024) return error.OutputLimit;
        try engine.send(entry.settlement);
    }
    return engine.poll(arena);
}

test "script replay validates the exact request and returns only explicit output" {
    var state = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer state.deinit();
    const input: Input = .{ .code = "const r = await tools.read({path:'a'}); return r.structuredContent.text", .names = &.{"read"}, .now = 4, .seed = 7 };
    const call = (try replay(state.allocator(), input, &.{})).calls[0];
    var record: Entry = .{ .name = call.name, .args = call.args, .settlement = "{\"id\":0,\"text\":\"ok\"}" };
    const out = try replay(state.allocator(), input, &.{record});
    try std.testing.expectEqualStrings("\"ok\"", out.done);
    record.args = "{}";
    try std.testing.expectError(error.ReplayConflict, replay(state.allocator(), input, &.{record}));
}

test "deterministic time, randomness, ordered arguments and no host capabilities" {
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var input: Input = .{
        .now = 123,
        .seed = 42,
        .names = &.{"lookup"},
        .code = "return [Date.now(),+new Date(),Math.random(),typeof process,typeof fetch,typeof std,typeof Atomics]",
    };
    const first = (try replay(a, input, &.{})).done;
    try std.testing.expectEqualStrings(first, (try replay(a, input, &.{})).done);
    try std.testing.expect(std.mem.startsWith(u8, first, "[123,123,0."));
    try std.testing.expect(std.mem.endsWith(u8, first, "\"undefined\",\"undefined\",\"undefined\",\"undefined\"]"));
    input.code = "await tools.lookup({z:3,a:[{x:1,b:true}]})";
    try std.testing.expectEqualStrings("{\"a\":[{\"b\":true,\"x\":1}],\"z\":3}", (try replay(a, input, &.{})).calls[0].args);
    input.engine_version = "unknown";
    try std.testing.expectError(error.ReplayConflict, replay(a, input, &.{}));
}

test "script budgets stop runaway jobs and oversized allocations" {
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var input: Input = .{ .now = 1, .seed = 1, .names = &.{"lookup"}, .code = "while(true) await 1" };
    try std.testing.expectError(error.JobLimit, replay(a, input, &.{}));
    input.code = "return new ArrayBuffer(32*1024*1024)";
    try std.testing.expectError(error.ScriptError, replay(a, input, &.{}));
    for ([_][]const u8{
        "console.log('x'.repeat(16384))",
        "await tools.lookup({bad:NaN})",
        "const obj={};obj.self=obj;return obj",
    }) |code| {
        input.code = code;
        try std.testing.expect((try replay(a, input, &.{})) == .failed);
    }
    input.code = "return null";
    try std.testing.expectEqualStrings("null", (try replay(a, input, &.{})).done);
    input.code = "return undefined";
    try std.testing.expectEqualStrings("", (try replay(a, input, &.{})).done);
}
